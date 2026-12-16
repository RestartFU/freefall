use std::env;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::actions::Actions;

pub const DEFAULT_WAKE_PHRASE: &str = "hey freefall";
pub const DEFAULT_STOP_PHRASE: &str = "stop freefall";
pub const DEFAULT_WAKE_THRESHOLD: f32 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    pub enabled: bool,
    pub start_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
    pub threshold: f32,
    pub chimes: bool,
    pub model_dir: Option<PathBuf>,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_phrases: vec![DEFAULT_WAKE_PHRASE.to_owned()],
            stop_phrases: vec![DEFAULT_STOP_PHRASE.to_owned()],
            threshold: DEFAULT_WAKE_THRESHOLD,
            chimes: true,
            model_dir: None,
        }
    }
}

impl WakeConfig {
    pub fn primary_start_phrase(&self) -> &str {
        self.start_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_WAKE_PHRASE)
    }

    pub fn primary_stop_phrase(&self) -> &str {
        self.stop_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_STOP_PHRASE)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.threshold.is_finite() && (0.05..=0.95).contains(&self.threshold),
            "Use a wake-word threshold between 0.05 and 0.95"
        );
        ensure!(
            !self.start_phrases.is_empty() && self.start_phrases.len() <= 16,
            "Configure between 1 and 16 wake start phrases"
        );
        ensure!(
            self.stop_phrases.len() <= 16,
            "Configure at most 16 wake stop phrases"
        );
        for phrase in self.start_phrases.iter().chain(&self.stop_phrases) {
            let trimmed = phrase.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 120
                    && !trimmed.chars().any(char::is_control),
                "Wake phrases must be non-empty single-line text up to 120 characters"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WakeWordTable {
    enabled: Option<bool>,
    start_phrases: Option<Vec<String>>,
    stop_phrases: Option<Vec<String>>,
    threshold: Option<f32>,
    chimes: Option<bool>,
    model_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum WakeWordSetting {
    Flag(bool),
    Table(WakeWordTable),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionConfig {
    context: Option<String>,
    hyprland_bindings: Option<bool>,
    wake_word: Option<WakeWordSetting>,
    actions: Actions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Sandbox,
    Linux,
    Windows,
    Android,
}

impl Mode {
    pub fn is_desktop(self) -> bool {
        matches!(self, Self::Linux | Self::Windows)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Rust,
    Chrome,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum BarTheme {
    Light,
    #[default]
    Dark,
}

/// What understands the user's requests and decides what to do on the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Skydive, with a Codex sign-in. Takes voice and text.
    #[default]
    Codex,
    /// DeepSeek through the `opencode` CLI. Takes text.
    Opencode,
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "freefall",
    version,
    about = "A Linux, Windows, and Android WebRTC client for Skydive"
)]
pub struct Options {
    /// Check local tools, display session, and account access without starting a session.
    #[arg(long, visible_alias = "doctor")]
    pub probe: bool,
    /// Sign in with Codex and verify credentials without starting a session.
    #[arg(long, conflicts_with_all = ["probe", "demo", "bar", "install_gnome_extension"])]
    pub login: bool,
    /// Install the optional GNOME Shell click-through overlay extension.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context"])]
    pub install_gnome_extension: bool,
    /// Run an offline click-through ink overlay demo without an account.
    #[arg(long)]
    pub demo: bool,
    /// Launch the native floating desktop control bar (Rust).
    #[arg(long)]
    pub bar: bool,
    /// Color scheme for --bar.
    #[arg(long, value_enum, default_value = "dark", requires = "bar")]
    pub bar_theme: BarTheme,
    /// Who runs requests. Defaults to the last choice in the bar, and to Codex elsewhere.
    #[arg(long, value_enum)]
    pub engine: Option<Engine>,
    /// OpenCode model as provider/model. Defaults to DeepSeek, on OpenCode Go if signed in.
    #[arg(long, value_name = "MODEL")]
    pub opencode_model: Option<String>,
    /// WebRTC peer. Defaults to Rust or Chrome with --ui.
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    /// Send instructions on stdin. /clear erases ink. /quit or EOF disconnects.
    #[arg(long)]
    pub interactive: bool,
    /// Send the default system microphone (Rust: PulseAudio/PipeWire on Linux, WASAPI on Windows).
    #[arg(long, conflicts_with = "audio_input")]
    pub mic: bool,
    /// Send a 48 kHz mono PCM16 WAV once (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_input: Option<PathBuf>,
    /// Record incoming WebRTC audio to a new WAV (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_output: Option<PathBuf>,
    /// Play incoming WebRTC audio through the default speaker (Rust).
    #[arg(long)]
    pub play_audio: bool,
    /// Read ink labels locally (eSpeak NG on Linux, Windows Speech API on Windows).
    #[arg(long)]
    pub speak_labels: bool,
    /// Listen locally on the microphone for a wake word (default: "hey freefall") to start
    /// sessions and a stop phrase (default: "stop freefall") to end them hands-free.
    #[arg(long, conflicts_with_all = ["no_wake_word", "audio_input"])]
    pub wake_word: bool,
    /// Disable always-listening wake-word mode (overrides session.json).
    #[arg(long, conflicts_with = "wake_word")]
    pub no_wake_word: bool,
    /// Spoken phrase(s) that start a session when wake-word mode is active (repeatable).
    #[arg(long, value_name = "PHRASE")]
    pub wake_phrase: Vec<String>,
    /// Spoken phrase(s) that immediately stop an active session locally (repeatable).
    #[arg(long, value_name = "PHRASE")]
    pub stop_phrase: Vec<String>,
    /// Detection threshold (0.05..=0.95) for local wake/stop-word spotting (default: 0.25).
    #[arg(long, value_name = "SCORE")]
    pub wake_threshold: Option<f32>,
    /// Directory containing the offline Zipformer KWS ONNX model files.
    #[arg(long, value_name = "DIR")]
    pub wake_model_dir: Option<PathBuf>,
    /// Disable the local sounds for the wake word and for the start and end of speech.
    #[arg(long)]
    pub no_wake_chimes: bool,
    #[arg(skip)]
    config_wake_word: WakeConfig,
    /// Capture target.
    #[arg(long, value_enum, default_value = "sandbox")]
    pub mode: Mode,
    /// Initial instruction. Without options freefall runs a two-click sandbox task.
    #[arg(long)]
    prompt: Option<String>,
    /// Extra session instructions, separate from the initial user message.
    #[arg(long, value_name = "TEXT")]
    pub context: Option<String>,
    /// Ignore saved instructions for this run, and do not let Skydive change them.
    #[arg(long)]
    pub no_instructions: bool,
    /// Show the session instructions locally without signaling or sending input.
    #[arg(long, conflicts_with_all = ["login", "probe", "demo"])]
    pub print_context: bool,
    /// Share described Hyprland Super shortcuts in session context (default on Hyprland).
    #[arg(long, conflicts_with = "no_hyprland_bindings")]
    pub hyprland_bindings: bool,
    /// Disable sharing described Hyprland Super shortcuts in session context.
    #[arg(long, conflicts_with = "hyprland_bindings")]
    pub no_hyprland_bindings: bool,
    #[arg(skip)]
    config_hyprland_bindings: Option<bool>,
    /// Read session settings from JSON instead of $XDG_CONFIG_HOME/freefall/session.json.
    #[arg(long, value_name = "FILE")]
    pub session_config: Option<PathBuf>,
    #[arg(skip)]
    pub(crate) actions: Actions,
    /// Closed while the user must not be heard by Skydive.
    #[arg(skip)]
    pub(crate) mic_gate: crate::discord::Gate,
    /// Send an additional instruction on reaching the second sandbox button.
    #[arg(long, default_value = "")]
    pub steer_on_step2: String,
    #[arg(long, default_value = "low", value_parser = ["none", "xlow", "low", "medium", "high"])]
    pub reasoning_effort: String,
    /// Screen captures per second, up to 30.
    #[arg(long, default_value_t = 10.0)]
    pub fps: f64,
    /// Session limit in seconds. Defaults to 35, unlimited with --ui.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// Loopback port for the browser peer. Zero selects an available port.
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// Keep the local control page available between sessions.
    #[arg(long)]
    pub ui: bool,
    /// Connect immediately when the control page loads.
    #[arg(long)]
    pub auto_connect: bool,
    /// Disable the transparent click-through annotation layer.
    #[arg(long)]
    pub no_overlay: bool,
    /// Append private session events to a JSONL file.
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
}

impl Options {
    /// Location of the user's saved instructions, when they apply to this run.
    pub(crate) fn instructions_path(&self) -> Option<PathBuf> {
        (self.mode.is_desktop() && !self.no_instructions)
            .then(crate::memory::path)
            .flatten()
    }

    pub(crate) fn has_local_actions(&self) -> bool {
        self.mode.is_desktop() && !self.actions.is_empty()
    }

    pub fn share_hyprland_bindings(&self) -> bool {
        if self.no_hyprland_bindings {
            false
        } else if self.hyprland_bindings {
            true
        } else {
            self.config_hyprland_bindings.unwrap_or(true)
        }
    }

    pub fn set_share_hyprland_bindings(&mut self, enabled: bool) {
        self.hyprland_bindings = enabled;
        self.no_hyprland_bindings = !enabled;
    }

    pub fn wake_word_enabled(&self) -> bool {
        if self.no_wake_word {
            false
        } else if self.wake_word {
            true
        } else if self.ui
            || self.interactive
            || self.audio_input.is_some()
            || self.transport() == Transport::Chrome
            || self.demo
            || self.probe
            || self.login
            || self.install_gnome_extension
        {
            false
        } else {
            self.config_wake_word.enabled
        }
    }

    pub fn wake_config(&self) -> WakeConfig {
        let mut cfg = self.config_wake_word.clone();
        cfg.enabled = self.wake_word_enabled();
        if !self.wake_phrase.is_empty() {
            cfg.start_phrases = self
                .wake_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if !self.stop_phrase.is_empty() {
            cfg.stop_phrases = self
                .stop_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if let Some(threshold) = self.wake_threshold {
            cfg.threshold = threshold;
        }
        if let Some(dir) = &self.wake_model_dir {
            cfg.model_dir = Some(dir.clone());
        }
        if self.no_wake_chimes {
            cfg.chimes = false;
        }
        cfg
    }

    pub fn load_session_config(&mut self) -> Result<()> {
        if self.login || self.probe || self.demo || self.install_gnome_extension {
            return Ok(());
        }
        let default = default_config_dir().map(|dir| dir.join("freefall").join("session.json"));
        let Some(path) = self.session_config.as_ref().or(default.as_ref()) else {
            return Ok(());
        };
        let data = match std::fs::read(path) {
            Err(e) if self.session_config.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            result => result.with_context(|| format!("Reading {}", path.display()))?,
        };
        let config: SessionConfig =
            serde_json::from_slice(&data).with_context(|| format!("Parsing {}", path.display()))?;
        config.actions.validate()?;
        self.actions = config.actions;
        self.context = self.context.take().or(config.context);
        self.config_hyprland_bindings = config.hyprland_bindings;
        if let Some(setting) = config.wake_word {
            let mut wake = WakeConfig::default();
            match setting {
                WakeWordSetting::Flag(enabled) => wake.enabled = enabled,
                WakeWordSetting::Table(table) => {
                    if let Some(enabled) = table.enabled {
                        wake.enabled = enabled;
                    }
                    if let Some(phrases) = table.start_phrases {
                        wake.start_phrases =
                            phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                    }
                    if let Some(phrases) = table.stop_phrases {
                        wake.stop_phrases =
                            phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                    }
                    if let Some(threshold) = table.threshold {
                        wake.threshold = threshold;
                    }
                    if let Some(chimes) = table.chimes {
                        wake.chimes = chimes;
                    }
                    if let Some(model_dir) = table.model_dir {
                        wake.model_dir = Some(model_dir);
                    }
                }
            }
            wake.validate()?;
            self.config_wake_word = wake;
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.fps > 0.0
                && self.fps <= 30.0
                && Duration::try_from_secs_f64(1.0 / self.fps).is_ok(),
            "Use a positive frame rate up to 30"
        );
        if let Some(seconds) = self.timeout {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        ensure!(!(self.demo && self.bar), "Choose either --demo or --bar");
        ensure!(
            !self.demo || (!self.probe && !self.ui && !self.interactive),
            "--demo cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.bar || (!self.probe && !self.ui && !self.interactive),
            "--bar cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.bar || self.transport() == Transport::Rust,
            "--bar requires --transport rust"
        );
        if self.engine == Some(Engine::Opencode) {
            ensure!(
                self.mode != Mode::Android,
                "--engine opencode does not support Android"
            );
            ensure!(
                self.bar
                    || (!self.prompt().trim().is_empty()
                        && !self.ui
                        && !self.interactive
                        && !self.wake_word),
                "--engine opencode requires --bar or --prompt"
            );
        }
        self.wake_config().validate()?;
        if self.wake_word {
            ensure!(
                !self.probe && !self.login && !self.demo && !self.install_gnome_extension,
                "--wake-word cannot be combined with --probe, --login, --demo, or --install-gnome-extension"
            );
            ensure!(
                !self.ui && !self.interactive,
                "--wake-word cannot be combined with --ui or --interactive"
            );
            ensure!(
                self.transport() == Transport::Rust,
                "--wake-word requires --transport rust"
            );
        }
        if self.wake_word_enabled() && !self.bar && !self.print_context {
            ensure!(
                !self.ui && !self.interactive && self.transport() == Transport::Rust,
                "Wake-word mode requires --transport rust without --ui or --interactive"
            );
            ensure!(
                self.audio_input.is_none(),
                "Wake-word mode cannot be combined with --audio-input"
            );
        }
        ensure!(
            !self.ui || self.transport() == Transport::Chrome,
            "--ui requires --transport chrome"
        );
        if self.transport() == Transport::Chrome {
            ensure!(!self.interactive, "--interactive requires --transport rust");
            ensure!(
                !self.mic
                    && !self.wake_word
                    && self.audio_input.is_none()
                    && self.audio_output.is_none()
                    && !self.play_audio,
                "Headless audio flags require --transport rust"
            );
        }
        if let Some(path) = &self.audio_output {
            ensure!(!path.exists(), "Choose a new file for --audio-output");
        }
        if self.speak_labels {
            #[cfg(not(windows))]
            ensure!(
                executable("espeak-ng").is_some(),
                "Local readback requires espeak-ng"
            );
            #[cfg(windows)]
            ensure!(
                executable("powershell").is_some() || executable("pwsh").is_some(),
                "Local readback requires PowerShell on Windows"
            );
        }
        #[cfg(not(windows))]
        if self.mic
            || self.play_audio
            || self.speak_labels
            || (self.wake_word_enabled() && !self.bar && !self.print_context)
        {
            ensure!(
                executable("pacat").is_some(),
                "Install pacat for microphone or speaker access"
            );
        }
        Ok(())
    }

    pub fn transport(&self) -> Transport {
        self.transport.unwrap_or(if self.ui {
            Transport::Chrome
        } else {
            Transport::Rust
        })
    }

    pub fn limit(&self) -> Option<Duration> {
        self.timeout.map(Duration::from_secs_f64).or_else(|| {
            (!self.ui && !self.bar && !self.wake_word_enabled()).then_some(Duration::from_secs(35))
        })
    }

    pub(crate) fn demo(&self) -> bool {
        self.prompt.is_none()
            && self.mode == Mode::Sandbox
            && !self.demo
            && !self.bar
            && !self.ui
            && !self.interactive
            && !self.mic
            && !self.wake_word_enabled()
            && self.audio_input.is_none()
    }

    pub fn set_prompt(&mut self, prompt: Option<String>) {
        self.prompt = prompt;
    }

    pub fn sandbox_task(&self) -> bool {
        self.demo() && self.steer_on_step2.is_empty()
    }

    pub fn prompt(&self) -> &str {
        if self.demo() {
            "Complete the on-screen task steps in order. Wait after ALL STEPS COMPLETE."
        } else {
            self.prompt.as_deref().unwrap_or_default()
        }
    }
}

pub(crate) fn default_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }
}

pub(crate) fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    }
}

#[cfg(unix)]
pub fn executable(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(windows)]
pub fn executable(name: &str) -> Option<PathBuf> {
    let has_ext = Path::new(name).extension().is_some();
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    for dir in env::split_paths(&env::var_os("PATH")?) {
        if has_ext {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let plain = dir.join(name);
        if plain.is_file() {
            return Some(plain);
        }
    }
    None
}

#[cfg(not(windows))]
pub fn chrome() -> Option<PathBuf> {
    ["google-chrome", "google-chrome-stable", "chromium"]
        .into_iter()
        .find_map(executable)
}

#[cfg(windows)]
pub fn chrome() -> Option<PathBuf> {
    for name in ["chrome", "chromium", "msedge"] {
        if let Some(found) = executable(name) {
            return Some(found);
        }
    }
    for (env_var, suffix) in [
        ("PROGRAMFILES", r"Google\Chrome\Application\chrome.exe"),
        ("PROGRAMFILES(X86)", r"Google\Chrome\Application\chrome.exe"),
        ("LOCALAPPDATA", r"Google\Chrome\Application\chrome.exe"),
        ("PROGRAMFILES", r"Microsoft\Edge\Application\msedge.exe"),
        (
            "PROGRAMFILES(X86)",
            r"Microsoft\Edge\Application\msedge.exe",
        ),
    ] {
        if let Some(base) = env::var_os(env_var) {
            let path = PathBuf::from(base).join(suffix);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn ydotool_socket() -> Option<PathBuf> {
    let path = Path::new("/run/ydotoold/socket");
    env::var_os("YDOTOOL_SOCKET")
        .map(PathBuf::from)
        .or_else(|| path.exists().then(|| path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_supplies_context_and_hyprland_binding_override() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let parse =
            || Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        assert!(parse().load_session_config().is_err());

        // Hyprland bindings default to on when omitted from config and CLI.
        std::fs::write(&path, r#"{"context":"Speak briefly"}"#)?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert_eq!(opts.context.as_deref(), Some("Speak briefly"));
        assert!(opts.share_hyprland_bindings());

        // Config can disable Hyprland bindings, and CLI flags override config.
        std::fs::write(
            &path,
            r#"{"context":"Speak briefly","hyprland_bindings":false}"#,
        )?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert!(!opts.share_hyprland_bindings());

        let mut forced_on = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--hyprland-bindings",
        ]);
        forced_on.load_session_config()?;
        assert!(forced_on.share_hyprland_bindings());

        std::fs::write(&path, r#"{"hyprland_bindings":true}"#)?;
        let mut forced_off = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--no-hyprland-bindings",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.share_hyprland_bindings());

        opts.context = Some("Override".into());
        opts.load_session_config()?;
        assert_eq!(opts.context.as_deref(), Some("Override"));
        std::fs::write(&path, r#"{"unknown_field":true}"#)?;
        assert!(parse().load_session_config().is_err());
        Ok(())
    }

    #[test]
    fn defaults_do_not_prompt_on_microphone_or_manual_sessions() {
        let task = Options::parse_from(["freefall"]);
        assert_eq!(task.transport(), Transport::Rust);
        assert!(task.sandbox_task());
        assert_eq!(task.limit(), Some(Duration::from_secs(35)));
        assert!(!task.prompt().is_empty());
        for arg in ["--interactive", "--mic", "--ui"] {
            let opts = Options::parse_from(["freefall", arg]);
            assert!(!opts.sandbox_task());
            assert_eq!(opts.prompt(), "");
        }
        let ui = Options::parse_from(["freefall", "--ui"]);
        assert_eq!(ui.transport(), Transport::Chrome);
        assert_eq!(ui.limit(), None);
    }

    #[test]
    fn invalid_modes_and_clocks_are_rejected() {
        for args in [
            &["--ui", "--transport", "rust"][..],
            &["--interactive", "--transport", "chrome"],
            &["--ui", "--audio-input", "song.wav"],
            &["--timeout", "NaN"],
            &["--timeout", "0"],
            &["--fps", "0"],
            &["--fps", "31"],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err()
            );
        }
        assert!(
            Options::try_parse_from(["freefall", "--mic", "--audio-input", "mic.wav"]).is_err()
        );
    }
    #[test]
    fn probe_doctor_and_login_flags_parse_cleanly() -> Result<()> {
        let probe = Options::try_parse_from(["freefall", "--probe"])?;
        assert!(probe.probe);
        assert!(!probe.login);
        probe.validate()?;

        let doctor = Options::try_parse_from(["freefall", "--doctor"])?;
        assert!(doctor.probe);
        assert!(!doctor.login);
        doctor.validate()?;

        let login = Options::try_parse_from(["freefall", "--login"])?;
        assert!(login.login);
        assert!(!login.probe);
        login.validate()?;

        let install = Options::try_parse_from(["freefall", "--install-gnome-extension"])?;
        assert!(install.install_gnome_extension);
        install.validate()?;
        assert!(
            Options::try_parse_from(["freefall", "--install-gnome-extension", "--demo"]).is_err()
        );

        assert!(Options::try_parse_from(["freefall", "--login", "--probe"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--doctor"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--demo"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--bar"]).is_err());
        Ok(())
    }

    #[test]
    fn demo_and_bar_flags_validate_and_disable_sandbox_auto_prompt() {
        let demo = Options::parse_from(["freefall", "--demo"]);
        assert!(demo.demo);
        assert!(!demo.sandbox_task());
        assert_eq!(demo.prompt(), "");
        assert!(demo.validate().is_ok());

        let linux_demo = Options::parse_from(["freefall", "--mode", "linux", "--demo"]);
        assert!(linux_demo.validate().is_ok());

        let windows_demo = Options::parse_from(["freefall", "--mode", "windows", "--demo"]);
        assert!(windows_demo.validate().is_ok());

        let windows_bar = Options::parse_from(["freefall", "--mode", "windows", "--bar"]);
        assert!(windows_bar.validate().is_ok());

        let mut bar = Options::parse_from(["freefall", "--bar"]);
        assert!(bar.bar);
        assert_eq!(bar.transport(), Transport::Rust);
        assert_eq!(bar.limit(), None);
        assert!(!bar.sandbox_task());
        assert_eq!(bar.prompt(), "");
        assert!(bar.validate().is_ok());
        bar.set_prompt(Some("Highlight settings".into()));
        assert_eq!(bar.prompt(), "Highlight settings");

        for args in [
            &["--demo", "--bar"][..],
            &["--demo", "--ui"],
            &["--demo", "--interactive"],
            &["--demo", "--probe"],
            &["--bar", "--ui"],
            &["--bar", "--interactive"],
            &["--bar", "--probe"],
            &["--bar", "--transport", "chrome"],
            &["--wake-word", "--demo"],
            &["--wake-word", "--ui"],
            &["--wake-word", "--interactive"],
            &["--wake-word", "--probe"],
            &["--wake-word", "--transport", "chrome"],
            &["--wake-threshold", "0.01"],
            &["--wake-threshold", "1.5"],
            &["--wake-phrase", "   "],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err(),
                "expected error for {args:?}"
            );
        }
    }

    #[test]
    fn wake_word_defaults_off_and_respects_session_config_and_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");

        // Off by default when omitted from CLI and config.
        let plain = Options::parse_from(["freefall", "--bar"]);
        assert!(!plain.wake_word_enabled());
        assert_eq!(
            plain.wake_config().start_phrases,
            vec![DEFAULT_WAKE_PHRASE.to_owned()]
        );
        assert_eq!(
            plain.wake_config().stop_phrases,
            vec![DEFAULT_STOP_PHRASE.to_owned()]
        );
        assert!(plain.wake_config().chimes);

        // Boolean shorthand in session.json turns it on by default.
        std::fs::write(&path, r#"{"wake_word": true}"#)?;
        let mut from_bool = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        from_bool.load_session_config()?;
        assert!(from_bool.wake_word_enabled());

        // --no-wake-word overrides session.json.
        let mut forced_off = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--no-wake-word",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.wake_word_enabled());

        // Config-level wake_word: true does not break incompatible modes like --ui or --interactive.
        let mut ui_with_cfg = Options::parse_from([
            "freefall",
            "--ui",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        ui_with_cfg.load_session_config()?;
        assert!(!ui_with_cfg.wake_word_enabled());
        ui_with_cfg.validate()?;

        // Full object form in session.json with CLI phrase/chime overrides.
        std::fs::write(
            &path,
            r#"{
              "wake_word": {
                "enabled": true,
                "start_phrases": ["wake computer"],
                "stop_phrases": ["sleep computer"],
                "threshold": 0.35,
                "chimes": false,
                "model_dir": "/tmp/custom-kws"
              }
            }"#,
        )?;
        let mut from_table =
            Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        from_table.load_session_config()?;
        assert!(from_table.wake_word_enabled());
        assert!(!from_table.sandbox_task());
        assert_eq!(from_table.limit(), None);
        let cfg = from_table.wake_config();
        assert_eq!(cfg.start_phrases, vec!["wake computer"]);
        assert_eq!(cfg.stop_phrases, vec!["sleep computer"]);
        assert!((cfg.threshold - 0.35).abs() < 1e-6);
        assert!(!cfg.chimes);
        assert_eq!(cfg.model_dir, Some(PathBuf::from("/tmp/custom-kws")));

        let mut cli_override = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--wake-phrase",
            "hey freefall",
            "--stop-phrase",
            "stop freefall",
            "--wake-threshold",
            "0.4",
        ]);
        cli_override.load_session_config()?;
        let overridden = cli_override.wake_config();
        assert_eq!(overridden.start_phrases, vec!["hey freefall"]);
        assert_eq!(overridden.stop_phrases, vec!["stop freefall"]);
        assert!((overridden.threshold - 0.4).abs() < 1e-6);
        Ok(())
    }
}
