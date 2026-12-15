//! Capture runs independently of the serial input queue, including during long drags.
mod android;
pub(crate) mod bindings;
pub(crate) mod capture;
mod keys;
mod linux;
#[cfg(target_os = "linux")]
pub(crate) mod portal;
mod windows;

use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    actions::Actions,
    ink::{Tone, is_drawing},
    memory,
    options::{Mode, Options},
    overlay::OutputTarget,
    protocol::Screen,
    renderer::Renderer,
    sandbox,
};
use android::Android;
pub use capture::Capture;
use capture::{Compositor, Monitor, current_compositor};
use linux::Linux;
use windows::Windows;

enum Input {
    Sandbox,
    Linux(Box<Linux>),
    Windows(Box<Windows>),
    Android(Android),
}

pub struct Backend {
    pub screen: Screen,
    pub capture: Capture,
    pub renderer: Option<Renderer>,
    input: Input,
    actions: Actions,
    /// Saved instructions Skydive may change, if enabled.
    instructions: Option<PathBuf>,
    pub step: u8,
}

pub(crate) async fn open_linux_overlay(monitor: &Monitor) -> Option<Renderer> {
    if !monitor.compositor.is_wayland() {
        return None;
    }
    if monitor.compositor == Compositor::GnomeWayland {
        return match Renderer::gnome_dbus(monitor.screen, monitor.logical_rect).await {
            Ok(renderer) => {
                println!("[OVERLAY] GNOME Shell extension overlay ready");
                Some(renderer)
            }
            Err(e) => {
                eprintln!("[OVERLAY] Unavailable: {e:#}");
                None
            }
        };
    }
    let target = if let Some(name) = &monitor.output {
        Some(OutputTarget::Name(name.clone()))
    } else {
        monitor
            .logical_rect
            .map(|(x, y, width, height)| OutputTarget::Rect {
                x,
                y,
                width,
                height,
            })
    };
    match Renderer::wayland(monitor.screen, target).await {
        Ok(renderer) => {
            println!("[OVERLAY] Wayland layer ready");
            Some(renderer)
        }
        Err(layer_err) => {
            if let Ok(renderer) = Renderer::gnome_dbus(monitor.screen, monitor.logical_rect).await {
                println!("[OVERLAY] GNOME Shell extension overlay ready");
                return Some(renderer);
            }
            eprintln!("[OVERLAY] Unavailable: {layer_err:#}");
            None
        }
    }
}

impl Backend {
    pub async fn open(opts: &Options) -> Result<Self> {
        let (mut screen, capture, renderer, input) = match opts.mode {
            Mode::Sandbox => {
                let renderer = Renderer::sandbox(opts.demo() || !opts.steer_on_step2.is_empty())?;
                (
                    sandbox::SCREEN,
                    Capture::Sandbox(renderer.clone()),
                    Some(renderer),
                    Input::Sandbox,
                )
            }
            Mode::Linux => {
                let compositor = current_compositor();
                #[cfg(target_os = "linux")]
                let (monitor, portal_input) =
                    if compositor.uses_portal() && !opts.print_context && !opts.demo {
                        let opened = portal::open().await?;
                        let monitor = Monitor::from_portal(compositor, &opened);
                        (monitor, opened.input)
                    } else {
                        (Monitor::detect().await?, None)
                    };
                #[cfg(not(target_os = "linux"))]
                let monitor = {
                    let _ = compositor;
                    Monitor::detect().await?
                };
                let renderer = if !opts.no_overlay {
                    open_linux_overlay(&monitor).await
                } else {
                    None
                };
                let capture = Capture::Linux(monitor.clone());
                let screen = monitor.screen;
                #[cfg(target_os = "linux")]
                let linux = Linux::with_portal(monitor, portal_input);
                #[cfg(not(target_os = "linux"))]
                let linux = Linux::new(monitor);
                let input = Input::Linux(Box::new(linux));
                (screen, capture, renderer, input)
            }
            Mode::Windows => {
                let monitor = Monitor::detect_windows().await?;
                let renderer = if !opts.no_overlay {
                    let dims = *monitor.dimensions.read().unwrap();
                    match Renderer::windows(monitor.screen, monitor.offset, dims).await {
                        Ok(renderer) => {
                            println!("[OVERLAY] Windows layered overlay ready");
                            Some(renderer)
                        }
                        Err(e) => {
                            eprintln!("[OVERLAY] Unavailable: {e:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let capture = Capture::Windows(monitor.clone());
                let screen = monitor.screen;
                let input = Input::Windows(Box::new(Windows::new(monitor)));
                (screen, capture, renderer, input)
            }
            Mode::Android => {
                let dimensions = Arc::new(RwLock::new((0, 0)));
                let screen = android::SCREEN;
                let capture = Capture::Android(screen, dimensions.clone());
                let input = Input::Android(Android::new(dimensions));
                (screen, capture, None, input)
            }
        };
        screen.ink = renderer.is_some();
        Ok(Self {
            screen,
            capture,
            renderer,
            input,
            actions: opts.actions.clone(),
            instructions: opts.instructions_path(),
            step: 1,
        })
    }

    pub fn modifiers(&self) -> &[String] {
        match &self.input {
            Input::Linux(linux) => &linux.modifiers,
            Input::Windows(windows) => &windows.modifiers,
            _ => &[],
        }
    }

    pub async fn status(&self, text: &str, tone: Tone) {
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.status(text, tone).await
        {
            eprintln!("[OVERLAY] Status failed: {e:#}");
        }
    }

    pub async fn execute(&mut self, cmd: &Value) -> Result<()> {
        let kind = cmd["type"].as_str().context("Missing command type")?;
        if is_drawing(kind) {
            self.renderer
                .as_ref()
                .context("Overlay unavailable")?
                .apply(cmd)
                .await?;
            return Ok(());
        }
        match kind {
            "computer.stop" | "computer.hangup" => return Ok(()),
            "computer.wait" | "computer.sleep" => {
                let seconds = cmd["duration"]
                    .as_f64()
                    .or_else(|| cmd["seconds"].as_f64())
                    .unwrap_or_else(|| {
                        cmd["ms"].as_f64().unwrap_or(if kind == "computer.sleep" {
                            100.0
                        } else {
                            250.0
                        }) / 1000.0
                    });
                sleep(Duration::from_secs_f64(seconds.clamp(0.0, 2.0))).await;
                return Ok(());
            }
            "computer.confirm" => {
                let title = cmd["title"]
                    .as_str()
                    .or_else(|| cmd["text"].as_str())
                    .unwrap_or("Action confirmation requested");
                self.status(&format!("Confirm: {title}"), Tone::Warning)
                    .await;
                bail!("Human confirmation required");
            }
            "computer.confirm.cancel" => {
                self.status("", Tone::Info).await;
                return Ok(());
            }
            "computer.text" => {
                if let Some(path) = &self.instructions
                    && let Some(request) = cmd["text"].as_str().and_then(memory::request)
                {
                    let result = memory::apply(path, request);
                    let (text, color) = match &result {
                        Ok(text) => (text.clone(), "cyan"),
                        Err(e) => (format!("{e:#}"), "orange"),
                    };
                    if let Some(renderer) = &self.renderer {
                        renderer
                            .apply(&json!({
                                "type":"annotations.label", "drawing_id":"freefall-action",
                                "x":36, "y":94, "size":28, "color":color, "text":text
                            }))
                            .await?;
                    }
                    return result.map(|_| ());
                }
            }
            _ => {}
        }
        match &mut self.input {
            Input::Sandbox => {
                self.step = self
                    .renderer
                    .as_ref()
                    .context("Sandbox missing")?
                    .apply(cmd)
                    .await?
            }
            Input::Linux(linux) => {
                if kind == "computer.text"
                    && let Some(text) = cmd["text"].as_str()
                    && let Some(name) = self.actions.request(text)
                {
                    let renderer = self
                        .renderer
                        .as_ref()
                        .context("Local actions require an overlay")?;
                    self.actions.run(name, renderer).await?;
                } else {
                    linux.execute(kind, cmd).await?;
                }
            }
            Input::Windows(windows) => {
                if kind == "computer.text"
                    && let Some(text) = cmd["text"].as_str()
                    && let Some(name) = self.actions.request(text)
                {
                    let renderer = self
                        .renderer
                        .as_ref()
                        .context("Local actions require an overlay")?;
                    self.actions.run(name, renderer).await?;
                } else {
                    windows.execute(kind, cmd).await?;
                }
            }
            Input::Android(android) => android.execute(kind, cmd).await?,
        }
        Ok(())
    }

    pub(crate) fn discard_pending_gesture(&mut self) {
        if let Input::Android(device) = &mut self.input {
            device.cancel_drag();
        }
    }

    pub async fn reset(&mut self) {
        self.discard_pending_gesture();
        match &mut self.input {
            Input::Linux(linux) => linux.reset().await,
            Input::Windows(windows) => windows.reset().await,
            _ => {}
        }
        self.step = 1;
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.reset().await
        {
            eprintln!("[OVERLAY] Reset failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[tokio::test]
    async fn manual_sandbox_starts_neutral_and_discards_previous_session_content() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--ui"]);
        let mut desktop = Backend::open(&opts).await?;
        let initial = desktop.capture.jpeg().await?;
        desktop
            .execute(&json!({"type":"computer.click","x":310,"y":360}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.text","text":"first connection"}))
            .await?;
        desktop.status("Old reply", Tone::Info).await;
        assert!(desktop.capture.jpeg().await? != initial);
        desktop.reset().await;
        assert_eq!(desktop.step, 1);
        assert!(desktop.capture.jpeg().await? == initial);
        Ok(())
    }

    #[tokio::test]
    async fn confirm_command_fails_and_ink_draws_on_sandbox() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(
                &json!({"type":"computer.ink","tool":"text1","text":"Here","points":["100,100"]}),
            )
            .await?;
        let frame = image::load_from_memory(&desktop.capture.jpeg().await?)?.to_rgb8();
        assert!(frame.get_pixel(310, 330)[1] > 145);
        assert!(frame.get_pixel(310, 330)[0] < 100);
        assert!(
            desktop
                .execute(&json!({"type":"computer.confirm","title":"Continue?"}))
                .await
                .is_err()
        );
        desktop.reset().await;
        Ok(())
    }

    #[tokio::test]
    async fn adb_enables_android_input_with_no_drawing() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let mut device = Backend::open(&opts).await?;
        assert!(matches!(device.input, Input::Android(_)));
        assert!(!device.screen.ink);
        assert!(
            device
                .execute(&json!({"type":"computer.ink"}))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn linux_backends_construct_lazily_without_touching_host() -> Result<()> {
        for compositor in [
            capture::Compositor::X11,
            capture::Compositor::GnomeWayland,
            capture::Compositor::KdeWayland,
            capture::Compositor::GenericWayland,
        ] {
            let monitor = Monitor::default_for(compositor);
            let backend = Backend {
                screen: monitor.screen,
                capture: Capture::Linux(monitor.clone()),
                renderer: None,
                input: Input::Linux(Box::new(Linux::new(monitor))),
                actions: Actions::default(),
                instructions: None,
                step: 1,
            };
            assert!(backend.modifiers().is_empty());
        }
        Ok(())
    }
}
