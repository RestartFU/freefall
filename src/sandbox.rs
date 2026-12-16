//! The sandbox never reads a physical display or injects input.
use anyhow::{Context as _, Result, bail};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use serde_json::Value;
use tiny_skia::{FillRule, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::{
    cursor::Cursor,
    ink::{Color, Ink, TextBlock, is_drawing},
    protocol::Screen,
};

pub const SCREEN: Screen = Screen {
    width: 1280,
    height: 720,
    ink: true,
};

pub struct Sandbox {
    demo: bool,
    cursor: Cursor,
    typed: String,
    frame: u64,
    step: u8,
    pub ink: Ink,
}

impl Sandbox {
    pub fn new(demo: bool) -> Self {
        Self {
            demo,
            cursor: Cursor { x: 640, y: 100 },
            typed: String::new(),
            frame: 0,
            step: 1,
            ink: Ink::new(SCREEN.width, SCREEN.height),
        }
    }

    pub fn execute(&mut self, command: &Value) -> Result<u8> {
        let kind = command["type"].as_str().context("Missing command type")?;
        match kind {
            _ if is_drawing(kind) => self.ink.apply(command)?,
            "computer.move" | "computer.click" => {
                self.cursor = self.cursor.target(command, SCREEN)?;
                if kind == "computer.click" {
                    let Cursor { x, y } = self.cursor;
                    println!("[SANDBOX] click at ({x}, {y})");
                    self.step = match (self.step, x, y) {
                        (step, 160..=460, 290..=430) if !self.demo || step == 1 => 2,
                        (step, 800..=1120, 410..=550) if !self.demo || step == 2 => 3,
                        _ => self.step,
                    };
                }
            }
            "computer.text" => self
                .typed
                .push_str(command["text"].as_str().context("Missing text")?),
            "computer.press" => {
                if let Some(ch) = command["character"]
                    .as_str()
                    .or_else(|| command["key"].as_str())
                    && ch.chars().count() == 1
                {
                    self.typed.push_str(ch);
                }
            }
            "computer.stop" | "computer.hangup" | "computer.release" | "computer.wait"
            | "computer.sleep" => {}
            _ => bail!("Unsupported sandbox command: {kind}"),
        }
        Ok(self.step)
    }

    pub fn frame(&mut self) -> Result<Vec<u8>> {
        let (width, height) = (SCREEN.width as i32, SCREEN.height as i32);
        let mut pixmap =
            Pixmap::new(SCREEN.width, SCREEN.height).context("Failed to allocate sandbox frame")?;
        self.frame += 1;

        pixmap.fill(Color(0.094, 0.11, 0.149, 1.0).to_skia());
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, 1280.0, 44.0) {
            let paint = Color(0.059, 0.071, 0.098, 1.0).paint();
            pixmap.fill_rect(rect, &paint, Transform::identity(), None);
        }

        let text = |pixmap: &mut Pixmap, x: f64, y: f64, size: f64, s: &str| -> Result<()> {
            let mut block = TextBlock::new(s, size, width - x as i32 - 15)?;
            block.draw(
                pixmap,
                x.round() as i32,
                y.round() as i32,
                Color(0.96, 0.97, 1.0, 1.0),
            );
            Ok(())
        };
        let button =
            |pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, (r, g, b): (f64, f64, f64)| {
                if let Some(rect) = Rect::from_xywh(x, y, w, h) {
                    let path = PathBuilder::from_rect(rect);
                    let fill = Color(r, g, b, 1.0).paint();
                    pixmap.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                    let border = Color(1.0, 1.0, 1.0, 1.0).paint();
                    let stroke = Stroke {
                        width: 4.0,
                        ..Default::default()
                    };
                    pixmap.stroke_path(&path, &border, &stroke, Transform::identity(), None);
                }
            };

        let header = if self.demo {
            format!(
                "freefall Sandbox  |  Step {}/3  |  frame={}",
                self.step, self.frame
            )
        } else {
            "freefall Sandbox".to_string()
        };
        text(&mut pixmap, 18.0, 12.0, 16.0, &header)?;
        match self.step {
            _ if !self.demo => {
                button(&mut pixmap, 160.0, 290.0, 300.0, 140.0, (0.14, 0.69, 0.37));
                text(&mut pixmap, 274.0, 348.0, 20.0, "Green")?;
                button(&mut pixmap, 800.0, 410.0, 320.0, 140.0, (0.18, 0.47, 0.9));
                text(&mut pixmap, 936.0, 468.0, 20.0, "Blue")?;
                match self.step {
                    2 => text(&mut pixmap, 206.0, 450.0, 18.0, "Green selected")?,
                    3 => text(&mut pixmap, 884.0, 570.0, 18.0, "Blue selected")?,
                    _ => {}
                }
            }
            1 => {
                text(
                    &mut pixmap,
                    140.0,
                    180.0,
                    22.0,
                    "TASK STEP 1: Click the GREEN button on the LEFT.",
                )?;
                button(&mut pixmap, 160.0, 290.0, 300.0, 140.0, (0.14, 0.69, 0.37));
                text(&mut pixmap, 215.0, 348.0, 20.0, "STEP 1: CLICK ME")?;
            }
            2 => {
                text(&mut pixmap, 140.0, 120.0, 22.0, "STEP 1 COMPLETE!")?;
                text(
                    &mut pixmap,
                    140.0,
                    180.0,
                    22.0,
                    "TASK STEP 2: Now click the BLUE button on the RIGHT.",
                )?;
                button(&mut pixmap, 800.0, 410.0, 320.0, 140.0, (0.18, 0.47, 0.9));
                text(&mut pixmap, 878.0, 468.0, 20.0, "STEP 2: FINISH")?;
            }
            _ => {
                button(&mut pixmap, 280.0, 240.0, 720.0, 220.0, (0.12, 0.35, 0.22));
                text(
                    &mut pixmap,
                    395.0,
                    317.0,
                    21.0,
                    "ALL STEPS COMPLETE! YOU MAY STOP NOW.",
                )?;
            }
        }
        if !self.typed.is_empty() {
            let visible: String = self
                .typed
                .chars()
                .filter(|&c| c != '\0')
                .take(500)
                .collect();
            text(
                &mut pixmap,
                110.0,
                620.0,
                18.0,
                &format!("Typed: {visible}"),
            )?;
        }
        self.ink.paint(&mut pixmap, width, height)?;

        let mut pb = PathBuilder::new();
        pb.move_to(0.0, 0.0);
        pb.line_to(16.0, 12.0);
        pb.line_to(6.0, 14.0);
        pb.line_to(2.0, 22.0);
        pb.close();
        if let Some(cursor_path) = pb.finish() {
            let transform = Transform::from_translate(self.cursor.x as f32, self.cursor.y as f32);
            let fill = Color(1.0, 0.27, 0.27, 1.0).paint();
            pixmap.fill_path(&cursor_path, &fill, FillRule::Winding, transform, None);
            let outline = Color(1.0, 1.0, 1.0, 1.0).paint();
            let stroke = Stroke {
                width: 1.0,
                ..Default::default()
            };
            pixmap.stroke_path(&cursor_path, &outline, &stroke, transform, None);
        }

        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for &[r, g, b, _] in pixmap.data().as_chunks::<4>().0 {
            rgb.extend_from_slice(&[r, g, b]);
        }
        let mut jpeg = vec![];
        JpegEncoder::new_with_quality(&mut jpeg, 85).encode(
            &rgb,
            SCREEN.width,
            SCREEN.height,
            ExtendedColorType::Rgb8,
        )?;
        Ok(jpeg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_clicks_inside_the_current_button_advance() -> Result<()> {
        let mut sandbox = Sandbox::new(true);
        assert_eq!(
            sandbox.execute(&json!({"type":"computer.click","x":960,"y":480}))?,
            1
        );
        assert_eq!(
            sandbox.execute(
                &json!({"type":"computer.move","x":{"absolute":310},"y":{"absolute":360}})
            )?,
            1
        );
        assert_eq!(sandbox.execute(&json!({"type":"computer.click"}))?, 2);
        assert_eq!(
            sandbox.execute(
                &json!({"type":"computer.click","x":{"absolute":960},"y":{"absolute":480}})
            )?,
            3
        );
        assert!(sandbox.frame()?.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn label_renders_in_jpeg_without_typing() -> Result<()> {
        let mut sandbox = Sandbox::new(false);
        sandbox.execute(&json!({"type":"computer.ink","tool":"text1","text":"Hello World","color":"cyan","points":["160,250"],"size":28}))?;
        assert!(sandbox.typed.is_empty());
        let mut frame = image::load_from_memory(&sandbox.frame()?)?;
        let label = frame.crop(160, 250, 220, 33).to_rgb8();
        assert!(
            label
                .pixels()
                .filter(|p| p.0.iter().all(|c| *c > 170))
                .count()
                > 250
        );
        sandbox.execute(&json!({"type":"computer.text","text":"Typed"}))?;
        assert_eq!(sandbox.typed, "Typed");
        Ok(())
    }
}
