//! One exchange for both peers. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::HashSet,
    io::{self, BufRead},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{Backend, Capture},
    demo,
    ink::Tone,
    memory,
    options::{Options, Transport},
    protocol::{self, Screen, Trace},
    readback::Readback,
    renderer::Renderer,
    wake::{VoiceCues, play_chime},
};

/// Shown while the service checks an action. It means nothing once the session is over.
pub(crate) const SAFETY_CHECK: &str = "Safety check…";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Demo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    SubmitText(String),
    TestOverlay,
    ClearOverlay,
    Disconnect,
}

/// The bar's drawing buttons, which work the same with every engine.
pub(crate) async fn overlay_command(
    command: &ControlCommand,
    renderer: Option<&Renderer>,
    screen: Screen,
    notify: impl Fn(SessionEvent),
) {
    match command {
        ControlCommand::ClearOverlay => {
            if let Some(renderer) = renderer {
                let _ = renderer.apply(&json!({"type":"annotations.clear"})).await;
                let _ = renderer.status("", Tone::Info).await;
            }
            notify(SessionEvent::Cleared);
        }
        ControlCommand::TestOverlay => {
            let Some(renderer) = renderer else {
                return notify(SessionEvent::Log("Overlay unavailable".into()));
            };
            for cmd in demo::sample_overlay_commands(screen) {
                if let Err(e) = renderer.apply(&cmd).await {
                    notify(SessionEvent::Log(format!("Test overlay failed: {e:#}")));
                    break;
                }
            }
        }
        ControlCommand::SubmitText(_) | ControlCommand::Disconnect => {}
    }
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(ConnectionState),
    Status {
        text: String,
        tone: Tone,
    },
    Reply(String),
    /// Skydive changed the saved instructions.
    InstructionsChanged(String),
    Log(String),
    Cleared,
}

pub enum Packet {
    Frame(Vec<u8>, watch::Sender<Option<Instant>>),
    Json(Value),
}

pub struct Peer {
    pub incoming: mpsc::Sender<Value>,
    pub outgoing: mpsc::Receiver<Packet>,
    pub ready: watch::Receiver<bool>,
}

pub struct Session<'a> {
    opts: &'a Options,
    trace: &'a Trace,
    start: Instant,
    outgoing: mpsc::Sender<Packet>,
    ready: watch::Sender<bool>,
    last_frame: watch::Sender<Option<Instant>>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    resumed: bool,
}

pub fn pair<'a>(opts: &'a Options, trace: &'a Trace) -> (Session<'a>, mpsc::Receiver<Value>, Peer) {
    let (send, events) = mpsc::channel(128);
    let (outgoing, receive) = mpsc::channel(8);
    let (ready, connected) = watch::channel(false);
    let session = Session {
        opts,
        trace,
        start: Instant::now(),
        outgoing,
        ready,
        last_frame: watch::channel(None).0,
        observer: None,
        resumed: false,
    };
    (
        session,
        events,
        Peer {
            incoming: send,
            outgoing: receive,
            ready: connected,
        },
    )
}

pub fn stats(trace: &Trace, event: &Value) {
    trace.record("stats", event);
    println!(
        "[AUDIO] tx={} peak={} rx={} peak={} samples={}",
        event["audio_tx"],
        event["tx_peak"],
        event["audio_rx"],
        event["rx_peak"],
        event["rx_samples"]
    );
}

pub fn log(trace: &Trace, message: &str) {
    println!("{message}");
    trace.record("ui", &json!({"message":message}));
}

const LINK_DOWN: &str = "Connection lost. Trying to recover…";

/// The network dropped for too long. A new session can replace this one, which is not the
/// case when the service or the user ended it.
#[derive(Debug)]
pub struct ConnectionLost;

impl std::fmt::Display for ConnectionLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The connection to Skydive was lost")
    }
}

impl std::error::Error for ConnectionLost {}

/// Explains a safety check that did not allow the action, in case the session ends with it.
fn refusal(event: &Value) -> Option<String> {
    let what = match event["outcome"].as_str()? {
        "allowed" => return None,
        "blocked" => "Skydive's safety check blocked an action and ended the session.",
        _ => "Skydive's safety check was unavailable, so it ended the session.",
    };
    let why = event["explanation"].as_str().unwrap_or_default();
    let text = format!("{what} Press Start to continue.\n{why}");
    Some(text.trim_end().to_owned())
}

impl Session<'_> {
    pub fn with_observer(mut self, observer: mpsc::UnboundedSender<SessionEvent>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Marks a session that replaces one whose connection was lost.
    pub fn resumed(mut self, resumed: bool) -> Self {
        self.resumed = resumed;
        self
    }

    fn notify(&self, event: SessionEvent) {
        if let Some(observer) = &self.observer {
            let _ = observer.send(event);
        }
    }

    async fn send(&self, message: Value) -> Result<()> {
        self.outgoing
            .send(Packet::Json(message))
            .await
            .context("Peer closed")?;
        Ok(())
    }

    async fn event(&self, event: Value) -> Result<()> {
        self.trace.record("out", &event);
        self.send(json!({"kind":"dc_send","event":event})).await
    }

    async fn frames(&self, capture: Capture) -> Result<()> {
        let period = Duration::from_secs_f64(1.0 / self.opts.fps);
        let mut failures = 0;
        loop {
            let start = Instant::now();
            let frame = match capture.jpeg().await {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.last_frame.send_replace(None);
                    failures += 1;
                    eprintln!("[CAPTURE] {e:#}");
                    if failures >= 3 {
                        return Err(e.context("Screen capture failed three times, disconnecting"));
                    }
                    sleep(Duration::from_millis(150)).await;
                    continue;
                }
            };
            failures = 0;
            let mut delivered = self.last_frame.subscribe();
            self.outgoing
                .send(Packet::Frame(frame, self.last_frame.clone()))
                .await
                .context("Peer closed")?;
            timeout(Duration::from_secs(4), delivered.changed())
                .await
                .context("Frame delivery stalled")??;
            sleep(period.saturating_sub(start.elapsed())).await;
        }
    }

    fn fresh(&self) -> bool {
        let max_age = (2.0 / self.opts.fps).max(2.0);
        self.last_frame
            .borrow()
            .is_some_and(|last| last.elapsed().as_secs_f64() <= max_age)
    }

    async fn receive(
        &self,
        mut input: mpsc::Receiver<Value>,
        commands: mpsc::Sender<Value>,
        renderer: Option<Renderer>,
    ) -> Result<()> {
        let mut refused = None;
        let sounds = self.opts.mode.is_desktop() && self.opts.wake_config().chimes;
        let mut cues = VoiceCues::default();
        while let Some(packet) = input.recv().await {
            match packet["kind"].as_str().unwrap_or_default() {
                "stats" => stats(self.trace, &packet),
                "log" => {
                    let message = packet["message"].as_str().unwrap_or_default();
                    log(self.trace, message);
                    self.notify(SessionEvent::Log(message.to_owned()));
                }
                "fatal" => bail!("{}", packet["message"].as_str().unwrap_or("Media error")),
                "voice" => {
                    if let Some(renderer) = &renderer {
                        let level = packet["level"].as_f64().unwrap_or(-1.0);
                        renderer.voice(level);
                        if sounds && let Some(chime) = cues.update(level, Instant::now()) {
                            play_chime(chime);
                        }
                    }
                }
                "lost" => return Err(ConnectionLost.into()),
                // Only a change matters. The first "up" comes before session.created.
                "link" if *self.ready.borrow() => {
                    let up = packet["up"] == true;
                    self.notify(SessionEvent::Status {
                        text: if up { "" } else { LINK_DOWN }.into(),
                        tone: if up { Tone::Info } else { Tone::Warning },
                    });
                }
                "dc_open" => self.trace.record("channel", &json!({"state":"open"})),
                "dc_closed" => {
                    self.trace.record("channel", &json!({"state":"closed"}));
                    break;
                }
                "sent" => {
                    self.trace.record("out", &packet["event"]);
                    if packet["event"]["type"] == "audio_clear" {
                        commands
                            .try_send(json!({"type":"audio_clear"}))
                            .context("Input queue full")?;
                    }
                }
                "clear_overlay" => commands
                    .try_send(json!({"type":"annotations.clear"}))
                    .context("Input queue full")?,
                "dc_recv" => {
                    let raw = packet["raw"].as_str().context("Missing channel payload")?;
                    let event: Value = serde_json::from_str(raw)?;
                    self.trace.record("in", &event);
                    let kind = event["type"].as_str().context("Missing event type")?;
                    if kind == "telemetry.frame" {
                        continue;
                    }
                    let elapsed = self.start.elapsed().as_secs_f64();
                    println!(
                        "[{elapsed:5.2}s] [SKYDIVE -> CLIENT] {kind}: {}",
                        raw.chars().take(500).collect::<String>()
                    );
                    match kind {
                        "session.created" => {
                            self.ready.send_replace(true);
                            self.notify(SessionEvent::State(ConnectionState::Connected));
                            self.notify(SessionEvent::Log("Connected to Skydive".into()));
                            if self.resumed {
                                self.notify(SessionEvent::Status {
                                    text: "Reconnected. Skydive starts fresh, so repeat your last request.".into(),
                                    tone: Tone::Info,
                                });
                            }
                        }
                        "session.closed" => {
                            let reason = event["reason"].as_str().unwrap_or_default();
                            if !reason.is_empty() {
                                self.notify(SessionEvent::Log(format!("Session closed: {reason}")));
                            }
                            // The service closes right after a failed check, before the
                            // command loop gets to show it.
                            if let Some(text) = refused.take() {
                                self.notify(SessionEvent::Status {
                                    text,
                                    tone: Tone::Error,
                                });
                            }
                            ensure!(
                                !reason.ends_with("_error"),
                                "Skydive closed the session ({reason})"
                            );
                            break;
                        }
                        "computer.commands"
                        | "annotations.clear"
                        | "computer.label.updated"
                        | "computer.safety.started"
                        | "computer.safety.finished" => {
                            ensure!(
                                *self.ready.borrow(),
                                "Received a command before session.created"
                            );
                            if kind == "computer.safety.finished" {
                                refused = refusal(&event);
                            }
                            commands
                                .try_send(event)
                                .context("Command backlog exceeded")?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn commands(
        &self,
        backend: &mut Backend,
        mut queue: mpsc::Receiver<Value>,
    ) -> Result<()> {
        let mut readback = self.opts.speak_labels.then(Readback::start);
        let mut executed = HashSet::new();
        let mut steered = false;
        while let Some(event) = queue.recv().await {
            match event["type"].as_str().unwrap_or_default() {
                "computer.label.updated" => {
                    let text = ["title", "text", "label"]
                        .iter()
                        .find_map(|k| event[*k].as_str())
                        .unwrap_or_default();
                    backend.status(text, Tone::Info).await;
                    self.notify(SessionEvent::Status {
                        text: text.to_owned(),
                        tone: Tone::Info,
                    });
                }
                "computer.safety.started" => {
                    backend.status(SAFETY_CHECK, Tone::Warning).await;
                    self.notify(SessionEvent::Status {
                        text: SAFETY_CHECK.into(),
                        tone: Tone::Warning,
                    });
                }
                "computer.safety.finished" if event["outcome"] == "blocked" => {
                    let why = event["explanation"].as_str().unwrap_or("Action blocked");
                    let text = format!("Blocked: {why}");
                    backend.status(&text, Tone::Error).await;
                    self.notify(SessionEvent::Status {
                        text,
                        tone: Tone::Error,
                    });
                }
                "computer.safety.finished" => {
                    backend.status("", Tone::Info).await;
                    self.notify(SessionEvent::Status {
                        text: String::new(),
                        tone: Tone::Info,
                    });
                }
                "annotations.clear" if backend.screen.ink => {
                    backend.execute(&event).await?;
                    self.notify(SessionEvent::Cleared);
                }
                "audio_clear" if readback.is_some() => readback = Some(Readback::start()),
                "computer.commands" => {
                    let mut results = Vec::new();
                    let mut stop = false;
                    let updates = event["updates"]
                        .as_array()
                        .context("Missing command updates")?;
                    for update in updates.iter().filter(|u| u["op"] == "ready") {
                        let id = update["command_id"]
                            .as_str()
                            .context("Missing command id")?;
                        if !executed.insert(id.to_owned()) {
                            continue;
                        }
                        let cmd = &update["command"];
                        let kind = cmd["type"].as_str().unwrap_or_default();
                        stop |= matches!(kind, "computer.stop" | "computer.hangup");
                        let fresh = self.fresh();
                        if !fresh {
                            backend.discard_pending_gesture();
                        }
                        let result = if fresh
                            || matches!(
                                kind,
                                "computer.release" | "computer.hangup" | "computer.stop"
                            ) {
                            backend.execute(cmd).await
                        } else {
                            Err(anyhow::anyhow!("Waiting for a fresh screen capture"))
                        };
                        results.push(protocol::result(id, self.start, result.is_ok()));
                        if let Err(e) = result {
                            let message = format!("{kind}: {e:#}");
                            eprintln!("[COMMAND FAILED] {message}");
                            self.trace
                                .record("failure", &json!({"command_id":id,"message":message}));
                            self.notify(SessionEvent::Log(format!("Command failed: {message}")));
                            if self.opts.transport() == Transport::Chrome {
                                self.send(json!({"kind":"failed","message":message}))
                                    .await?;
                            }
                        } else if kind == "computer.text"
                            && self.opts.instructions_path().is_some()
                            && let Some(request) = cmd["text"].as_str().and_then(memory::request)
                        {
                            let text = match request {
                                memory::Request::Remember(text) => {
                                    format!("Saved for every session: {text}")
                                }
                                memory::Request::Forget(text) => format!("Forgotten: {text}"),
                            };
                            println!("[INSTRUCTIONS] {text}");
                            self.notify(SessionEvent::InstructionsChanged(text));
                        } else if kind == "computer.ink" && cmd["tool"] == "text1" {
                            let text = cmd["text"].as_str().unwrap_or_default();
                            if self.opts.transport() == Transport::Rust {
                                println!("[SKYDIVE TEXT] {text}");
                            }
                            if !text.trim().is_empty() {
                                self.notify(SessionEvent::Reply(text.to_owned()));
                            }
                            if let Some(reader) = &mut readback {
                                reader.add(text);
                            }
                        }
                    }
                    if !results.is_empty() {
                        println!(
                            "[{:5.2}s] [CLIENT -> SKYDIVE] computer.command.results ({} cmds)",
                            self.start.elapsed().as_secs_f64(),
                            results.len()
                        );
                        self.event(protocol::acknowledgment(results, backend.modifiers()))
                            .await?;
                    }
                    if !steered && backend.step == 2 && !self.opts.steer_on_step2.is_empty() {
                        steered = true;
                        self.event(protocol::text_event(&self.opts.steer_on_step2))
                            .await?;
                    }
                    if stop || self.opts.sandbox_task() && backend.step == 3 {
                        println!(
                            "[DONE] {}",
                            if stop {
                                "Session ended by model"
                            } else {
                                "Both targets clicked"
                            }
                        );
                        if stop {
                            // Otherwise the bar looks ready while nobody is listening.
                            self.notify(SessionEvent::Status {
                                text: "Skydive hung up. Press Start to talk again.".into(),
                                tone: Tone::Warning,
                            });
                        }
                        sleep(Duration::from_millis(250)).await;
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn terminal(&self, renderer: Option<Renderer>) -> Result<()> {
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        println!("[READY] Enter an instruction, /clear to erase drawings, or /quit to disconnect.");
        // A blocking Tokio stdin read would hold runtime shutdown open on SIGINT.
        let (tx, mut lines) = mpsc::channel(16);
        std::thread::Builder::new()
            .name("terminal".into())
            .spawn(move || {
                for line in io::stdin().lock().lines() {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            })?;
        while let Some(line) = lines.recv().await {
            match line?.trim() {
                "/quit" => break,
                "/clear" => {
                    if let Some(renderer) = &renderer {
                        renderer.apply(&json!({"type":"annotations.clear"})).await?;
                    }
                }
                "" => {}
                text => self.event(protocol::text_event(text)).await?,
            }
        }
        Ok(())
    }

    async fn control(
        &self,
        commands: &mut mpsc::Receiver<ControlCommand>,
        renderer: Option<Renderer>,
        screen: Screen,
    ) -> Result<()> {
        let mut ready = self.ready.subscribe();
        while let Some(command) = commands.recv().await {
            match command {
                ControlCommand::Disconnect => break,
                ControlCommand::ClearOverlay | ControlCommand::TestOverlay => {
                    overlay_command(&command, renderer.as_ref(), screen, |event| {
                        self.notify(event)
                    })
                    .await;
                }
                ControlCommand::SubmitText(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !*ready.borrow() && ready.wait_for(|r| *r).await.is_err() {
                        break;
                    }
                    self.event(protocol::text_event(trimmed)).await?;
                }
            }
        }
        Ok(())
    }

    async fn startup(&self) -> Result<()> {
        let mut ready = self.ready.subscribe();
        timeout(Duration::from_secs(8), ready.wait_for(|r| *r))
            .await
            .context("No session.created message within 8 seconds")??;
        std::future::pending().await
    }

    pub async fn run(self, backend: &mut Backend, input: mpsc::Receiver<Value>) -> Result<()> {
        self.run_with_control(backend, input, None).await
    }

    pub async fn run_with_control(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<Value>,
        control: Option<&mut mpsc::Receiver<ControlCommand>>,
    ) -> Result<()> {
        let (send, commands) = mpsc::channel(256);
        let capture = backend.capture.clone();
        let renderer = backend.renderer.clone();
        let control_renderer = renderer.clone();
        let screen = backend.screen;
        let has_control = control.is_some();
        let control_fut = async {
            match control {
                Some(rx) => self.control(rx, control_renderer, screen).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = self.receive(input,send,renderer.clone()) => result,
            result = self.commands(backend,commands) => result,
            result = self.frames(capture) => result,
            result = self.startup(), if self.opts.transport()==Transport::Rust => result,
            result = self.terminal(renderer), if self.opts.interactive => result,
            result = control_fut, if has_control => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn receive(peer: &Peer, event: Value) -> Result<()> {
        peer.incoming
            .send(json!({"kind":"dc_recv","raw":event.to_string()}))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn only_unique_ready_commands_receive_ordered_results() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(jpeg, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
            sent.send_replace(Some(Instant::now()));
            let click = json!({"op":"ready","command_id":"b","command":{"type":"computer.click","x":310,"y":360}});
            receive(&peer,json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"a","command":{"type":"computer.ink"}},
                {"op":"delta","command_id":"a"},
                {"op":"ready","command_id":"a","command":{"type":"computer.ink","tool":"text1","points":[]}},
                click,click
            ]})).await?;
            loop {
                match peer.outgoing.recv().await.context("No acknowledgment")? {
                    Packet::Frame(_, sent) => {
                        sent.send_replace(Some(Instant::now()));
                    }
                    Packet::Json(reply) => {
                        assert_eq!(reply["kind"], "dc_send");
                        let ack = &reply["event"];
                        assert_eq!(ack["type"], "computer.command.results");
                        let results = ack["results"].as_array().unwrap();
                        assert_eq!(results.len(), 2);
                        assert_eq!(results[0]["command_id"], "a");
                        assert_eq!(results[0]["code"], "execution_failed");
                        assert!(results[0]["timestamp"].is_u64());
                        assert_eq!(results[1]["command_id"], "b");
                        assert_eq!(results[1]["status"], "succeeded");
                        break;
                    }
                }
            }
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.run(&mut backend, events), driver)
        })
        .await??;
        assert_eq!(backend.step, 2);
        Ok(())
    }

    #[tokio::test]
    async fn a_block_that_ends_the_session_is_the_last_status() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace);
        let (observer, mut seen) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        for event in [
            json!({"type":"session.created"}),
            json!({"type":"computer.safety.started"}),
            json!({"type":"computer.safety.finished","outcome":"blocked","explanation":"Reason: unclear"}),
            json!({"type":"session.closed","reason":"server_closed"}),
        ] {
            receive(&peer, event).await?;
        }
        timeout(Duration::from_secs(5), session.run(&mut backend, events)).await??;
        let mut last = None;
        while let Ok(event) = seen.try_recv() {
            if let SessionEvent::Status { text, .. } = event {
                last = Some(text);
            }
        }
        let last = last.context("No status")?;
        assert!(last.contains("blocked an action") && last.ends_with("Reason: unclear"));
        assert!(
            refusal(&json!({"outcome":"unavailable"})).is_some_and(|t| t.contains("unavailable"))
        );
        assert_eq!(refusal(&json!({"outcome":"allowed"})), None);
        Ok(())
    }

    #[tokio::test]
    async fn three_failed_captures_end_the_session_without_a_placeholder() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::Unavailable(attempts.clone());
        let (session, events, mut peer) = pair(&opts, &trace);
        let error = session.run(&mut backend, events).await.unwrap_err();
        assert!(error.to_string().contains("capture failed"));
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert!(peer.outgoing.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_interrupts_an_in_flight_batch() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace);
        session.last_frame.send_replace(Some(Instant::now()));
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer,json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"wait","command":{"type":"computer.sleep","seconds":2}},
            {"op":"ready","command_id":"click","command":{"type":"computer.click","x":310,"y":360}}
        ]})).await?;
        let disconnect = async {
            sleep(Duration::from_millis(50)).await;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(1), async {
            tokio::try_join!(session.run(&mut backend, events), disconnect)
        })
        .await??;
        assert_eq!(backend.step, 1);
        Ok(())
    }

    #[tokio::test]
    async fn control_channel_dispatches_text_overlay_clear_and_disconnect() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.send_replace(Some(Instant::now()));

            ctrl_tx
                .send(ControlCommand::SubmitText("Highlight the sidebar".into()))
                .await?;
            let sent_text = loop {
                match peer.outgoing.recv().await.context("No text event")? {
                    Packet::Frame(_, sent) => {
                        sent.send_replace(Some(Instant::now()));
                    }
                    Packet::Json(msg) => break msg,
                }
            };
            assert_eq!(sent_text["kind"], "dc_send");
            assert_eq!(sent_text["event"]["type"], "input.text.append");
            assert_eq!(sent_text["event"]["text"], "Highlight the sidebar");

            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"r1","command":{
                        "type":"computer.ink","tool":"text1","color":"cyan",
                        "points":["100,100"],"text":"Look on the left"
                    }}
                ]}),
            )
            .await?;

            // Wait for command acknowledgment so we know the reply was processed.
            loop {
                match peer.outgoing.recv().await.context("No ack")? {
                    Packet::Frame(_, sent) => {
                        sent.send_replace(Some(Instant::now()));
                    }
                    Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                        break;
                    }
                    Packet::Json(_) => {}
                }
            }

            ctrl_tx.send(ControlCommand::ClearOverlay).await?;
            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(&mut ctrl_rx)),
                driver
            )
        })
        .await??;

        let mut saw_connected = false;
        let mut saw_reply = false;
        let mut saw_cleared = false;
        while let Ok(ev) = obs_rx.try_recv() {
            match ev {
                SessionEvent::State(ConnectionState::Connected) => saw_connected = true,
                SessionEvent::Reply(text) if text == "Look on the left" => saw_reply = true,
                SessionEvent::Cleared => saw_cleared = true,
                _ => {}
            }
        }
        assert!(saw_connected);
        assert!(saw_reply);
        assert!(saw_cleared);
        Ok(())
    }
}
