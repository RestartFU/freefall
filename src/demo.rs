//! Zero-account click-through Wayland ink overlay showcase (`--demo`).
//! Never reads `auth.json`, never contacts OpenAI, and never injects input.
#[cfg(not(windows))]
use std::env;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    backend::Backend,
    ink::Tone,
    options::{Mode, Options},
    protocol::Screen,
    renderer::Renderer,
    sandbox,
};

pub const DEMO_BANNER: &str = "Freefall Demo — click-through Wayland ink (no account required)";
pub const DEMO_LABEL: &str = "Try clicking right through this overlay!";

#[derive(Clone, Debug)]
pub struct DemoStep {
    pub title: &'static str,
    pub status: Option<(&'static str, Tone)>,
    pub commands: Vec<Value>,
    pub hold: Duration,
}

fn clamp_x(x: i32, screen: Screen) -> i32 {
    let max_x = (screen.width as i32 - 20).max(20);
    x.clamp(20, max_x)
}

fn clamp_y(y: i32, screen: Screen) -> i32 {
    let max_y = (screen.height as i32 - 20).max(20);
    y.clamp(20, max_y)
}

fn pt(x: i32, y: i32, screen: Screen) -> Value {
    json!([clamp_x(x, screen), clamp_y(y, screen)])
}

/// Sample click-through ink overlay used by the native bar's "Test Overlay" action.
pub fn sample_overlay_commands(screen: Screen) -> Vec<Value> {
    let cx = screen.width as i32 / 2;
    let cy = screen.height as i32 / 2;
    let hw = ((screen.width as i32) / 5).clamp(160, 260);
    let hh = ((screen.height as i32) / 8).clamp(64, 100);
    vec![
        json!({
            "type": "computer.ink",
            "tool": "pen",
            "color": "cyan",
            "size": 5,
            "points": [
                pt(cx - hw, cy - hh, screen),
                pt(cx + hw, cy - hh, screen),
                pt(cx + hw, cy + hh, screen),
                pt(cx - hw, cy + hh, screen),
                pt(cx - hw, cy - hh, screen),
            ],
        }),
        json!({
            "type": "computer.ink",
            "tool": "text1",
            "color": "cyan",
            "size": 26,
            "points": [pt(cx - hw + 24, cy - 18, screen)],
            "text": "freefall Overlay OK — click right through!",
        }),
    ]
}

/// Build the scripted ~9s demo command sequence scaled to `screen`.
pub fn script(screen: Screen) -> Vec<DemoStep> {
    let cx = screen.width as i32 / 2;
    let cy = screen.height as i32 / 2;
    let hw = ((screen.width as i32) / 4).clamp(200, 300);
    let hh = ((screen.height as i32) / 7).clamp(75, 110);

    let box_left = cx - hw;
    let box_right = cx + hw;
    let box_top = cy - hh;
    let box_bottom = cy + hh;

    let arrow_start = (box_left - 110, box_top - 75);
    let arrow_tip = (box_left - 12, box_top - 10);
    let head_a = (arrow_tip.0 - 30, arrow_tip.1 - 4);
    let head_b = (arrow_tip.0 - 14, arrow_tip.1 - 28);

    let underline_y = box_bottom + 36;
    let underline_left = box_left + 32;
    let underline_right = box_right - 32;

    vec![
        DemoStep {
            title: "Cyan outline box",
            status: Some((DEMO_BANNER, Tone::Info)),
            commands: vec![json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "cyan",
                "size": 6,
                "points": [
                    pt(box_left, box_top, screen),
                    pt(box_right, box_top, screen),
                    pt(box_right, box_bottom, screen),
                    pt(box_left, box_bottom, screen),
                    pt(box_left, box_top, screen),
                ],
            })],
            hold: Duration::from_millis(1600),
        },
        DemoStep {
            title: "Pointer arrow and click-through label",
            status: None,
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "orange",
                    "size": 6,
                    "points": [
                        pt(arrow_start.0, arrow_start.1, screen),
                        pt(arrow_tip.0, arrow_tip.1, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "orange",
                    "size": 6,
                    "points": [
                        pt(head_a.0, head_a.1, screen),
                        pt(arrow_tip.0, arrow_tip.1, screen),
                        pt(head_b.0, head_b.1, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 28,
                    "points": [pt(box_left + 22, cy - 20, screen)],
                    "text": DEMO_LABEL,
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Multi-color highlight stroke",
            status: Some((
                "Freefall Demo — multi-color ink strokes & labels",
                Tone::Info,
            )),
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "pen2",
                    "color": "green",
                    "size": 6,
                    "points": [
                        pt(underline_left, underline_y, screen),
                        pt(underline_right, underline_y, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "green",
                    "size": 22,
                    "points": [pt(underline_left + 12, underline_y + 18, screen)],
                    "text": "Zero account · Zero input injection",
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Eraser clears pointer and highlight strokes",
            status: Some((
                "Freefall Demo — erasing strokes with tool: \"eraser\"",
                Tone::Warning,
            )),
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 52,
                    "points": [
                        pt(arrow_start.0 - 10, arrow_start.1 - 10, screen),
                        pt(arrow_tip.0 + 6, arrow_tip.1 + 4, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 30,
                    "points": [
                        pt(underline_left - 12, underline_y, screen),
                        pt(underline_right + 12, underline_y, screen),
                    ],
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Clear all annotations cleanly",
            status: Some((
                "Freefall Demo — cleared via annotations.clear. Exiting cleanly…",
                Tone::Info,
            )),
            commands: vec![json!({"type": "annotations.clear"})],
            hold: Duration::from_millis(1400),
        },
    ]
}

/// Open a safe, input-free desktop click-through overlay when available,
/// falling back to the offline sandbox renderer otherwise.
pub async fn open_preview_renderer(opts: &Options) -> Result<(Renderer, Screen, bool)> {
    if !opts.no_overlay && opts.mode != Mode::Android {
        #[cfg(windows)]
        {
            let mut win_opts = opts.clone();
            win_opts.mode = Mode::Windows;
            win_opts.no_overlay = false;
            if let Ok(backend) = Backend::open(&win_opts).await
                && let Some(renderer) = backend.renderer
            {
                return Ok((renderer, backend.screen, true));
            }
        }
        #[cfg(not(windows))]
        if env::var_os("WAYLAND_DISPLAY").is_some() {
            let mut linux_opts = opts.clone();
            linux_opts.mode = Mode::Linux;
            linux_opts.demo = true;
            linux_opts.no_overlay = false;
            if let Ok(backend) = Backend::open(&linux_opts).await
                && let Some(renderer) = backend.renderer
            {
                return Ok((renderer, backend.screen, true));
            }
        }
    }
    let renderer = Renderer::sandbox(false)?;
    Ok((renderer, sandbox::SCREEN, false))
}

pub async fn run(opts: &Options) -> Result<()> {
    let (renderer, screen, desktop_overlay) = open_preview_renderer(opts).await?;
    let target = if desktop_overlay {
        format!(
            "Desktop click-through overlay ({}x{})",
            screen.width, screen.height
        )
    } else {
        format!("Sandbox renderer ({}x{})", screen.width, screen.height)
    };
    println!("[DEMO] {DEMO_BANNER}");
    println!("[DEMO] Renderer: {target} (press Ctrl+C to exit early)");

    let steps = script(screen);
    let playback = async {
        for (idx, step) in steps.iter().enumerate() {
            println!("[DEMO] Step {}/{}: {}", idx + 1, steps.len(), step.title);
            if let Some((banner, tone)) = step.status {
                renderer.status(banner, tone).await?;
            }
            for cmd in &step.commands {
                renderer.apply(cmd).await?;
            }
            if !desktop_overlay {
                let frame = renderer.frame().await?;
                println!("[DEMO] Rendered sandbox frame ({} bytes JPEG)", frame.len());
            }
            sleep(step.hold).await;
        }
        Ok::<(), anyhow::Error>(())
    };

    let result = tokio::select! {
        res = playback => res,
        sig = crate::interrupt() => {
            println!("[DEMO] Interrupted, resetting overlay…");
            sig
        }
    };
    let _ = renderer.reset().await;
    println!("[DEMO] Clean shutdown complete.");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ink::Ink, sandbox::Sandbox};
    use tiny_skia::Pixmap;

    fn ink_pixels(ink: &Ink, width: i32, height: i32) -> Result<Vec<u32>> {
        let mut pixmap = Pixmap::new(width as u32, height as u32)
            .ok_or_else(|| anyhow::anyhow!("Failed to allocate test pixmap"))?;
        ink.paint(&mut pixmap, width, height)?;
        Ok(pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
            .collect())
    }

    fn non_zero_count(pixels: &[u32]) -> usize {
        pixels.iter().filter(|&&p| p != 0).count()
    }

    #[test]
    fn demo_script_executes_cleanly_on_sandbox_and_ink() -> Result<()> {
        let screen = sandbox::SCREEN;
        let steps = script(screen);
        assert_eq!(steps.len(), 5);

        let total: Duration = steps.iter().map(|s| s.hold).sum();
        assert!(
            total >= Duration::from_secs(8) && total <= Duration::from_secs(10),
            "expected 8..=10s showcase, got {total:?}"
        );

        let mut ink = Ink::new(screen.width, screen.height);
        let mut box_sandbox = Sandbox::new(false);
        let mut counts = Vec::new();

        for step in &steps {
            for cmd in &step.commands {
                ink.apply(cmd)?;
                box_sandbox.execute(cmd)?;
            }
            let px = ink_pixels(&ink, screen.width as i32, screen.height as i32)?;
            counts.push(non_zero_count(&px));
            let jpeg = box_sandbox.frame()?;
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
        }

        // Step 1 draws the cyan box.
        assert!(counts[0] > 1_000, "cyan box should draw visible pixels");
        // Step 2 adds arrow + text1 label.
        assert!(counts[1] > counts[0], "arrow + label should add pixels");
        // Step 3 adds green underline + caption.
        assert!(counts[2] > counts[1], "highlight should add pixels");
        // Step 4 eraser removes arrow + green underline cleanly.
        assert!(counts[3] < counts[2], "eraser should remove strokes");
        // Step 5 annotations.clear removes all ink.
        assert_eq!(counts[4], 0, "annotations.clear must clear all ink");
        Ok(())
    }

    #[test]
    fn demo_script_scales_for_ultrawide_and_compact_screens() -> Result<()> {
        for (width, height) in [(1720, 720), (1920, 1080), (800, 600)] {
            let screen = Screen {
                width,
                height,
                ink: true,
            };
            let mut ink = Ink::new(width, height);
            for step in script(screen) {
                if let Some((text, tone)) = step.status {
                    ink.set_status(text.to_owned(), tone, Value::Null);
                }
                for cmd in step.commands {
                    ink.apply(&cmd)?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn sample_overlay_commands_render_cleanly() -> Result<()> {
        let screen = sandbox::SCREEN;
        let mut ink = Ink::new(screen.width, screen.height);
        for cmd in sample_overlay_commands(screen) {
            ink.apply(&cmd)?;
        }
        let px = ink_pixels(&ink, screen.width as i32, screen.height as i32)?;
        assert!(non_zero_count(&px) > 1_000);
        Ok(())
    }
}
