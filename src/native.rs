//! The WebRTC child sees audio settings, SDP, frames and events only.
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, process::ChildStdin, sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    discord::Gate,
    ink::Tone,
    options::{Mode, Options},
    process::Worker,
    protocol::{self, Trace},
    session::{self, ConnectionLost, ConnectionState, ControlCommand, Packet, SessionEvent},
};

async fn send(writer: &mut ChildStdin, bytes: &[u8]) -> Result<()> {
    ensure!(
        (1..=16 * 1024 * 1024).contains(&bytes.len()),
        "Invalid media packet size"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

fn mic(open: bool) -> Vec<u8> {
    json!({"kind":"mic","open":open}).to_string().into_bytes()
}

async fn write(
    mut writer: ChildStdin,
    mut packets: mpsc::Receiver<Packet>,
    mut gate: Gate,
) -> Result<()> {
    // The gate may have moved during the handshake.
    let open = gate.open();
    send(&mut writer, &mic(open)).await?;
    loop {
        let packet = tokio::select! {
            // Ahead of queued frames, so speech meant for others is cut right away.
            biased;
            open = gate.changed() => {
                send(&mut writer, &mic(open)).await?;
                continue;
            }
            packet = packets.recv() => packet,
        };
        let Some(packet) = packet else { break };
        match packet {
            Packet::Json(event) => send(&mut writer, &serde_json::to_vec(&event)?).await?,
            Packet::Frame(jpeg, delivered) => {
                send(&mut writer, &jpeg).await?;
                delivered.send_replace(Some(std::time::Instant::now()));
            }
        }
    }
    Ok(())
}

async fn read(worker: &mut Worker, incoming: mpsc::Sender<Value>) -> Result<()> {
    while let Some(line) = worker.reader.next_line().await? {
        incoming
            .send(serde_json::from_str(&line)?)
            .await
            .context("Session closed")?;
    }
    bail!("Media worker closed unexpectedly")
}

async fn handshake(
    opts: &Options,
    backend: &Backend,
    worker: &mut Worker,
    trace: &Trace,
) -> Result<()> {
    let config = json!({"mic":opts.mic,"play":opts.play_audio,"input":opts.audio_input,"output":opts.audio_output,"closed":!opts.mic_gate.clone().open()});
    send(worker.stdin()?, &serde_json::to_vec(&config)?).await?;
    let line = worker
        .reader
        .next_line()
        .await?
        .context("freefall-rtc exited before signaling")?;
    let offer: Value = serde_json::from_str(&line)?;
    ensure!(offer["kind"] == "offer", "Expected a WebRTC offer");
    let sdp = offer["sdp"].as_str().context("Missing offer SDP")?;
    let (status, answer) = protocol::signal(opts, backend.screen, trace, sdp).await?;
    if status.is_client_error() && status != reqwest::StatusCode::REQUEST_TIMEOUT {
        return Err(Refused(status).into());
    }
    ensure!(status.is_success(), "Skydive offer failed (HTTP {status})");
    send(
        worker.stdin()?,
        &serde_json::to_vec(&json!({"kind":"answer","sdp":answer}))?,
    )
    .await
}

async fn drain(worker: &mut Worker, trace: &Trace) -> Result<()> {
    drop(worker.writer.take());
    while let Some(line) = worker.reader.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        if event["kind"] == "stats" {
            session::stats(trace, &event);
        }
    }
    let status = worker.child.wait().await?;
    ensure!(status.success(), "freefall-rtc exited with {status}");
    Ok(())
}

pub async fn run(opts: &Options, mut backend: Backend, trace: Trace) -> Result<()> {
    let limit = opts.limit().context("Missing session timeout")?;
    let deadline = tokio::time::Instant::now() + limit;
    if opts.mode != Mode::Sandbox {
        tokio::select! {
            signal = crate::interrupt() => return signal,
            frame = tokio::time::timeout_at(deadline, backend.capture.jpeg()) => {
                frame.context("Timed out checking screen capture")?
                    .context("Cannot capture the screen before connecting")?;
            }
        }
    }
    let mut worker = Worker::start("freefall-rtc")?;
    let (session, events, peer) = session::pair(opts, &trace);
    let ready = peer.ready;
    let mut writer = None;
    let mut interrupted = false;
    let result = {
        let exchange = async {
            handshake(opts, &backend, &mut worker, &trace).await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            // Finish writing any in-flight packet before closing the pipe.
            writer = Some(tokio::spawn(write(
                stdin,
                peer.outgoing,
                opts.mic_gate.clone(),
            )));
            tokio::select! {
                result = session.run(&mut backend,events) => result?,
                result = read(&mut worker,peer.incoming) => result?,
            }
            ensure!(
                *ready.borrow(),
                "Connection closed before the session started"
            );
            Ok(())
        };
        tokio::select! {
            result = exchange => result,
            signal = crate::interrupt() => {interrupted=true;signal}
            _ = tokio::time::sleep_until(deadline) => {
                if *ready.borrow() {
                    println!("[TIMEOUT] Reached {}s",limit.as_secs_f64());
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Timed out before the session started"))
                }
            }
        }
    };
    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, &trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            writer.await??;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, ()) = tokio::join!(close, backend.reset());
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}

/// The service refused the offer, so trying again would not help.
#[derive(Debug)]
struct Refused(reqwest::StatusCode);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == reqwest::StatusCode::UNAUTHORIZED {
            return f.write_str("Your ChatGPT sign-in has expired. Run `codex login`, then Start");
        }
        write!(f, "Skydive offer failed (HTTP {})", self.0)
    }
}

impl std::error::Error for Refused {}

/// How long to keep replacing a session that lost its connection.
const RECONNECT_FOR: Duration = Duration::from_secs(5 * 60);

/// Wait before the next attempt, or `None` to give up. Only a session that was live and
/// lost its network is replaced. `outage` is the time since that happened.
fn retry_delay(error: &anyhow::Error, attempt: u32, outage: Option<Duration>) -> Option<Duration> {
    let retry = match outage {
        None => error.is::<ConnectionLost>(),
        Some(outage) => outage < RECONNECT_FOR && !error.is::<Refused>(),
    };
    retry.then(|| Duration::from_secs(1 << attempt.min(3)))
}

/// Run the native Rust WebRTC session under external UI control.
/// Cancellation immediately stops signaling or in-flight actions, terminates
/// `freefall-rtc`, releases any held input, and clears the overlay.
///
/// A session that loses its network is replaced by a new one on the same desktop grant.
pub async fn run_controlled(
    opts: &Options,
    mut backend: Backend,
    trace: Trace,
    mut control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let limit = opts.limit();
    let deadline = limit.map(|d| tokio::time::Instant::now() + d);
    let mut opts = opts.clone();
    let mut lost_at: Option<Instant> = None;
    let mut attempt = 0;
    let result = loop {
        let mut live = false;
        let result = run_attempt(
            &opts,
            &mut backend,
            &trace,
            &mut control,
            &observer,
            &cancel,
            deadline,
            lost_at.is_some(),
            &mut live,
        )
        .await;
        if live {
            lost_at = None;
            attempt = 0;
        }
        let Err(e) = &result else { break result };
        let Some(delay) = retry_delay(e, attempt, lost_at.map(|t| t.elapsed())) else {
            break result;
        };
        println!("[SESSION] {e:#}. Reconnecting in {}s", delay.as_secs());
        lost_at.get_or_insert_with(Instant::now);
        attempt += 1;
        // The first request was already handled. Sending it again could repeat actions.
        opts.set_prompt(None);
        let _ = observer.send(SessionEvent::State(ConnectionState::Connecting));
        let _ = observer.send(SessionEvent::Status {
            text: "Connection lost. Reconnecting…".into(),
            tone: Tone::Warning,
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Ok(()),
            _ = tokio::time::sleep(delay) => {}
        }
    };
    if let Err(e) = &result {
        let _ = observer.send(SessionEvent::Log(format!("Session error: {e:#}")));
    }
    let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_attempt(
    opts: &Options,
    backend: &mut Backend,
    trace: &Trace,
    control: &mut mpsc::Receiver<ControlCommand>,
    observer: &mpsc::UnboundedSender<SessionEvent>,
    cancel: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
    resumed: bool,
    live: &mut bool,
) -> Result<()> {
    if !resumed {
        let _ = observer.send(SessionEvent::State(ConnectionState::Connecting));
    }

    if opts.mode != Mode::Sandbox {
        let capture_check = async {
            match deadline {
                Some(dl) => tokio::time::timeout_at(dl, backend.capture.jpeg())
                    .await
                    .context("Timed out checking screen capture")?
                    .context("Cannot capture the screen before connecting"),
                None => backend
                    .capture
                    .jpeg()
                    .await
                    .context("Cannot capture the screen before connecting"),
            }
        };
        let checked = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                backend.reset().await;
                return Ok(());
            }
            frame = capture_check => frame,
        };
        if let Err(e) = checked {
            backend.reset().await;
            return Err(e.context("Capture error"));
        }
    }

    let mut worker = match Worker::start("freefall-rtc") {
        Ok(worker) => worker,
        Err(e) => {
            backend.reset().await;
            return Err(e.context("Media worker error"));
        }
    };

    let (session, events, peer) = session::pair(opts, trace);
    let session = session.with_observer(observer.clone()).resumed(resumed);
    let ready = peer.ready;
    let mut writer = None;
    let mut cancelled = false;

    let limit_wait = async {
        match deadline {
            Some(dl) => tokio::time::sleep_until(dl).await,
            None => std::future::pending().await,
        }
    };

    let result = {
        let exchange = async {
            handshake(opts, backend, &mut worker, trace).await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            writer = Some(tokio::spawn(write(
                stdin,
                peer.outgoing,
                opts.mic_gate.clone(),
            )));
            tokio::select! {
                result = session.run_with_control(backend, events, Some(control)) => result?,
                result = read(&mut worker, peer.incoming) => result?,
            }
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                Ok(())
            }
            result = exchange => result,
            _ = limit_wait => {
                if *ready.borrow() {
                    if let Some(limit) = opts.limit() {
                        let msg = format!("Reached {}s session limit", limit.as_secs_f64());
                        println!("[TIMEOUT] {msg}");
                        let _ = observer.send(SessionEvent::Log(msg));
                    }
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Timed out before the session started"))
                }
            }
        }
    };

    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            let _ = writer.await;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, ()) = tokio::join!(close, backend.reset());

    *live = *ready.borrow();

    result?;
    if !cancelled {
        closed?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_lost_connection_is_replaced() {
        let lost = anyhow::Error::from(ConnectionLost);
        let other = anyhow::anyhow!("Skydive closed the session (server_error)");
        let refused = anyhow::Error::from(Refused(reqwest::StatusCode::UNAUTHORIZED));
        let brief = Some(Duration::from_secs(20));
        assert_eq!(retry_delay(&lost, 0, None), Some(Duration::from_secs(1)));
        assert_eq!(retry_delay(&other, 0, None), None);
        // While the network is still down, signaling fails in many ways.
        assert_eq!(retry_delay(&other, 9, brief), Some(Duration::from_secs(8)));
        assert_eq!(retry_delay(&refused, 1, brief), None);
        assert_eq!(retry_delay(&lost, 9, Some(RECONNECT_FOR)), None);
    }
}
