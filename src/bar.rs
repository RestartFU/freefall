//! Native floating desktop control bar (`--bar`) driven by `eframe` / `egui`.
//! Drives Freefall's native Rust WebRTC pipeline and Wayland click-through overlay
//! directly, without requiring Chrome.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Pos2, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};
use serde_json::json;
use tokio::{
    runtime::Handle,
    sync::{mpsc, watch},
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    brand, demo,
    discord::{self, Gate, Monitor},
    ink::Tone,
    memory, opencode,
    options::{BarTheme, Engine, Mode, Options},
    protocol::{Screen, Trace},
    renderer::Renderer,
    session::{ConnectionState, ControlCommand, SessionEvent},
    wake::{Chime, WakeEvent, WakeHandle, WakeKind, WakePhase, play_chime},
};

pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(800);
const BAR_WIDTH: f32 = 680.0;
const BAR_HEIGHT_INITIAL: f32 = 104.0;
const LOG_HEIGHT: f32 = 220.0;

/// Detects two Escape presses within a short window (`Esc Esc` emergency stop).
#[derive(Clone, Debug)]
pub struct DoubleEscape {
    last_press: Option<Instant>,
    window: Duration,
}

impl Default for DoubleEscape {
    fn default() -> Self {
        Self::new()
    }
}

impl DoubleEscape {
    pub fn new() -> Self {
        Self::with_window(DOUBLE_ESCAPE_WINDOW)
    }

    pub fn with_window(window: Duration) -> Self {
        Self {
            last_press: None,
            window,
        }
    }

    /// Record an Escape press at `now`. Returns `true` when triggered by a second
    /// press within the window, resetting the detector.
    pub fn record(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_press
            && now.saturating_duration_since(prev) <= self.window
        {
            self.last_press = None;
            return true;
        }
        self.last_press = Some(now);
        false
    }

    /// True if a first Escape was pressed and the confirmation window is still open.
    pub fn armed_at(&self, now: Instant) -> bool {
        self.last_press
            .is_some_and(|prev| now.saturating_duration_since(prev) <= self.window)
    }

    pub fn reset(&mut self) {
        self.last_press = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Reply,
    Status,
    Warning,
    Error,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub kind: LogKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarAction {
    Connect {
        engine: Engine,
        prompt: Option<String>,
        mic: bool,
        overlay: bool,
        hyprland_bindings: bool,
    },
    SendText(String),
    Disconnect,
    EmergencyStop,
    SetWakeWord(bool),
    SetEngine(Engine),
    /// Listen only while muted on Discord.
    SetDiscord(bool),
    UpdatePrefs {
        overlay: bool,
        hyprland_bindings: bool,
    },
    TestOverlay {
        overlay: bool,
    },
    ClearOverlay,
    Shutdown,
}

#[derive(Clone, Debug)]
enum BarEvent {
    Session(SessionEvent),
    WakeStatus { listening: bool, text: String },
    WakeError(String),
    Discord(discord::Status),
}

/// Pure, UI-independent state machine for the floating control bar.
#[derive(Debug)]
pub struct BarState {
    pub base_opts: Options,
    /// Who runs the next session, or the current one.
    pub engine: Engine,
    pub connection: ConnectionState,
    pub prompt_draft: String,
    pub mic: bool,
    pub wake_word: bool,
    pub wake_ready: bool,
    pub overlay: bool,
    pub hyprland_bindings: bool,
    pub status_line: String,
    pub status_tone: Tone,
    pub log_open: bool,
    pub logs: VecDeque<LogEntry>,
    pub double_escape: DoubleEscape,
    /// Increases when Skydive changes the saved instructions.
    pub instructions_revision: u64,
    /// Set while Skydive may hear the user only when they are muted on Discord.
    pub discord: Option<discord::Status>,
}

impl BarState {
    pub fn new(opts: Options) -> Self {
        let mic = opts.mic;
        let wake_word = opts.wake_word_enabled();
        let overlay = !opts.no_overlay && opts.mode != Mode::Android;
        let hyprland_bindings = opts.share_hyprland_bindings();
        let prompt_draft = opts.prompt().to_owned();
        let status_line = if wake_word {
            "Starting wake-word listener…".into()
        } else {
            String::new()
        };
        Self {
            engine: opts.engine.unwrap_or_default(),
            base_opts: opts,
            connection: ConnectionState::Disconnected,
            prompt_draft,
            mic,
            wake_word,
            wake_ready: false,
            overlay,
            hyprland_bindings,
            status_line,
            status_tone: Tone::Info,
            log_open: false,
            logs: VecDeque::new(),
            double_escape: DoubleEscape::new(),
            instructions_revision: 0,
            discord: None,
        }
    }

    pub fn wake_standby_status(&self) -> String {
        let cfg = self.base_opts.wake_config();
        format!("Listening locally for “{}”", cfg.primary_start_phrase())
    }

    pub fn toggle_wake_word(&mut self, enabled: bool) -> BarAction {
        self.wake_word = enabled;
        self.wake_ready = false;
        if enabled {
            if !self.is_active() {
                self.status_line = "Starting wake-word listener…".into();
                self.status_tone = Tone::Info;
            }
        } else if !self.is_active() {
            self.status_line = "Wake-word listening off".into();
            self.status_tone = Tone::Info;
        }
        BarAction::SetWakeWord(enabled)
    }

    pub fn set_discord(&mut self, enabled: bool) -> BarAction {
        self.discord = enabled.then_some(discord::Status::Connecting);
        BarAction::SetDiscord(enabled)
    }

    /// Only Skydive understands speech.
    pub fn hears(&self) -> bool {
        self.engine == Engine::Codex
    }

    pub fn set_engine(&mut self, engine: Engine) -> Option<BarAction> {
        if self.is_active() || self.engine == engine {
            return None;
        }
        self.engine = engine;
        self.status_line = match engine {
            Engine::Codex => "Codex: talk or type. Uses your Codex plan",
            Engine::Opencode => "OpenCode with DeepSeek: type your requests. It does not hear you",
        }
        .into();
        self.status_tone = Tone::Info;
        Some(BarAction::SetEngine(engine))
    }

    fn connecting_text(&self) -> &'static str {
        match self.engine {
            Engine::Codex => "Connecting to Skydive…",
            Engine::Opencode => "Starting OpenCode…",
        }
    }

    fn connected_text(&self) -> &'static str {
        match self.engine {
            Engine::Codex => "Connected to Skydive",
            Engine::Opencode => "OpenCode is ready",
        }
    }

    /// Why Skydive cannot hear the user right now, if Discord is the reason.
    pub fn mic_paused(&self) -> Option<&'static str> {
        use discord::Status;
        if !self.hears() {
            return None;
        }
        if !self.mic && !(self.wake_word && self.is_active()) {
            return None;
        }
        match self.discord.as_ref()? {
            Status::Muted => None,
            Status::Unmuted => Some("Not listening: unmuted on Discord"),
            Status::Approve => Some("Not listening: allow access in Discord"),
            Status::Connecting | Status::Waiting => Some("Not listening: waiting for Discord"),
            Status::Failed(_) => Some("Not listening: Discord needs setup"),
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.connection,
            ConnectionState::Connecting | ConnectionState::Connected
        )
    }

    /// Text worth its own message area, beyond the plain connection state.
    pub fn headline(&self) -> Option<(&str, Tone)> {
        let routine = [
            "",
            self.connecting_text(),
            self.connected_text(),
            "Disconnected",
            "Overlay cleared",
        ];
        (!routine.contains(&self.status_line.as_str()))
            .then_some((self.status_line.as_str(), self.status_tone))
    }

    pub fn push_log(&mut self, kind: LogKind, text: impl Into<String>) {
        self.logs.push_back(LogEntry {
            kind,
            text: text.into(),
        });
    }

    /// Build session `Options` reflecting the bar's current toggles and optional prompt.
    pub fn session_options(&self, prompt: Option<String>) -> Options {
        let mut opts = self.base_opts.clone();
        opts.mic = self.mic;
        opts.no_overlay = !self.overlay;
        opts.set_share_hyprland_bindings(self.hyprland_bindings);
        opts.set_prompt(prompt);
        opts
    }

    /// Handle submitting the prompt input box.
    /// Starts a session if disconnected, or sends mid-session text if already active.
    pub fn submit_prompt(&mut self) -> Option<BarAction> {
        if self.prompt_draft.trim().is_empty() {
            return None;
        }
        if !self.is_active() {
            return self.connect_action();
        }
        let text = self.prompt_draft.trim().to_owned();
        self.prompt_draft.clear();
        self.push_log(LogKind::User, format!("You: {text}"));
        Some(BarAction::SendText(text))
    }

    fn session_action(&mut self) -> Option<BarAction> {
        let reason = match self.connection {
            ConnectionState::Disconnected => return self.connect_action(),
            ConnectionState::Connecting => "Connection canceled",
            ConnectionState::Connected => "Stopped — input released and overlay cleared",
            ConnectionState::Demo => "Overlay preview stopped",
        };
        self.mark_stopped(reason, Tone::Info);
        Some(BarAction::Disconnect)
    }

    pub fn connect_action(&mut self) -> Option<BarAction> {
        if self.is_active() {
            return None;
        }
        let draft = self.prompt_draft.trim().to_owned();
        let prompt = if draft.is_empty() {
            None
        } else {
            self.prompt_draft.clear();
            self.push_log(LogKind::User, format!("You: {draft}"));
            Some(draft)
        };
        self.connection = ConnectionState::Connecting;
        self.status_line = self.connecting_text().into();
        self.status_tone = Tone::Info;
        Some(BarAction::Connect {
            engine: self.engine,
            prompt,
            mic: self.mic && self.hears(),
            overlay: self.overlay,
            hyprland_bindings: self.hyprland_bindings,
        })
    }

    fn mark_stopped(&mut self, reason: &str, tone: Tone) {
        self.double_escape.reset();
        self.connection = ConnectionState::Disconnected;
        self.apply_event(SessionEvent::Status {
            text: reason.to_owned(),
            tone,
        });
    }

    pub fn trigger_emergency_stop(&mut self, reason: &str) -> BarAction {
        self.mark_stopped(reason, Tone::Warning);
        BarAction::EmergencyStop
    }

    pub fn handle_escape(&mut self, now: Instant) -> Option<BarAction> {
        if self.double_escape.record(now) {
            Some(self.trigger_emergency_stop(
                "Emergency stop (Esc Esc) — session stopped, input released, overlay cleared",
            ))
        } else {
            None
        }
    }

    pub fn apply_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::State(state) => {
                self.connection = state;
                match state {
                    ConnectionState::Connecting => {
                        self.status_line = self.connecting_text().into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Connected => {
                        self.status_line = self.connected_text().into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Demo => {
                        self.status_line = "Overlay preview active".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Disconnected => {
                        if self.status_line == self.connecting_text()
                            || self.status_line == self.connected_text()
                            || self.status_line == opencode::WORKING
                            || self.status_line == crate::session::SAFETY_CHECK
                        {
                            self.status_line = if self.wake_word && self.wake_ready {
                                self.wake_standby_status()
                            } else {
                                "Disconnected".into()
                            };
                            self.status_tone = Tone::Info;
                        }
                    }
                }
            }
            SessionEvent::Status { text, tone } => {
                self.status_tone = tone;
                if text.trim().is_empty() {
                    if self.connection == ConnectionState::Connected {
                        self.status_line = self.connected_text().into();
                    }
                } else {
                    self.status_line = text.clone();
                    let kind = match tone {
                        Tone::Info => LogKind::Status,
                        Tone::Warning => LogKind::Warning,
                        Tone::Error => LogKind::Error,
                    };
                    self.push_log(kind, text);
                }
            }
            SessionEvent::Reply(text) => {
                self.status_line = text.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Reply, text);
            }
            SessionEvent::InstructionsChanged(text) => {
                self.instructions_revision += 1;
                self.status_line = text.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, text);
            }
            SessionEvent::Log(line) => {
                let kind = if line.contains("error") || line.contains("failed") {
                    self.status_line = line.clone();
                    self.status_tone = Tone::Error;
                    LogKind::Error
                } else {
                    LogKind::Status
                };
                self.push_log(kind, line);
            }
            SessionEvent::Cleared => {
                self.push_log(LogKind::Status, "Overlay cleared");
                if self.connection == ConnectionState::Demo {
                    self.connection = ConnectionState::Disconnected;
                }
                self.status_line = "Overlay cleared".into();
                self.status_tone = Tone::Info;
            }
        }
    }

    fn apply_bar_event(&mut self, event: BarEvent) {
        match event {
            BarEvent::Session(ev) => self.apply_event(ev),
            BarEvent::WakeStatus { listening, text } => {
                self.wake_ready = listening;
                if !self.is_active() {
                    self.status_line = text.clone();
                    self.status_tone = Tone::Info;
                }
                self.push_log(LogKind::Status, text);
            }
            // A late report after the feature was turned off means nothing.
            BarEvent::Discord(status) if self.discord.is_some() => {
                if let discord::Status::Failed(text) = &status {
                    self.push_log(LogKind::Error, text.clone());
                }
                self.discord = Some(status);
            }
            BarEvent::Discord(_) => {}
            BarEvent::WakeError(err) => {
                self.wake_word = false;
                self.wake_ready = false;
                let msg = format!("Wake-word error: {err}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Error;
                self.push_log(LogKind::Error, msg);
            }
        }
    }
}

struct ActiveSession {
    control: mpsc::Sender<ControlCommand>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct PreviewOverlay {
    renderer: Renderer,
    screen: Screen,
}

async fn clear_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.as_ref() {
        let _ = p
            .renderer
            .apply(&json!({"type": "annotations.clear"}))
            .await;
        let _ = p.renderer.status("", Tone::Info).await;
    }
}

async fn drop_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.take() {
        let _ = p.renderer.reset().await;
    }
}

fn emit(
    tx: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    event: BarEvent,
) {
    let _ = tx.send(event);
    if let Some(ctx) = repaint.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

fn emit_session(
    tx: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    event: SessionEvent,
) {
    emit(tx, repaint, BarEvent::Session(event));
}

async fn stop_active(active: &mut Option<ActiveSession>) {
    if let Some(session) = active.take() {
        session.cancel.cancel();
        let _ = session.control.try_send(ControlCommand::Disconnect);
        let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn start_session(
    base_opts: &Options,
    trace: &Trace,
    engine: Engine,
    prompt: Option<String>,
    mic: bool,
    overlay: bool,
    hyprland_bindings: bool,
    events: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    state_notify: &mpsc::UnboundedSender<ConnectionState>,
) -> Option<ActiveSession> {
    let mut session_opts = base_opts.clone();
    session_opts.engine = Some(engine);
    session_opts.mic = mic;
    session_opts.no_overlay = !overlay;
    session_opts.set_share_hyprland_bindings(hyprland_bindings);
    session_opts.set_prompt(prompt);

    #[cfg(not(windows))]
    if session_opts.mic && crate::options::executable("pacat").is_none() {
        emit_session(
            events,
            repaint,
            SessionEvent::Log("Microphone error: install pacat for microphone access".into()),
        );
        emit_session(
            events,
            repaint,
            SessionEvent::State(ConnectionState::Disconnected),
        );
        let _ = state_notify.send(ConnectionState::Disconnected);
        return None;
    }

    let (ctrl_tx, ctrl_rx) = mpsc::channel(32);
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let trace_clone = trace.clone();
    let events_clone = events.clone();
    let repaint_clone = repaint.clone();
    let state_notify_open = state_notify.clone();

    // Forward SessionEvents while waking the egui viewport immediately.
    let (inner_tx, mut inner_rx) = mpsc::unbounded_channel();
    let forward_events = events.clone();
    let forward_repaint = repaint.clone();
    let state_notify_fwd = state_notify.clone();
    tokio::spawn(async move {
        while let Some(ev) = inner_rx.recv().await {
            if let SessionEvent::State(state) = ev {
                let _ = state_notify_fwd.send(state);
            }
            emit_session(&forward_events, &forward_repaint, ev);
        }
    });

    let task = tokio::spawn(async move {
        emit_session(
            &events_clone,
            &repaint_clone,
            SessionEvent::State(ConnectionState::Connecting),
        );
        let opened = tokio::select! {
            biased;
            _ = cancel_child.cancelled() => return,
            opened = Backend::open(&session_opts) => opened,
        };
        let backend = match opened {
            Ok(backend) => backend,
            Err(e) => {
                emit_session(
                    &events_clone,
                    &repaint_clone,
                    SessionEvent::Log(format!("Backend error: {e:#}")),
                );
                emit_session(
                    &events_clone,
                    &repaint_clone,
                    SessionEvent::State(ConnectionState::Disconnected),
                );
                let _ = state_notify_open.send(ConnectionState::Disconnected);
                return;
            }
        };
        let opts = &session_opts;
        let ended = match engine {
            Engine::Codex => {
                crate::native::run_controlled(
                    opts,
                    backend,
                    trace_clone,
                    ctrl_rx,
                    inner_tx,
                    cancel_child,
                )
                .await
            }
            Engine::Opencode => {
                opencode::run_controlled(
                    opts,
                    backend,
                    trace_clone,
                    ctrl_rx,
                    inner_tx,
                    cancel_child,
                )
                .await
            }
        };
        if let Err(e) = ended {
            eprintln!("[BAR] Session ended with error: {e:#}");
        }
    });

    Some(ActiveSession {
        control: ctrl_tx,
        cancel,
        task,
    })
}

/// Where the Discord settings live, and whether the feature is on.
fn discord_settings(opts: &Options) -> (Option<std::path::PathBuf>, bool) {
    let path = (cfg!(unix) && opts.mode != Mode::Android)
        .then(discord::Config::path)
        .flatten();
    // An unreadable file may have had it on. The monitor then reports what is wrong.
    let enabled = path.as_ref().is_some_and(|path| {
        discord::Config::load(path).map_or(true, |config| config.enabled && config.ready())
    });
    (path, enabled)
}

fn spawn_driver(
    runtime: &Handle,
    mut base_opts: Options,
    trace: Trace,
    mut actions: mpsc::UnboundedReceiver<BarAction>,
    events: mpsc::UnboundedSender<BarEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
) -> tokio::task::JoinHandle<()> {
    runtime.spawn(async move {
        let (mic_open, gate) = watch::channel(true);
        let (discord_path, enabled) = discord_settings(&base_opts);
        base_opts.mic_gate = Gate::new(gate.clone());
        let follow = |enabled: bool| {
            // Closed until Discord confirms the user is muted.
            mic_open.send_replace(!enabled);
            let path = discord_path.clone().filter(|_| enabled)?;
            let (events, repaint) = (events.clone(), repaint.clone());
            let report = move |status| emit(&events, &repaint, BarEvent::Discord(status));
            let monitor = Monitor::new(path, mic_open.clone(), report);
            Some(tokio::spawn(monitor.run()))
        };
        let mut discord = follow(enabled);
        let mut active: Option<ActiveSession> = None;
        let mut preview: Option<PreviewOverlay> = None;
        let wake_cfg = base_opts.wake_config();
        let mut wake: Option<WakeHandle> = None;
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel::<WakeEvent>();
        let (state_tx, mut state_rx) = mpsc::unbounded_channel::<ConnectionState>();
        let mut pref_overlay = !base_opts.no_overlay && base_opts.mode != Mode::Android;
        let mut pref_hyprland_bindings = base_opts.share_hyprland_bindings();
        let mut pref_engine = base_opts.engine.unwrap_or_default();

        if base_opts.wake_word_enabled() {
            wake = Some(WakeHandle::start(
                wake_cfg.clone(),
                WakePhase::Standby,
                wake_tx.clone(),
            ));
        }

        loop {
            if active.as_ref().is_some_and(|s| s.task.is_finished()) {
                active = None;
                if let Some(w) = &wake {
                    w.set_phase(WakePhase::Standby);
                }
            }

            tokio::select! {
                state = state_rx.recv() => {
                    if let Some(state) = state {
                        match state {
                            ConnectionState::Connected => {
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                    if wake_cfg.chimes {
                                        play_chime(Chime::Ready);
                                    }
                                }
                            }
                            ConnectionState::Disconnected => {
                                if let Some(session) = active.take() {
                                    let _ =
                                        tokio::time::timeout(Duration::from_secs(2), session.task)
                                            .await;
                                }
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Standby);
                                }
                            }
                            ConnectionState::Connecting => {
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                }
                            }
                            ConnectionState::Demo => {}
                        }
                    }
                }
                wake_ev = wake_rx.recv() => {
                    let Some(wake_ev) = wake_ev else {
                        continue;
                    };
                    if wake.is_none() {
                        continue;
                    }
                    match wake_ev {
                        WakeEvent::Status(text) => {
                            emit(&events, &repaint, BarEvent::WakeStatus { listening: false, text });
                        }
                        WakeEvent::Listening => {
                            let text = format!(
                                "Listening locally for “{}”",
                                wake_cfg.primary_start_phrase()
                            );
                            emit(&events, &repaint, BarEvent::WakeStatus { listening: true, text });
                        }
                        WakeEvent::Error(err) => {
                            if let Some(w) = wake.take() {
                                w.stop().await;
                            }
                            emit(&events, &repaint, BarEvent::WakeError(err));
                        }
                        WakeEvent::Triggered(det) => match det.kind {
                            // Said to people on Discord, not to Freefall.
                            WakeKind::Start if !*gate.borrow() => {}
                            WakeKind::Start if pref_engine != Engine::Codex => {
                                let text = "OpenCode does not hear you. Choose Codex to talk";
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Status {
                                        text: text.into(),
                                        tone: Tone::Warning,
                                    },
                                );
                            }
                            WakeKind::Start if active.is_none() => {
                                drop_preview(&mut preview).await;
                                if wake_cfg.chimes {
                                    play_chime(Chime::Wake);
                                }
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                }
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Status {
                                        text: format!("Heard “{}” — connecting…", det.phrase),
                                        tone: Tone::Info,
                                    },
                                );
                                active = start_session(
                                    &base_opts,
                                    &trace,
                                    Engine::Codex,
                                    None,
                                    true,
                                    pref_overlay,
                                    pref_hyprland_bindings,
                                    &events,
                                    &repaint,
                                    &state_tx,
                                );
                                if active.is_none()
                                    && let Some(w) = &wake
                                {
                                    w.set_phase(WakePhase::Standby);
                                }
                            }
                            WakeKind::Stop if active.is_some() => {
                                if wake_cfg.chimes {
                                    play_chime(Chime::Stop);
                                }
                                stop_active(&mut active).await;
                                drop_preview(&mut preview).await;
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Standby);
                                }
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::State(ConnectionState::Disconnected),
                                );
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Status {
                                        text: format!(
                                            "Heard “{}” — session stopped, input released, overlay cleared",
                                            det.phrase
                                        ),
                                        tone: Tone::Warning,
                                    },
                                );
                            }
                            _ => {}
                        },
                    }
                }
                action = actions.recv() => {
                    let Some(action) = action else {
                        break;
                    };
                    match action {
                        BarAction::Connect {
                            engine,
                            prompt,
                            mic,
                            overlay,
                            hyprland_bindings,
                        } => {
                            pref_overlay = overlay;
                            pref_hyprland_bindings = hyprland_bindings;
                            stop_active(&mut active).await;
                            drop_preview(&mut preview).await;
                            if let Some(w) = &wake {
                                w.set_phase(WakePhase::Active);
                            }
                            active = start_session(
                                &base_opts,
                                &trace,
                                engine,
                                prompt,
                                mic,
                                overlay,
                                hyprland_bindings,
                                &events,
                                &repaint,
                                &state_tx,
                            );
                            if active.is_none()
                                && let Some(w) = &wake
                            {
                                w.set_phase(WakePhase::Standby);
                            }
                        }
                        BarAction::SendText(text) => {
                            if let Some(session) = &active
                                && session
                                    .control
                                    .send(ControlCommand::SubmitText(text))
                                    .await
                                    .is_err()
                            {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Session is no longer accepting input".into()),
                                );
                            }
                        }
                        BarAction::Disconnect | BarAction::EmergencyStop => {
                            stop_active(&mut active).await;
                            drop_preview(&mut preview).await;
                            if let Some(w) = &wake {
                                w.set_phase(WakePhase::Standby);
                            }
                            emit_session(
                                &events,
                                &repaint,
                                SessionEvent::State(ConnectionState::Disconnected),
                            );
                        }
                        BarAction::SetWakeWord(enabled) => {
                            if enabled {
                                if wake.is_none() {
                                    let phase = if active.is_some() {
                                        WakePhase::Active
                                    } else {
                                        WakePhase::Standby
                                    };
                                    wake = Some(WakeHandle::start(
                                        wake_cfg.clone(),
                                        phase,
                                        wake_tx.clone(),
                                    ));
                                }
                            } else if let Some(w) = wake.take() {
                                w.stop().await;
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Wake-word listener stopped".into()),
                                );
                            }
                        }
                        BarAction::SetEngine(engine) => {
                            pref_engine = engine;
                            if let Err(e) = opencode::save_engine(engine) {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log(format!("Settings error: {e:#}")),
                                );
                            }
                        }
                        BarAction::SetDiscord(enabled) => {
                            if let Some(task) = discord.take() {
                                task.abort();
                                let _ = task.await;
                            }
                            discord = follow(enabled);
                        }
                        BarAction::UpdatePrefs {
                            overlay,
                            hyprland_bindings,
                        } => {
                            pref_overlay = overlay;
                            pref_hyprland_bindings = hyprland_bindings;
                        }
                        BarAction::TestOverlay { overlay } => {
                            if !overlay {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Enable Overlay toggle to test ink".into()),
                                );
                                continue;
                            }
                            if let Some(session) = &active {
                                let _ = session.control.send(ControlCommand::TestOverlay).await;
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Drew test overlay on active session".into()),
                                );
                                continue;
                            }
                            if preview.is_none() {
                                match demo::open_preview_renderer(&base_opts).await {
                                    Ok((renderer, screen, is_desktop_overlay)) => {
                                        let label = if is_desktop_overlay {
                                            "Desktop overlay ready"
                                        } else {
                                            "Sandbox overlay ready (no desktop overlay available)"
                                        };
                                        emit_session(&events, &repaint, SessionEvent::Log(label.into()));
                                        preview = Some(PreviewOverlay { renderer, screen });
                                    }
                                    Err(e) => {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log(format!("Overlay error: {e:#}")),
                                        );
                                        continue;
                                    }
                                }
                            }
                            if let Some(p) = preview.as_ref() {
                                let _ = p
                                    .renderer
                                    .status("freefall Overlay Test — click right through", Tone::Info)
                                    .await;
                                let mut ok = true;
                                for cmd in demo::sample_overlay_commands(p.screen) {
                                    if let Err(e) = p.renderer.apply(&cmd).await {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log(format!("Test overlay error: {e:#}")),
                                        );
                                        ok = false;
                                        break;
                                    }
                                }
                                if ok {
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::State(ConnectionState::Demo),
                                    );
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::Log(
                                            "Rendered sample click-through ink overlay".into(),
                                        ),
                                    );
                                }
                            }
                        }
                        BarAction::ClearOverlay => {
                            if let Some(session) = &active {
                                let _ = session.control.send(ControlCommand::ClearOverlay).await;
                            }
                            clear_preview(&mut preview).await;
                            emit_session(&events, &repaint, SessionEvent::Cleared);
                        }
                        BarAction::Shutdown => {
                            if let Some(w) = wake.take() {
                                w.stop().await;
                            }
                            stop_active(&mut active).await;
                            drop_preview(&mut preview).await;
                            break;
                        }
                    }
                }
            }
        }
        if let Some(task) = discord.take() {
            task.abort();
        }
        if let Some(w) = wake.take() {
            w.stop().await;
        }
        stop_active(&mut active).await;
        drop_preview(&mut preview).await;
    })
}

struct BarApp {
    state: BarState,
    palette: Palette,
    mark: egui::TextureHandle,
    actions: mpsc::UnboundedSender<BarAction>,
    events: mpsc::UnboundedReceiver<BarEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    requested_height: f32,
    resize_attempts: u32,
    live_since: Option<Instant>,
    focused_once: bool,
    instructions: InstructionsEditor,
    discord_setup: DiscordSetup,
}

/// Form for the Discord application that may read the user's mute state.
#[derive(Default)]
struct DiscordSetup {
    path: Option<std::path::PathBuf>,
    open: bool,
    id: String,
    secret: String,
    error: Option<String>,
}

impl DiscordSetup {
    /// Stores the choice for the next start. False means an application is needed first.
    fn store(&self, enabled: bool, application: Option<(&str, &str)>) -> Result<bool> {
        let path = self.path.as_ref().context("No settings folder")?;
        let mut config = discord::Config::load(path)?;
        if let Some((id, secret)) = application {
            config.set_application(id, secret)?;
        }
        if enabled && !config.ready() {
            return Ok(false);
        }
        config.enabled = enabled;
        config.save(path)?;
        Ok(true)
    }
}

/// Editor for the instructions applied to every session.
#[derive(Default)]
struct InstructionsEditor {
    open: bool,
    loaded: String,
    draft: String,
    revision: u64,
    /// Outcome of the last load or save, and whether it was a problem.
    notice: Option<(String, bool)>,
}

impl InstructionsEditor {
    fn changed(&self) -> bool {
        self.draft.trim() != self.loaded.trim()
    }

    fn load(&mut self, path: &std::path::Path) {
        match memory::load(path) {
            Ok(text) => {
                self.loaded = text.trim().to_owned();
                self.draft.clone_from(&self.loaded);
                self.notice = None;
            }
            Err(e) => self.notice = Some((format!("{e:#}"), true)),
        }
    }

    fn save(&mut self, path: &std::path::Path) {
        match memory::save_edited(path, &self.loaded, &self.draft) {
            Ok(text) => {
                self.draft.clone_from(&text);
                self.loaded = text;
                self.notice = Some(("Saved".into(), false));
            }
            Err(e) => self.notice = Some((format!("{e:#}"), true)),
        }
    }
}

impl BarApp {
    fn new(
        opts: Options,
        mark: egui::TextureHandle,
        actions: mpsc::UnboundedSender<BarAction>,
        events: mpsc::UnboundedReceiver<BarEvent>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        let (path, enabled) = discord_settings(&opts);
        let mut state = BarState::new(opts);
        state.discord = enabled.then_some(discord::Status::Connecting);
        Self {
            palette: Palette::for_theme(state.base_opts.bar_theme),
            state,
            mark,
            actions,
            events,
            repaint,
            requested_height: BAR_HEIGHT_INITIAL,
            resize_attempts: 0,
            live_since: None,
            focused_once: false,
            instructions: InstructionsEditor::default(),
            discord_setup: DiscordSetup {
                path,
                ..DiscordSetup::default()
            },
        }
    }

    fn dispatch(&self, action: BarAction) {
        let _ = self.actions.send(action);
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            let failed = match &event {
                BarEvent::Discord(discord::Status::Failed(text)) => Some(text.clone()),
                _ => None,
            };
            self.state.apply_bar_event(event);
            if failed.is_some() && self.state.discord.is_some() {
                // The fix is usually to enter the application again.
                self.discord_setup.open = true;
                self.discord_setup.error = failed;
                // Only the secret has to be entered again.
                if let Some(path) = &self.discord_setup.path
                    && self.discord_setup.id.is_empty()
                    && let Ok(config) = discord::Config::load(path)
                {
                    self.discord_setup.id = config.client_id;
                }
            }
        }
        if self.state.connection == ConnectionState::Connected {
            self.live_since.get_or_insert_with(Instant::now);
        } else {
            self.live_since = None;
        }
    }

    fn target(&self) -> &'static str {
        match self.state.base_opts.mode {
            Mode::Linux | Mode::Windows => "this desktop",
            Mode::Sandbox => "sandbox",
            Mode::Android => "Android",
        }
    }

    /// Keeps the window exactly as tall as its content. Equal size limits make
    /// tiling compositors float the bar.
    fn fit_height(&mut self, ctx: &egui::Context, content_height: f32) {
        let height = content_height.ceil();
        if (height - self.requested_height).abs() >= 0.5 {
            self.requested_height = height;
            self.resize_attempts = 0;
        } else if (ctx.content_rect().height() - height).abs() < 1.5 || self.resize_attempts >= 20 {
            // Tiling compositors may never agree to the size.
            return;
        }
        // A request made while the window is being mapped or resized can get lost.
        self.resize_attempts += 1;
        let size = Vec2::new(BAR_WIDTH, height);
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        // Measure again at the new size, since scroll areas depend on the space they get.
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    fn prompt_row(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.set_min_height(CONTROL);
            ui.spacing_mut().item_spacing.x = 10.0;
            let handle = ui
                .add(
                    egui::Image::new(&self.mark)
                        .fit_to_exact_size(Vec2::splat(28.0))
                        .alt_text("Freefall")
                        .sense(Sense::drag()),
                )
                .on_hover_cursor(egui::CursorIcon::Grab);
            if handle.drag_started() {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let state = self.state.connection;
                let has_draft = !self.state.prompt_draft.trim().is_empty();

                let session = session_button(ui, &p, state, has_draft);
                // A double-click on Stop must not start a new session.
                let repeated_start = state == ConnectionState::Disconnected
                    && (session.double_clicked() || session.triple_clicked());
                if session.clicked()
                    && !repeated_start
                    && let Some(action) = self.state.session_action()
                {
                    self.dispatch(action);
                }

                // A running session keeps its engine, and the text field gets the room.
                if !self.state.is_active() && self.state.base_opts.mode != Mode::Android {
                    let choices = [
                        (
                            Engine::Codex,
                            "Codex",
                            "Skydive with your Codex plan. Voice and text",
                        ),
                        (
                            Engine::Opencode,
                            "OpenCode",
                            "DeepSeek through the OpenCode CLI. Text only",
                        ),
                    ];
                    if let Some(engine) = segments(ui, &p, self.state.engine, &choices)
                        && let Some(action) = self.state.set_engine(engine)
                    {
                        self.dispatch(action);
                    }
                }

                let mut submit = false;
                if state == ConnectionState::Connected && has_draft {
                    submit =
                        icon_button(ui, &p, Icon::Send, "Send", IconStyle::Primary, true).clicked();
                }

                let input = ui.add_sized(
                    Vec2::new(ui.available_width(), CONTROL),
                    TextEdit::singleline(&mut self.state.prompt_draft)
                        // Keeps the focus when the buttons beside it come and go.
                        .id(egui::Id::unique("prompt"))
                        .font(FontId::proportional(17.0))
                        .text_color(p.text)
                        .frame(Frame::NONE)
                        .align(egui::Align2::LEFT_CENTER)
                        .hint_text(
                            RichText::new(if state == ConnectionState::Connected {
                                "Ask a follow-up"
                            } else {
                                "What should Freefall do?"
                            })
                            .size(17.0)
                            .color(p.faint),
                        ),
                );
                if !self.focused_once {
                    self.focused_once = true;
                    input.request_focus();
                }
                submit |= input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if submit && let Some(action) = self.state.submit_prompt() {
                    self.dispatch(action);
                    input.request_focus();
                }
            });
        });
    }

    fn message(&self, ui: &mut egui::Ui, armed: bool) {
        let p = self.palette;
        let (text, tone) = if armed {
            ("Press Esc again to stop everything", Tone::Warning)
        } else if let Some(headline) = self.state.headline() {
            headline
        } else {
            return;
        };
        let (fill, color) = match tone {
            Tone::Info => (p.surface, p.text),
            Tone::Warning => (p.warn_bg, p.amber),
            Tone::Error => (p.error_bg, p.red_text),
        };
        Frame::new()
            .fill(fill)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ScrollArea::vertical()
                    .id_salt("message")
                    .max_height(96.0)
                    .min_scrolled_height(96.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).size(13.5).color(color)).wrap(),
                        );
                    });
            });
    }

    fn connection_status(&self, ui: &mut egui::Ui) {
        let p = self.palette;
        let (label, color, pulse) = match self.state.connection {
            ConnectionState::Disconnected => {
                let label = match self.state.base_opts.mode {
                    Mode::Linux | Mode::Windows => "Ready".to_owned(),
                    _ => format!("Ready on {}", self.target()),
                };
                (label, p.faint, false)
            }
            ConnectionState::Connecting => ("Connecting".to_owned(), p.amber, true),
            ConnectionState::Connected => {
                let secs = self.live_since.map_or(0, |t| t.elapsed().as_secs());
                (
                    format!("Live  {}:{:02}", secs / 60, secs % 60),
                    p.live,
                    true,
                )
            }
            ConnectionState::Demo => ("Overlay preview".to_owned(), p.accent, false),
        };
        let (label, color, pulse) = match self.state.mic_paused() {
            Some(_) if self.state.connection == ConnectionState::Connected => {
                ("Not listening".to_owned(), p.amber, false)
            }
            _ => (label, color, pulse),
        };
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        if pulse {
            let wave = (ui.input(|i| i.time) * 2.4).sin() as f32 * 0.5 + 0.5;
            ui.painter()
                .circle_filled(rect.center(), 4.5 + wave * 2.5, color.gamma_multiply(0.28));
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        ui.painter().circle_filled(rect.center(), 3.5, color);
        ui.label(RichText::new(label).size(12.5).color(p.muted));
    }

    fn controls_row(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let ctx = ui.ctx().clone();
        let running = self.state.is_active();
        let wake_cfg = self.state.base_opts.wake_config();
        ui.horizontal(|ui| {
            ui.set_min_height(ICON_BUTTON);
            ui.spacing_mut().item_spacing.x = 6.0;
            self.connection_status(ui);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if icon_button(
                    ui,
                    &p,
                    Icon::Close,
                    "Close Freefall",
                    IconStyle::Ghost,
                    true,
                )
                .clicked()
                {
                    self.dispatch(BarAction::Shutdown);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                let style = if self.state.log_open {
                    IconStyle::Selected
                } else {
                    IconStyle::Ghost
                };
                if icon_button(ui, &p, Icon::Activity, "Activity", style, true).clicked() {
                    self.state.log_open = !self.state.log_open;
                }
                if let Some(path) = self.state.base_opts.instructions_path() {
                    let style = if self.instructions.open {
                        IconStyle::Selected
                    } else {
                        IconStyle::Ghost
                    };
                    let label = "Instructions for every session";
                    if icon_button(ui, &p, Icon::Bookmark, label, style, true).clicked() {
                        self.instructions.open = !self.instructions.open;
                        // Closing the panel keeps an unsaved draft.
                        if self.instructions.open && !self.instructions.changed() {
                            self.instructions.load(&path);
                        }
                    }
                }
                if icon_button(
                    ui,
                    &p,
                    Icon::Clear,
                    "Clear drawings from the screen",
                    IconStyle::Ghost,
                    true,
                )
                .clicked()
                {
                    self.dispatch(BarAction::ClearOverlay);
                }
                if icon_button(
                    ui,
                    &p,
                    Icon::Preview,
                    "Test drawing on the screen",
                    IconStyle::Ghost,
                    self.state.overlay,
                )
                .clicked()
                {
                    self.dispatch(BarAction::TestOverlay {
                        overlay: self.state.overlay,
                    });
                }

                ui.add_space(6.0);
                let (line, _) = ui.allocate_exact_size(Vec2::new(1.0, 16.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, p.border);
                ui.add_space(6.0);
                ui.spacing_mut().item_spacing.x = 4.0;

                if self.state.base_opts.mode == Mode::Linux
                    && crate::backend::capture::current_compositor()
                        == crate::backend::capture::Compositor::Hyprland
                {
                    let chip = toggle_chip(
                        ui,
                        &p,
                        &mut self.state.hyprland_bindings,
                        Icon::Keyboard,
                        "Shortcuts",
                        !running,
                        false,
                    )
                    .on_hover_text("Share described Hyprland Super shortcuts on the next session");
                    if chip.clicked() {
                        self.dispatch(BarAction::UpdatePrefs {
                            overlay: self.state.overlay,
                            hyprland_bindings: self.state.hyprland_bindings,
                        });
                    }
                }

                let overlay_supported = self.state.base_opts.mode != Mode::Android;
                let local_actions = self.state.base_opts.has_local_actions() && self.state.overlay;
                let chip = toggle_chip(
                    ui,
                    &p,
                    &mut self.state.overlay,
                    Icon::Pen,
                    if local_actions { "Draw + @ff" } else { "Draw" },
                    !running && overlay_supported,
                    false,
                )
                .on_hover_text(if local_actions {
                    "Let Freefall draw over your screen and run configured @ff actions"
                } else {
                    "Let Freefall draw over your screen. Clicks pass through"
                });
                if chip.clicked() {
                    self.dispatch(BarAction::UpdatePrefs {
                        overlay: self.state.overlay,
                        hyprland_bindings: self.state.hyprland_bindings,
                    });
                }

                let mut wake = self.state.wake_word;
                let waiting = self.state.wake_word && !self.state.wake_ready;
                let chip = toggle_chip(
                    ui,
                    &p,
                    &mut wake,
                    Icon::Wave,
                    "Wake word",
                    self.state.hears(),
                    waiting,
                )
                .on_hover_text(format!(
                    "Listen on this computer for “{}” to start and “{}” to stop",
                    wake_cfg.primary_start_phrase(),
                    wake_cfg.primary_stop_phrase()
                ));
                if chip.clicked() {
                    let action = self.state.toggle_wake_word(wake);
                    self.dispatch(action);
                }

                let hears = self.state.hears();
                toggle_chip(
                    ui,
                    &p,
                    &mut self.state.mic,
                    Icon::Mic,
                    "Mic",
                    !running && hears,
                    false,
                )
                .on_hover_text(if !hears {
                    "OpenCode takes typed requests only"
                } else if running {
                    "Stop the session to change the microphone"
                } else {
                    "Talk to Freefall during the next session"
                });

                if self.discord_setup.path.is_some() {
                    self.discord_chip(ui);
                }
            });
        });
    }

    fn discord_chip(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let mut on = self.state.discord.is_some();
        let waiting = on && self.state.discord != Some(discord::Status::Muted);
        let chip = toggle_chip(
            ui,
            &p,
            &mut on,
            Icon::Headset,
            "Discord",
            self.state.hears(),
            waiting,
        )
        .on_hover_text(
            self.state
                .mic_paused()
                .unwrap_or("Listen only while you are muted on Discord"),
        );
        if !chip.clicked() {
            return;
        }
        if !on && self.discord_setup.open {
            self.discord_setup.open = false;
        }
        match self.discord_setup.store(on, None) {
            Ok(true) => {}
            Ok(false) => {
                self.discord_setup.open = !self.discord_setup.open;
                return;
            }
            Err(e) => {
                // Still applies now, but not after a restart.
                let event = SessionEvent::Status {
                    text: format!("{e:#}"),
                    tone: Tone::Error,
                };
                self.state.apply_event(event);
            }
        }
        let action = self.state.set_discord(on);
        self.dispatch(action);
    }

    fn discord_form(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let mut connect = false;
        let form = &mut self.discord_setup;
        Frame::new()
            .fill(p.surface)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Connect Discord once")
                        .size(13.5)
                        .color(p.text),
                );
                let redirect = discord::REDIRECT;
                for step in [
                    "1.  Open the Discord developer page and press New Application. Any name works.".to_owned(),
                    format!("2.  In its OAuth2 page, add the redirect {redirect} and save."),
                    "3.  Copy the Client ID and Client Secret from that page into the fields below.".to_owned(),
                ] {
                    ui.label(RichText::new(step).size(13.0).color(p.muted));
                }
                ui.horizontal(|ui| {
                    ui.set_min_height(ICON_BUTTON);
                    for (value, hint, hidden) in [
                        (&mut form.id, "Client ID", false),
                        (&mut form.secret, "Client Secret", true),
                    ] {
                        Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0, p.border))
                            .corner_radius(CornerRadius::same(9))
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.add(
                                    TextEdit::singleline(value)
                                        .password(hidden)
                                        .font(FontId::proportional(13.0))
                                        .text_color(p.text)
                                        .frame(Frame::NONE)
                                        .desired_width(175.0)
                                        .hint_text(RichText::new(hint).size(13.0).color(p.muted)),
                                );
                            });
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ready = !form.id.trim().is_empty() && !form.secret.trim().is_empty();
                        connect = text_button(ui, &p, "Connect", ready).clicked();
                        if text_button(ui, &p, "Open page", true).clicked()
                            && let Err(e) = std::process::Command::new("xdg-open")
                                .arg(discord::DEVELOPER_PAGE)
                                .spawn()
                        {
                            form.error = Some(format!("Opening the page: {e}"));
                        }
                    });
                });
                let (text, color) = match &form.error {
                    Some(text) => (text.as_str(), p.red_text),
                    None => (
                        "Discord then asks you to allow it. Freefall only reads your voice settings.",
                        p.muted,
                    ),
                };
                ui.label(RichText::new(text).size(12.5).color(color));
            });
        if connect {
            match form.store(true, Some((&form.id, &form.secret))) {
                Ok(_) => {
                    *form = DiscordSetup {
                        path: form.path.take(),
                        ..DiscordSetup::default()
                    };
                    let action = self.state.set_discord(true);
                    self.dispatch(action);
                }
                Err(e) => form.error = Some(format!("{e:#}")),
            }
        }
    }

    fn instructions(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let Some(path) = self.state.base_opts.instructions_path() else {
            return;
        };
        let editor = &mut self.instructions;
        if editor.revision != self.state.instructions_revision && !editor.changed() {
            editor.load(&path);
        }
        editor.revision = self.state.instructions_revision;
        Frame::new()
            .fill(p.surface)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Instructions for every session")
                        .size(13.5)
                        .color(p.text),
                );
                ScrollArea::vertical()
                    .id_salt("instructions")
                    .max_height(150.0)
                    .min_scrolled_height(150.0)
                    .show(ui, |ui| {
                        ui.add(
                            TextEdit::multiline(&mut editor.draft)
                                .font(FontId::proportional(14.0))
                                .text_color(p.text)
                                .frame(Frame::NONE)
                                .desired_width(f32::INFINITY)
                                .desired_rows(4)
                                .hint_text(
                                    RichText::new(
                                        "One per line, such as “Open links in Firefox”. You can also tell Freefall to remember something.",
                                    )
                                    .size(14.0)
                                    .color(p.muted),
                                ),
                        );
                    });
                ui.horizontal(|ui| {
                    ui.set_min_height(ICON_BUTTON);
                    let (text, color) = match &editor.notice {
                        Some((text, true)) => (text.as_str(), p.red_text),
                        _ if editor.changed() => ("Not saved yet", p.amber),
                        Some((text, false)) => (text.as_str(), p.muted),
                        None => ("Sent to Skydive when a session starts", p.muted),
                    };
                    ui.label(RichText::new(text).size(12.5).color(color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if text_button(ui, &p, "Save", editor.changed()).clicked() {
                            editor.save(&path);
                        }
                    });
                });
            });
    }

    fn activity(&self, ui: &mut egui::Ui) {
        let p = self.palette;
        ScrollArea::vertical()
            .id_salt("activity")
            .max_height(LOG_HEIGHT)
            .min_scrolled_height(LOG_HEIGHT)
            .auto_shrink([false, true])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                if self.state.logs.is_empty() {
                    ui.label(
                        RichText::new("Your requests and Freefall’s replies will show up here.")
                            .size(13.0)
                            .color(p.muted),
                    );
                }
                for entry in &self.state.logs {
                    let bubble = match entry.kind {
                        LogKind::User => Some((p.primary, p.on_primary, Align::Max)),
                        LogKind::Reply => Some((p.surface, p.text, Align::Min)),
                        _ => None,
                    };
                    if let Some((fill, color, align)) = bubble {
                        let text = entry.text.strip_prefix("You: ").unwrap_or(&entry.text);
                        ui.with_layout(Layout::top_down(align), |ui| {
                            Frame::new()
                                .fill(fill)
                                .corner_radius(CornerRadius::same(12))
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_max_width(BAR_WIDTH * 0.7);
                                    ui.label(RichText::new(text).size(13.5).color(color));
                                });
                        });
                    } else {
                        let color = match entry.kind {
                            LogKind::Warning => p.amber,
                            LogKind::Error => p.red_text,
                            _ => p.muted,
                        };
                        ui.label(RichText::new(&entry.text).size(12.5).color(color));
                    }
                }
            });
    }
}

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    panel: Color32,
    surface: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    faint: Color32,
    primary: Color32,
    on_primary: Color32,
    accent: Color32,
    accent_bg: Color32,
    live: Color32,
    amber: Color32,
    warn_bg: Color32,
    red_text: Color32,
    error_bg: Color32,
}

impl Palette {
    const LIGHT: Self = Self {
        dark: false,
        panel: Color32::from_rgb(253, 253, 254),
        surface: Color32::from_rgb(241, 242, 245),
        border: Color32::from_rgb(221, 223, 229),
        text: Color32::from_rgb(22, 24, 29),
        muted: Color32::from_rgb(92, 97, 109),
        faint: Color32::from_rgb(138, 143, 155),
        primary: Color32::from_rgb(9, 107, 250),
        on_primary: Color32::WHITE,
        accent: Color32::from_rgb(8, 92, 214),
        accent_bg: Color32::from_rgb(226, 238, 255),
        live: Color32::from_rgb(240, 92, 24),
        amber: Color32::from_rgb(148, 80, 0),
        warn_bg: Color32::from_rgb(255, 243, 220),
        red_text: Color32::from_rgb(181, 32, 32),
        error_bg: Color32::from_rgb(254, 234, 233),
    };

    const DARK: Self = Self {
        dark: true,
        panel: Color32::from_rgb(22, 23, 27),
        surface: Color32::from_rgb(36, 38, 44),
        border: Color32::from_rgb(54, 57, 65),
        text: Color32::from_rgb(240, 241, 244),
        muted: Color32::from_rgb(163, 167, 178),
        faint: Color32::from_rgb(120, 125, 137),
        primary: Color32::from_rgb(28, 112, 240),
        on_primary: Color32::WHITE,
        accent: Color32::from_rgb(130, 186, 255),
        accent_bg: Color32::from_rgb(27, 48, 79),
        live: Color32::from_rgb(255, 127, 62),
        amber: Color32::from_rgb(247, 190, 104),
        warn_bg: Color32::from_rgb(58, 43, 22),
        red_text: Color32::from_rgb(255, 157, 151),
        error_bg: Color32::from_rgb(66, 31, 32),
    };

    fn for_theme(theme: BarTheme) -> Self {
        match theme {
            BarTheme::Light => Self::LIGHT,
            BarTheme::Dark => Self::DARK,
        }
    }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

/// Line icons painted as shapes, so they stay sharp at any scale.
#[derive(Clone, Copy)]
enum Icon {
    Mic,
    Headset,
    Wave,
    Pen,
    Keyboard,
    Preview,
    Clear,
    Activity,
    Bookmark,
    Close,
    Send,
}

/// Paints `icon` on a 16-unit grid centered on `center`.
fn paint_icon(painter: &egui::Painter, icon: Icon, center: Pos2, color: Color32) {
    let stroke = Stroke::new(1.5, color);
    let at = |x: f32, y: f32| center + Vec2::new(x - 8.0, y - 8.0);
    let path = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    match icon {
        Icon::Mic => {
            painter.rect_stroke(
                egui::Rect::from_min_max(at(5.75, 1.5), at(10.25, 9.5)),
                2.25,
                stroke,
                StrokeKind::Middle,
            );
            let cup: Vec<_> = (0..=12)
                .map(|i| {
                    let a = std::f32::consts::PI * i as f32 / 12.0;
                    (8.0 + 4.75 * a.cos(), 7.5 + 4.75 * a.sin())
                })
                .collect();
            path(&cup);
            path(&[(8.0, 12.25), (8.0, 14.5)]);
        }
        Icon::Headset => {
            let band: Vec<_> = (0..=12)
                .map(|i| {
                    let a = std::f32::consts::PI * (1.0 + i as f32 / 12.0);
                    (8.0 + 5.5 * a.cos(), 8.5 + 5.5 * a.sin())
                })
                .collect();
            path(&band);
            for x in [2.5, 13.5] {
                painter.rect_filled(
                    egui::Rect::from_center_size(at(x, 10.5), Vec2::new(3.2, 5.0)),
                    1.4,
                    color,
                );
            }
        }
        Icon::Wave => {
            for (x, h) in [(2.0, 1.5), (5.0, 4.0), (8.0, 6.0), (11.0, 3.0), (14.0, 1.5)] {
                path(&[(x, 8.0 - h), (x, 8.0 + h)]);
            }
        }
        Icon::Pen => {
            path(&[
                (2.5, 13.5),
                (3.5, 10.0),
                (11.0, 2.5),
                (13.5, 5.0),
                (6.0, 12.5),
                (2.5, 13.5),
            ]);
            path(&[(9.0, 4.5), (11.5, 7.0)]);
        }
        Icon::Keyboard => {
            painter.rect_stroke(
                egui::Rect::from_min_max(at(1.5, 3.5), at(14.5, 12.5)),
                2.0,
                stroke,
                StrokeKind::Middle,
            );
            path(&[(5.0, 10.0), (11.0, 10.0)]);
            for x in [4.5, 8.0, 11.5] {
                painter.circle_filled(at(x, 6.75), 0.9, color);
            }
        }
        Icon::Preview => {
            // Corner marks around a point: a target on the screen.
            for (x, y, dx, dy) in [
                (2.5, 2.5, 3.0, 3.0),
                (13.5, 2.5, -3.0, 3.0),
                (2.5, 13.5, 3.0, -3.0),
                (13.5, 13.5, -3.0, -3.0),
            ] {
                path(&[(x + dx, y), (x, y), (x, y + dy)]);
            }
            painter.circle_filled(at(8.0, 8.0), 2.0, color);
        }
        Icon::Clear => {
            path(&[
                (6.0, 13.0),
                (2.5, 9.5),
                (9.0, 3.0),
                (13.5, 7.5),
                (8.0, 13.0),
                (6.0, 13.0),
            ]);
            path(&[(5.75, 6.25), (10.25, 10.75)]);
            path(&[(8.0, 13.0), (14.0, 13.0)]);
        }
        Icon::Activity => {
            path(&[(2.5, 4.0), (13.5, 4.0)]);
            path(&[(2.5, 8.0), (13.5, 8.0)]);
            path(&[(2.5, 12.0), (9.0, 12.0)]);
        }
        Icon::Bookmark => {
            path(&[
                (4.0, 2.5),
                (12.0, 2.5),
                (12.0, 13.5),
                (8.0, 10.5),
                (4.0, 13.5),
                (4.0, 2.5),
            ]);
        }
        Icon::Close => {
            path(&[(4.0, 4.0), (12.0, 12.0)]);
            path(&[(12.0, 4.0), (4.0, 12.0)]);
        }
        Icon::Send => {
            path(&[(8.0, 13.0), (8.0, 3.0)]);
            path(&[(4.0, 7.0), (8.0, 3.0), (12.0, 7.0)]);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum IconStyle {
    Ghost,
    Selected,
    Primary,
}

const CONTROL: f32 = 38.0;
const ICON_BUTTON: f32 = 30.0;

/// Eases the hover fill so controls respond without flashing.
fn hover_amount(ui: &egui::Ui, response: &egui::Response, enabled: bool) -> f32 {
    ui.ctx().animate_bool_with_time(
        response.id.with("hover"),
        enabled && (response.hovered() || response.has_focus()),
        0.12,
    )
}

/// Empty space moves the window. Sensing clicks too makes egui wait for real movement:
/// with drags alone, pressing a button started a window move that swallowed the click.
fn window_drag(ui: &mut egui::Ui) -> egui::Response {
    ui.interact(
        ui.max_rect(),
        ui.scope_id().with("drag_background"),
        Sense::click_and_drag(),
    )
}

fn clickable(ui: &mut egui::Ui, size: Vec2, enabled: bool, label: &str) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (_, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn icon_button(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Icon,
    label: &str,
    style: IconStyle,
    enabled: bool,
) -> egui::Response {
    let size = if style == IconStyle::Primary {
        CONTROL
    } else {
        ICON_BUTTON
    };
    let response = clickable(ui, Vec2::splat(size), enabled, label);
    let hover = hover_amount(ui, &response, enabled);
    let (base, hovered, color) = match style {
        IconStyle::Ghost => (p.panel, p.surface, mix(p.muted, p.text, hover)),
        IconStyle::Selected => (p.accent_bg, mix(p.accent_bg, p.accent, 0.15), p.accent),
        IconStyle::Primary => (p.primary, mix(p.primary, p.on_primary, 0.14), p.on_primary),
    };
    let color = if enabled {
        color
    } else {
        mix(p.faint, p.panel, 0.45)
    };
    let radius = if style == IconStyle::Primary { 12 } else { 9 };
    ui.painter().rect_filled(
        response.rect,
        CornerRadius::same(radius),
        mix(base, hovered, hover),
    );
    paint_icon(ui.painter(), icon, response.rect.center(), color);
    response.on_hover_text(label)
}

fn toggle_chip(
    ui: &mut egui::Ui,
    p: &Palette,
    selected: &mut bool,
    icon: Icon,
    label: &str,
    enabled: bool,
    waiting: bool,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.5),
        Color32::PLACEHOLDER,
    );
    let size = Vec2::new(galley.size().x + 40.0, ICON_BUTTON);
    let mut response = clickable(ui, size, enabled, label);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, *selected, label)
    });
    if response.clicked() {
        *selected = !*selected;
        response.mark_changed();
    }
    let hover = hover_amount(ui, &response, enabled);
    let on = ui
        .ctx()
        .animate_bool_with_time(response.id.with("on"), *selected, 0.15);
    let (on_bg, on_text) = if waiting {
        (p.warn_bg, p.amber)
    } else {
        (p.accent_bg, p.accent)
    };
    let fill = mix(mix(p.panel, p.surface, hover), on_bg, on);
    let mut color = mix(p.muted, on_text, on);
    if !enabled {
        color = mix(color, p.panel, 0.4);
    }
    let rect = response.rect;
    ui.painter().rect_filled(rect, CornerRadius::same(9), fill);
    paint_icon(
        ui.painter(),
        icon,
        Pos2::new(rect.left() + 17.0, rect.center().y),
        color,
    );
    if !*selected {
        // A slash marks "off" without relying on color alone.
        let c = Pos2::new(rect.left() + 17.0, rect.center().y);
        ui.painter().line_segment(
            [c + Vec2::new(-6.5, -6.5), c + Vec2::new(6.5, 6.5)],
            Stroke::new(4.0, fill),
        );
        ui.painter().line_segment(
            [c + Vec2::new(-6.5, -6.5), c + Vec2::new(6.5, 6.5)],
            Stroke::new(1.5, color),
        );
    }
    ui.painter().galley(
        Pos2::new(rect.left() + 30.0, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response
}

/// Two or more exclusive choices in one control. Returns the one just clicked.
fn segments<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    p: &Palette,
    current: T,
    choices: &[(T, &str, &str)],
) -> Option<T> {
    const PAD: f32 = 3.0;
    let galleys: Vec<_> = choices
        .iter()
        .map(|(_, label, _)| {
            ui.painter().layout_no_wrap(
                (*label).to_owned(),
                FontId::proportional(12.5),
                Color32::PLACEHOLDER,
            )
        })
        .collect();
    let width = |galley: &Arc<egui::Galley>| galley.size().x + 18.0;
    let total: f32 = galleys.iter().map(width).sum();
    // A fixed size leaves the rest of the row to the text field.
    let size = Vec2::new(total + 2.0 * PAD, ICON_BUTTON + PAD);
    let (outer, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .rect_filled(outer, CornerRadius::same(10), p.surface);
    let mut row = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(outer.shrink(PAD))
            .layout(Layout::left_to_right(Align::Center)),
    );
    row.spacing_mut().item_spacing.x = 0.0;
    let mut clicked = None;
    for ((value, label, hint), galley) in choices.iter().zip(galleys) {
        let selected = *value == current;
        let size = Vec2::new(width(&galley), outer.height() - 2.0 * PAD);
        let response = clickable(&mut row, size, true, label);
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, *label)
        });
        let hover = hover_amount(&row, &response, true);
        let (fill, color) = if selected {
            (p.accent_bg, p.accent)
        } else {
            (mix(p.surface, p.border, hover), p.muted)
        };
        let rect = response.rect;
        row.painter().rect_filled(rect, CornerRadius::same(7), fill);
        row.painter()
            .galley(rect.center() - galley.size() / 2.0, galley, color);
        if response.on_hover_text(*hint).clicked() {
            clicked = Some(*value);
        }
    }
    clicked
}

fn text_button(ui: &mut egui::Ui, p: &Palette, label: &str, enabled: bool) -> egui::Response {
    let (fill, color) = if enabled {
        (p.primary, p.on_primary)
    } else {
        (p.border, p.muted)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(13.0), color);
    let size = Vec2::new(galley.size().x + 28.0, ICON_BUTTON);
    let response = clickable(ui, size, enabled, label);
    let hover = hover_amount(ui, &response, enabled);
    let rect = response.rect;
    ui.painter()
        .rect_filled(rect, CornerRadius::same(9), mix(fill, color, hover * 0.14));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    response
}

fn session_button(
    ui: &mut egui::Ui,
    p: &Palette,
    state: ConnectionState,
    has_draft: bool,
) -> egui::Response {
    let (label, fill, color, hint) = match state {
        ConnectionState::Disconnected => (
            if has_draft { "Ask" } else { "Start" },
            p.primary,
            p.on_primary,
            "Share your screen and start a session",
        ),
        ConnectionState::Connecting => ("Cancel", p.surface, p.text, "Cancel the connection"),
        ConnectionState::Connected => (
            "Stop",
            p.error_bg,
            p.red_text,
            "Stop, release the keyboard and mouse, and clear drawings (Esc twice)",
        ),
        ConnectionState::Demo => ("Stop", p.error_bg, p.red_text, "Stop the preview"),
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(14.0), color);
    let response = clickable(ui, Vec2::new(82.0, CONTROL), true, label);
    let hover = hover_amount(ui, &response, true);
    let rect = response.rect;
    ui.painter()
        .rect_filled(rect, CornerRadius::same(12), mix(fill, color, hover * 0.14));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    response.on_hover_text(hint)
}

fn configure_style(ctx: &egui::Context, p: &Palette) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "adwaita-sans".to_owned(),
        Arc::new(egui::FontData::from_static(brand::UI_FONT)),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "adwaita-sans".to_owned());
    ctx.set_fonts(fonts);

    let mut visuals = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.disabled_alpha = 1.0;
    visuals.window_fill = p.surface;
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.panel_fill = p.panel;
    visuals.extreme_bg_color = p.panel;
    visuals.faint_bg_color = p.surface;
    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.bg_fill = p.border;
        widget.weak_bg_fill = p.surface;
        widget.fg_stroke = Stroke::new(1.0, p.text);
        widget.corner_radius = CornerRadius::same(8);
    }
    visuals.selection.bg_fill = mix(p.panel, p.primary, 0.45);
    visuals.selection.stroke = Stroke::new(1.5, p.accent);
    visuals.text_cursor.stroke = Stroke::new(2.0, p.accent);
    ctx.set_visuals(visuals);
}

impl eframe::App for BarApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        {
            let mut slot = self.repaint.lock().unwrap();
            if slot.is_none() {
                *slot = Some(ctx.clone());
            }
        }
        self.drain_events();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = self.palette;
        self.drain_events();

        let now = Instant::now();
        if ctx.input(|i| i.key_pressed(Key::Escape))
            && let Some(action) = self.state.handle_escape(now)
        {
            self.dispatch(action);
        }
        let armed = self.state.double_escape.armed_at(now);
        if armed {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        let panel_frame = Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(20))
            .inner_margin(Margin {
                left: 18,
                right: 14,
                top: 14,
                bottom: 10,
            });
        let chrome_height = panel_frame.total_margin().sum().y;

        let content_height = egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
                if window_drag(ui).drag_started() {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }
                // The panel itself always fills the window, so measure only what is in it.
                let content = ui.vertical(|ui| {
                    self.prompt_row(ui);
                    self.message(ui, armed);
                    if self.instructions.open {
                        self.instructions(ui);
                    }
                    if self.discord_setup.open {
                        self.discord_form(ui);
                    }
                    if self.state.log_open {
                        self.activity(ui);
                    }
                    self.controls_row(ui);
                });
                content.response.rect.height()
            })
            .inner;

        self.fit_height(&ctx, content_height + chrome_height);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.dispatch(BarAction::Shutdown);
    }
}

fn load_mark() -> Result<egui::ColorImage> {
    let image = image::load_from_memory(brand::ICON)?.into_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        &image,
    ))
}

pub fn run(mut opts: Options, runtime: Handle) -> Result<()> {
    if opts.engine.is_none() && opts.mode != Mode::Android {
        opts.engine = Some(opencode::saved_engine());
    }
    let icon = eframe::icon_data::from_png_bytes(brand::ICON)?;
    let mark = load_mark()?;
    let trace = Trace::open(opts.trace.as_deref())?;
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let repaint: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

    let driver = spawn_driver(
        &runtime,
        opts.clone(),
        trace,
        action_rx,
        event_tx,
        repaint.clone(),
    );

    let initial_size = [BAR_WIDTH, BAR_HEIGHT_INITIAL];
    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("freefall")
            .with_app_id("freefall-bar")
            .with_icon(icon)
            .with_inner_size(initial_size)
            .with_min_inner_size(initial_size)
            .with_max_inner_size(initial_size)
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(true)
            .with_always_on_top(),
        ..Default::default()
    };

    let palette = Palette::for_theme(opts.bar_theme);
    let shutdown_tx = action_tx.clone();
    let ui_result = eframe::run_native(
        "freefall",
        native_options,
        Box::new(move |cc| {
            configure_style(&cc.egui_ctx, &palette);
            let mark = cc.egui_ctx.load_texture(
                "freefall-mark",
                mark,
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            );
            Ok(Box::new(BarApp::new(
                opts, mark, action_tx, event_rx, repaint,
            )))
        }),
    );

    let _ = shutdown_tx.send(BarAction::Shutdown);
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(5), driver).await;
    });

    ui_result.map_err(|e| anyhow::anyhow!("Native control bar failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn headline_hides_routine_states_and_surfaces_problems() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        assert!(state.headline().is_none());
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert!(state.headline().is_none());
        state.apply_event(SessionEvent::Log("Backend error: no input".into()));
        assert!(matches!(
            state.headline(),
            Some(("Backend error: no input", Tone::Error))
        ));
    }

    #[test]
    fn double_escape_triggers_within_window_and_resets() {
        let mut detector = DoubleEscape::with_window(Duration::from_millis(800));
        let t0 = Instant::now();

        assert!(!detector.record(t0));
        assert!(detector.armed_at(t0 + Duration::from_millis(200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(900)));

        // Press after window expires re-arms instead of firing.
        assert!(!detector.record(t0 + Duration::from_millis(850)));
        // Second press within window fires and resets.
        assert!(detector.record(t0 + Duration::from_millis(1200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(1201)));
        // Immediate third press does not re-trigger without another pair.
        assert!(!detector.record(t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn bar_state_defaults_and_session_options_respect_toggles() {
        let opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        let mut state = BarState::new(opts);

        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(!state.mic);
        assert!(state.overlay);
        assert!(state.hyprland_bindings);

        state.mic = true;
        state.overlay = false;
        state.hyprland_bindings = false;
        let session_opts = state.session_options(Some("Open calculator".into()));
        assert!(session_opts.mic);
        assert!(session_opts.no_overlay);
        assert!(!session_opts.share_hyprland_bindings());
        assert_eq!(session_opts.prompt(), "Open calculator");
    }

    #[test]
    fn submit_prompt_connects_when_disconnected_and_sends_when_connected() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);

        // Blank prompt does nothing.
        state.prompt_draft = "   ".into();
        assert_eq!(state.submit_prompt(), None);

        // Submitting while disconnected initiates a new session with that prompt.
        state.prompt_draft = "Point at the green button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::Connect {
                engine: Engine::Codex,
                prompt: Some("Point at the green button".into()),
                mic: false,
                overlay: true,
                hyprland_bindings: true,
            })
        );
        assert!(state.prompt_draft.is_empty());
        assert_eq!(state.connection, ConnectionState::Connecting);

        // Submitting once connected sends mid-session text.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.prompt_draft = "Now circle the blue button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::SendText("Now circle the blue button".into()))
        );
        assert!(state.prompt_draft.is_empty());
    }

    #[test]
    fn session_button_cancels_startup_stops_and_reconnects() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect { prompt: None, .. })
        ));
        assert_eq!(state.connection, ConnectionState::Connecting);
        state.prompt_draft = "Show me the menu".into();
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect { prompt: Some(text), .. }) if text == "Show me the menu"
        ));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Status);
    }

    #[test]
    fn opencode_takes_no_voice_and_is_fixed_during_a_session() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--mic"]));
        state.discord = Some(discord::Status::Unmuted);
        assert!(state.mic_paused().is_some());
        assert_eq!(state.set_engine(Engine::Codex), None);
        assert_eq!(
            state.set_engine(Engine::Opencode),
            Some(BarAction::SetEngine(Engine::Opencode))
        );
        assert!(state.mic_paused().is_none());
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect {
                engine: Engine::Opencode,
                mic: false,
                ..
            })
        ));
        assert!(state.headline().is_none());
        assert_eq!(state.set_engine(Engine::Codex), None);
        // The microphone choice comes back with Codex.
        state.session_action();
        state.set_engine(Engine::Codex);
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect { mic: true, .. })
        ));
    }

    #[test]
    fn preview_can_be_stopped_or_replaced_by_a_prompt() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);

        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        state.prompt_draft = "Circle the button".into();
        assert!(matches!(
            state.submit_prompt(),
            Some(BarAction::Connect { prompt: Some(text), .. }) if text == "Circle the button"
        ));
    }

    #[test]
    fn double_escape_triggers_emergency_stop_action() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);
        state.apply_event(SessionEvent::State(ConnectionState::Connected));

        let t0 = Instant::now();
        assert_eq!(state.handle_escape(t0), None);
        assert_eq!(state.connection, ConnectionState::Connected);

        let action = state.handle_escape(t0 + Duration::from_millis(300));
        assert_eq!(action, Some(BarAction::EmergencyStop));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(state.status_line.contains("Emergency stop"));
    }

    #[test]
    fn bar_state_applies_session_events_and_keeps_full_log() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);

        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.connection, ConnectionState::Connected);

        state.apply_event(SessionEvent::Reply("Click the settings gear.".into()));
        assert_eq!(state.status_line, "Click the settings gear.");
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Reply);

        state.apply_event(SessionEvent::Status {
            text: "Safety check…".into(),
            tone: Tone::Warning,
        });
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Warning);
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.status_line, "Disconnected");

        state.apply_event(SessionEvent::Cleared);
        assert_eq!(state.status_line, "Overlay cleared");

        for i in 0..120 {
            state.push_log(LogKind::Status, format!("entry-{i}"));
        }
        state.push_log(LogKind::Status, "entry-119");

        assert_eq!(state.logs.len(), 124);
        assert_eq!(state.logs.front().unwrap().text, "Click the settings gear.");
        assert_eq!(state.logs[122].text, "entry-119");
        assert_eq!(state.logs[123].text, "entry-119");
    }

    #[test]
    fn bar_wake_word_toggle_updates_state_and_recovers_on_error() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        assert!(!state.wake_word);
        assert!(!state.wake_ready);

        assert_eq!(state.toggle_wake_word(true), BarAction::SetWakeWord(true));
        assert!(state.wake_word);
        assert!(!state.wake_ready);
        assert!(state.status_line.contains("Starting wake-word"));

        state.apply_bar_event(BarEvent::WakeStatus {
            listening: true,
            text: "Listening locally for “hey freefall”".into(),
        });
        assert!(state.wake_ready);
        assert_eq!(state.status_line, "Listening locally for “hey freefall”");

        // Connecting and disconnecting restores standby status while wake_word stays enabled.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.status_line, "Connected to Skydive");
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.status_line, "Listening locally for “hey freefall”");

        // Listener failure resets the toggle off cleanly and surfaces the error.
        state.apply_bar_event(BarEvent::WakeError("missing pacat".into()));
        assert!(!state.wake_word);
        assert!(!state.wake_ready);
        assert!(matches!(state.status_tone, Tone::Error));
        assert!(state.status_line.contains("missing pacat"));

        assert_eq!(state.toggle_wake_word(false), BarAction::SetWakeWord(false));
        assert!(!state.wake_word);
    }

    #[test]
    fn bar_initializes_wake_word_from_cli_or_session_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        std::fs::write(&path, r#"{"wake_word": true}"#)?;
        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        opts.load_session_config()?;
        let state = BarState::new(opts);
        assert!(state.wake_word);
        assert!(state.status_line.contains("Starting wake-word"));
        Ok(())
    }

    #[test]
    fn discord_mute_decides_whether_the_bar_says_it_listens() {
        use discord::Status;
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--mic"]));
        state.apply_bar_event(BarEvent::Discord(Status::Unmuted));
        assert_eq!((state.mic_paused(), &state.discord), (None, &None));
        assert_eq!(state.set_discord(true), BarAction::SetDiscord(true));
        assert!(state.mic_paused().is_some(), "unknown is not muted");
        state.apply_bar_event(BarEvent::Discord(Status::Muted));
        assert_eq!(state.mic_paused(), None);
        state.apply_bar_event(BarEvent::Discord(Status::Unmuted));
        assert!(state.mic_paused().is_some());
        state.set_discord(false);
        assert_eq!(state.mic_paused(), None);
    }

    #[test]
    fn pressing_a_button_does_not_move_the_window() {
        let ctx = egui::Context::default();
        let at = egui::pos2(30.0, 20.0);
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (mut moved, mut clicked) = (false, false);
        for events in [
            vec![],
            vec![egui::Event::PointerMoved(at)],
            vec![button(true)],
            vec![],
            vec![button(false)],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(400.0, 200.0),
                )),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                moved |= window_drag(ui).drag_started();
                clicked |= clickable(ui, Vec2::new(100.0, 60.0), true, "Test").clicked();
            });
        }
        assert!(!moved, "the press started a window move");
        assert!(clicked);
    }
}
