//! Local always-listening wake-word and stop-word controller for hands-free control.
mod audio;
mod bpe;
mod fbank;
mod kws;
pub mod model;

use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    options::{Options, WakeConfig},
    protocol::Trace,
    session::{ConnectionState, ControlCommand, SessionEvent},
};

pub use audio::{Chime, VoiceCues, play_chime};
pub use kws::{Detection, KeywordSpotter, WakeKind, WakePhase};

const TRIGGER_COOLDOWN: Duration = Duration::from_millis(1_500);

#[derive(Clone, Debug)]
pub enum WakeEvent {
    Status(String),
    Listening,
    Triggered(Detection),
    Error(String),
}

pub struct WakeHandle {
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

fn encode_phase(phase: WakePhase) -> u8 {
    match phase {
        WakePhase::Standby => 0,
        WakePhase::Active => 1,
    }
}

fn decode_phase(value: u8) -> WakePhase {
    if value == 0 {
        WakePhase::Standby
    } else {
        WakePhase::Active
    }
}

impl WakeHandle {
    pub fn start(
        config: WakeConfig,
        initial_phase: WakePhase,
        events: mpsc::UnboundedSender<WakeEvent>,
    ) -> Self {
        let phase = Arc::new(AtomicU8::new(encode_phase(initial_phase)));
        let cancel = CancellationToken::new();
        let phase_bg = phase.clone();
        let cancel_bg = cancel.clone();

        let task = tokio::spawn(async move {
            if let Err(e) = run_listener(config, phase_bg, cancel_bg, events.clone()).await {
                let _ = events.send(WakeEvent::Error(format!("{e:#}")));
            }
        });

        Self {
            phase,
            cancel,
            task,
        }
    }

    pub fn set_phase(&self, phase: WakePhase) {
        self.phase.store(encode_phase(phase), Ordering::Relaxed);
    }

    pub async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }
}

async fn run_listener(
    config: WakeConfig,
    phase: Arc<AtomicU8>,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<WakeEvent>,
) -> Result<()> {
    config.validate()?;

    #[cfg(not(windows))]
    if crate::options::executable("pacat").is_none() {
        anyhow::bail!("Install pacat for wake-word microphone access");
    }

    let model_dir = config.model_dir.clone();
    let status_tx = events.clone();
    let files = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        res = model::ensure_model(model_dir.as_deref(), |msg| {
            let _ = status_tx.send(WakeEvent::Status(msg.to_owned()));
        }) => res?,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }

    let _ = events.send(WakeEvent::Status(
        "Loading offline wake-word engine…".into(),
    ));
    let start_phrases = config.start_phrases.clone();
    let stop_phrases = config.stop_phrases.clone();
    let threshold = config.threshold;
    let spotter = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(()),
        res = tokio::task::spawn_blocking(move || {
            KeywordSpotter::load(&files, &start_phrases, &stop_phrases, threshold)
        }) => res.context("Wake-word loader panicked")??,
    };

    if cancel.is_cancelled() {
        return Ok(());
    }

    let mut mic = audio::MicStream::open()?;
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<f32>>(16);
    let _ = events.send(WakeEvent::Listening);

    let events_det = events.clone();
    let phase_det = phase.clone();
    let cancel_det = cancel.clone();
    let inference_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut spotter = spotter;
        let mut last_trigger: Option<Instant> = None;
        while let Some(chunk) = pcm_rx.blocking_recv() {
            if cancel_det.is_cancelled() {
                break;
            }
            spotter.set_phase(decode_phase(phase_det.load(Ordering::Relaxed)));
            if let Some(det) = spotter.accept_samples(&chunk)? {
                let now = Instant::now();
                let cooled_down = last_trigger
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= TRIGGER_COOLDOWN);
                if cooled_down {
                    last_trigger = Some(now);
                    let _ = events_det.send(WakeEvent::Triggered(det));
                }
            }
        }
        Ok(())
    });

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            chunk = mic.next_chunk() => {
                let Some(chunk) = chunk else {
                    if !cancel.is_cancelled() {
                        anyhow::bail!("Wake-word microphone stream closed unexpectedly");
                    }
                    break;
                };
                if pcm_tx.try_send(chunk).is_err() {
                    // Drop oldest/overflow chunks under heavy CPU load rather than stalling audio.
                }
            }
        }
    }

    drop(pcm_tx);
    drop(mic);
    match inference_task.await {
        Ok(res) => res,
        Err(e) => Err(anyhow::anyhow!("Wake-word inference panicked: {e}")),
    }
}

/// Run headless always-listening mode (`freefall --mode linux --wake-word`):
/// stays in local-only standby until a start phrase is spoken, runs a live
/// `--mic` session until a stop phrase, model `computer.hangup`, timeout, or
/// `Ctrl+C`, then returns to standby cleanly.
pub async fn run_headless(opts: Options) -> Result<()> {
    let wake_cfg = opts.wake_config();
    wake_cfg.validate()?;
    let trace = Trace::open(opts.trace.as_deref())?;

    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    let wake = WakeHandle::start(wake_cfg.clone(), WakePhase::Standby, wake_tx);

    struct Active {
        control: mpsc::Sender<ControlCommand>,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    let (session_ev_tx, mut session_ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let mut active: Option<Active> = None;

    println!(
        "[WAKE] Starting hands-free listener (start: \"{}\", stop: \"{}\") — press Ctrl+C to exit",
        wake_cfg.primary_start_phrase(),
        wake_cfg.primary_stop_phrase()
    );

    let result: Result<()> = loop {
        if active.as_ref().is_some_and(|s| s.task.is_finished()) {
            active = None;
            wake.set_phase(WakePhase::Standby);
        }

        tokio::select! {
            signal = crate::interrupt() => {
                println!("[WAKE] Shutting down");
                break signal;
            }
            ev = session_ev_rx.recv() => {
                if let Some(ev) = ev {
                    match ev {
                        SessionEvent::State(ConnectionState::Connected) => {
                            if wake_cfg.chimes {
                                play_chime(Chime::Ready);
                            }
                            println!("[WAKE] Live — say \"{}\" to stop", wake_cfg.primary_stop_phrase());
                        }
                        SessionEvent::State(ConnectionState::Disconnected) => {
                            if let Some(session) = active.take() {
                                let _ =
                                    tokio::time::timeout(Duration::from_secs(2), session.task).await;
                            }
                            wake.set_phase(WakePhase::Standby);
                            println!("[WAKE] Standby — listening locally for \"{}\"", wake_cfg.primary_start_phrase());
                        }
                        _ => {}
                    }
                }
            }
            ev = wake_rx.recv() => {
                let Some(ev) = ev else {
                    break Ok(());
                };
                match ev {
                    WakeEvent::Status(msg) => println!("[WAKE] {msg}"),
                    WakeEvent::Listening => {
                        println!(
                            "[WAKE] Standby — listening locally for \"{}\"",
                            wake_cfg.primary_start_phrase()
                        );
                    }
                    WakeEvent::Error(err) => {
                        break Err(anyhow::anyhow!("Wake-word listener failed: {err}"));
                    }
                    WakeEvent::Triggered(det) => match det.kind {
                        WakeKind::Start if active.is_none() => {
                            println!("[WAKE] Heard \"{}\" ({:.2}) — connecting…", det.phrase, det.score);
                            if wake_cfg.chimes {
                                play_chime(Chime::Wake);
                            }
                            wake.set_phase(WakePhase::Active);

                            let mut session_opts = opts.clone();
                            session_opts.mic = true;
                            let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
                            let cancel = CancellationToken::new();
                            let cancel_child = cancel.clone();
                            let trace_child = trace.clone();
                            let ev_tx = session_ev_tx.clone();
                            let task = tokio::spawn(async move {
                                let backend = match Backend::open(&session_opts).await {
                                    Ok(b) => b,
                                    Err(e) => {
                                        eprintln!("[WAKE] Backend error: {e:#}");
                                        let _ = ev_tx.send(SessionEvent::State(ConnectionState::Disconnected));
                                        return;
                                    }
                                };
                                if let Err(e) = crate::native::run_controlled(
                                    &session_opts,
                                    backend,
                                    trace_child,
                                    ctrl_rx,
                                    ev_tx,
                                    cancel_child,
                                ).await {
                                    eprintln!("[WAKE] Session error: {e:#}");
                                }
                            });
                            active = Some(Active {
                                control: ctrl_tx,
                                cancel,
                                task,
                            });
                        }
                        WakeKind::Stop if active.is_some() => {
                            println!("[WAKE] Heard \"{}\" ({:.2}) — stopping session", det.phrase, det.score);
                            if wake_cfg.chimes {
                                play_chime(Chime::Stop);
                            }
                            if let Some(session) = active.take() {
                                session.cancel.cancel();
                                let _ = session.control.try_send(ControlCommand::Disconnect);
                                let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
                            }
                            wake.set_phase(WakePhase::Standby);
                        }
                        _ => {}
                    }
                }
            }
        }
    };

    if let Some(session) = active.take() {
        session.cancel.cancel();
        let _ = session.control.try_send(ControlCommand::Disconnect);
        let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
    }
    wake.stop().await;
    result
}
