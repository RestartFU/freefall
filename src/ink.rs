//! Ink is stored in video pixels, separately from the application and status layer.
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI},
    sync::{Mutex, OnceLock},
};

use anyhow::{Context as _, Result, bail, ensure};
use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use serde_json::Value;
use tiny_skia::{
    BlendMode, Color as SkiaColor, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path,
    PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

pub(crate) type Point = (f64, f64);

struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

fn text_engine() -> &'static Mutex<TextEngine> {
    static ENGINE: OnceLock<Mutex<TextEngine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut font_system = FontSystem::new();
        let has_sans = font_system
            .db()
            .query(&cosmic_text::fontdb::Query {
                families: &[Family::SansSerif],
                ..Default::default()
            })
            .is_some();
        if let Some(ubuntu) = eframe::egui::FontDefinitions::default()
            .font_data
            .get("Ubuntu-Light")
        {
            font_system
                .db_mut()
                .load_font_data(ubuntu.font.as_ref().as_ref().to_vec());
            if !has_sans {
                font_system.db_mut().set_sans_serif_family("Ubuntu");
            }
        }
        font_system
            .db_mut()
            .load_font_data(crate::brand::UI_FONT.to_vec());
        Mutex::new(TextEngine {
            font_system,
            swash_cache: SwashCache::new(),
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Color(
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
);

impl Color {
    pub(crate) fn parse(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "red" => Self(1.0, 0.25, 0.25, 0.92),
            "green" => Self(0.20, 0.85, 0.45, 0.92),
            "blue" => Self(0.25, 0.58, 1.0, 0.92),
            "yellow" => Self(1.0, 0.85, 0.15, 0.92),
            "orange" => Self(1.0, 0.55, 0.15, 0.92),
            "purple" => Self(0.72, 0.35, 1.0, 0.92),
            "pink" => Self(1.0, 0.42, 0.72, 0.92),
            "magenta" => Self(0.95, 0.30, 0.85, 0.92),
            "white" => Self(1.0, 1.0, 1.0, 0.95),
            "black" => Self(0.08, 0.08, 0.10, 0.90),
            "gray" | "grey" => Self(0.65, 0.68, 0.72, 0.88),
            "primary" => Self(0.25, 0.75, 1.0, 0.95),
            "secondary" => Self(0.95, 0.65, 0.20, 0.90),
            hex if hex.starts_with('#')
                && matches!(hex.len(), 7 | 9)
                && hex[1..].bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                let component =
                    |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
                Self(
                    component(1),
                    component(3),
                    component(5),
                    if hex.len() == 9 { component(7) } else { 0.92 },
                )
            }
            _ => Self(0.15, 0.88, 0.95, 0.92),
        }
    }

    pub(crate) fn to_skia(self) -> SkiaColor {
        SkiaColor::from_rgba(self.0 as f32, self.1 as f32, self.2 as f32, self.3 as f32)
            .unwrap_or(SkiaColor::TRANSPARENT)
    }

    fn to_text_color(self) -> TextColor {
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        TextColor::rgba(byte(self.0), byte(self.1), byte(self.2), byte(self.3))
    }

    pub(crate) fn paint(self) -> Paint<'static> {
        let mut paint = Paint::default();
        paint.set_color(self.to_skia());
        paint.anti_alias = true;
        paint
    }
}

pub(crate) fn pixmap_to_bgra(pixmap: &Pixmap) -> Vec<u8> {
    let src = pixmap.data();
    let mut dst = Vec::with_capacity(src.len());
    for &[r, g, b, a] in src.as_chunks::<4>().0 {
        dst.extend_from_slice(&[b, g, r, a]);
    }
    dst
}

fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= pixmap.width() || uy >= pixmap.height() {
        return;
    }
    let idx = ((uy * pixmap.width() + ux) * 4) as usize;
    let dst = &mut pixmap.data_mut()[idx..idx + 4];
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;
    dst[0] = (sr + (u32::from(dst[0]) * inv + 127) / 255).min(255) as u8;
    dst[1] = (sg + (u32::from(dst[1]) * inv + 127) / 255).min(255) as u8;
    dst[2] = (sb + (u32::from(dst[2]) * inv + 127) / 255).min(255) as u8;
    dst[3] = (sa + (u32::from(dst[3]) * inv + 127) / 255).min(255) as u8;
}

pub(crate) struct TextBlock {
    buffer: Buffer,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) line_count: usize,
}

impl TextBlock {
    pub(crate) fn new(text: &str, size: f64, max_width: i32) -> Result<Self> {
        let attrs = Attrs::new().family(Family::SansSerif).weight(Weight::BOLD);
        Self::with_attrs(text, size, max_width, &attrs)
    }

    /// Text in the same typeface as the control bar.
    fn ui(text: &str, size: f64, max_width: i32) -> Result<Self> {
        let attrs = Attrs::new()
            .family(Family::Name("Adwaita Sans"))
            .weight(Weight::MEDIUM);
        Self::with_attrs(text, size, max_width, &attrs)
    }

    fn with_attrs(text: &str, size: f64, max_width: i32, attrs: &Attrs<'_>) -> Result<Self> {
        ensure!(
            !text.contains('\0') && text.len() <= 64 * 1024,
            "Invalid display text"
        );
        let font_size = (size as f32).max(1.0);
        let line_height = (font_size * 1.25).ceil().max(font_size + 1.0);
        let mut engine = text_engine().lock().unwrap();
        let mut buffer = Buffer::new(
            &mut engine.font_system,
            Metrics::new(font_size, line_height),
        );
        let mut borrowed = buffer.borrow_with(&mut engine.font_system);
        borrowed.set_wrap(Wrap::WordOrGlyph);
        borrowed.set_size(Some(max_width.max(1) as f32), None);
        borrowed.set_text(text, attrs, Shaping::Advanced, None);
        borrowed.shape_until_scroll(false);

        let mut max_w = 0.0f32;
        let mut total_h = 0.0f32;
        let mut line_count = 0usize;
        for run in buffer.layout_runs() {
            max_w = max_w.max(run.line_w);
            total_h = total_h.max(run.line_top + run.line_height);
            line_count += 1;
        }
        Ok(Self {
            buffer,
            width: max_w.ceil().max(1.0) as i32,
            height: total_h.ceil().max(1.0) as i32,
            line_count: line_count.max(1),
        })
    }

    pub(crate) fn draw(&mut self, pixmap: &mut Pixmap, ox: i32, oy: i32, color: Color) {
        let mut engine = text_engine().lock().unwrap();
        let TextEngine {
            font_system,
            swash_cache,
        } = &mut *engine;
        self.buffer.draw(
            font_system,
            swash_cache,
            color.to_text_color(),
            |x, y, w, h, c| {
                let (r, g, b, a) = c.as_rgba_tuple();
                if a == 0 {
                    return;
                }
                for dy in 0..h as i32 {
                    for dx in 0..w as i32 {
                        blend_pixel(pixmap, ox + x + dx, oy + y + dy, r, g, b, a);
                    }
                }
            },
        );
    }
}

fn coordinate(value: &Value, last: Option<f64>) -> Result<f64> {
    let (number, relative) = if let Some(delta) = value.get("relative") {
        (delta, true)
    } else if let Some(abs) = value.get("absolute") {
        (abs, false)
    } else {
        (
            value,
            value
                .as_str()
                .is_some_and(|s| s.trim().starts_with(['+', '-'])),
        )
    };
    let mut n = number
        .as_f64()
        .or_else(|| number.as_str()?.trim().parse().ok())
        .context("Invalid ink coordinate")?;
    if relative {
        n += last.context("Relative ink needs a previous point")?;
    }
    ensure!(
        n.is_finite() && n.abs() <= 1_000_000.0,
        "Invalid ink coordinate"
    );
    Ok(n)
}

pub(crate) fn point(value: &Value, previous: Option<Point>) -> Result<Point> {
    let pair = |x: &Value, y: &Value| -> Result<Point> {
        Ok((
            coordinate(x, previous.map(|p| p.0))?,
            coordinate(y, previous.map(|p| p.1))?,
        ))
    };
    match value {
        Value::String(s) => {
            let (x, y) = s.split_once(',').context("Expected x,y")?;
            pair(&Value::from(x), &Value::from(y))
        }
        Value::Array(a) if a.len() == 2 => pair(&a[0], &a[1]),
        Value::Object(_) => pair(&value["x"], &value["y"]),
        _ => bail!("Invalid point"),
    }
}

fn points(values: &Value, mut last: Option<Point>) -> Result<Vec<Point>> {
    let list = values.as_array().context("Missing points")?;
    ensure!(!list.is_empty(), "Ink needs at least one point");
    list.iter()
        .map(|v| {
            let next = point(v, last)?;
            last = Some(next);
            Ok(next)
        })
        .collect()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.max(0.0).min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn arc_path(cx: f64, cy: f64, r: f64, start: f64, end: f64) -> Option<Path> {
    let sweep = end - start;
    if sweep.abs() >= 2.0 * PI - 1e-4 {
        return PathBuilder::from_circle(cx as f32, cy as f32, r as f32);
    }
    let segments = ((sweep.abs() / FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / segments as f64;
    let alpha = (4.0 / 3.0) * (step / 4.0).tan();
    let mut pb = PathBuilder::new();
    let mut a = start;
    pb.move_to((cx + r * a.cos()) as f32, (cy + r * a.sin()) as f32);
    for _ in 0..segments {
        let next = a + step;
        let (sa, ca) = a.sin_cos();
        let (sn, cn) = next.sin_cos();
        let x1 = cx + r * (ca - alpha * sa);
        let y1 = cy + r * (sa + alpha * ca);
        let x2 = cx + r * (cn + alpha * sn);
        let y2 = cy + r * (sn - alpha * cn);
        let x3 = cx + r * cn;
        let y3 = cy + r * sn;
        pb.cubic_to(
            x1 as f32, y1 as f32, x2 as f32, y2 as f32, x3 as f32, y3 as f32,
        );
        a = next;
    }
    pb.finish()
}

fn stroke_path(
    pixmap: &mut Pixmap,
    path: &[Point],
    width: f32,
    paint: &Paint<'_>,
    transform: Transform,
) {
    let mut pb = PathBuilder::new();
    let (x0, y0) = path[0];
    pb.move_to(x0 as f32, y0 as f32);
    if path.len() == 1 {
        // Zero-length segment with round cap draws a dot, matching Cairo's line_to(x0, y0).
        pb.line_to(x0 as f32 + 0.01, y0 as f32);
    } else {
        for &(x, y) in &path[1..] {
            pb.line_to(x as f32, y as f32);
        }
    }
    if let Some(built) = pb.finish() {
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&built, paint, &stroke, transform, None);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

struct Reply {
    at: Point,
    text: String,
    size: f64,
    color: Color,
    expires: Value,
}

pub struct Ink {
    width: i32,
    height: i32,
    surface: Option<Pixmap>,
    /// Expiry of the latest stroke. The stroke layer goes away as a whole.
    surface_expires: Value,
    /// Replies stay separate from strokes, so each one can go away by itself.
    replies: Vec<Reply>,
    positions: HashMap<String, Point>,
    shapes: Vec<Value>,
    status: Option<Message>,
    reply: Option<Message>,
    /// Someone else shows messages, so `paint` leaves them out.
    pub(crate) messages_elsewhere: bool,
    /// Changes whenever anything other than a message does.
    pub(crate) revision: u64,
}

/// Text for the panel at the top of the screen.
struct Message {
    text: String,
    tone: Tone,
    expires: Value,
}

/// Strokes are kept at this multiple of the video size, so they stay sharp on the screen.
const STROKE_DENSITY: f32 = 2.0;

pub fn is_drawing(kind: &str) -> bool {
    let short = kind.rsplit('.').next().unwrap_or_default();
    matches!(
        short,
        "ink"
            | "clear"
            | "box"
            | "rect"
            | "fill"
            | "platter"
            | "line"
            | "circle"
            | "arc"
            | "angle"
            | "polyline"
            | "label"
            | "text1"
            | "eraser"
            | "pen"
            | "pen2"
            | "pen3"
            | "pen4"
            | "pen5"
            | "pen6"
            | "pen7"
    ) || matches!(
        kind,
        "annotation.text"
            | "annotations.text"
            | "drawing.text"
            | "annotations.expire"
            | "annotations.reply"
    )
}

impl Ink {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width as i32,
            height: height as i32,
            surface: None,
            surface_expires: Value::Null,
            replies: vec![],
            positions: HashMap::new(),
            shapes: vec![],
            status: None,
            reply: None,
            messages_elsewhere: false,
            revision: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self {
            messages_elsewhere: self.messages_elsewhere,
            revision: self.revision + 1,
            ..Self::new(self.width as u32, self.height as u32)
        };
    }

    /// What the panel should show. A status matters more than an earlier reply.
    pub fn message(&self) -> Option<(&str, Tone)> {
        let message = self.status.as_ref().or(self.reply.as_ref())?;
        Some((&message.text, message.tone))
    }

    pub fn set_status(&mut self, text: String, tone: Tone, expires: Value) {
        self.status = (!text.trim().is_empty() && !text.contains('\0')).then(|| Message {
            text: text.chars().take(500).collect(),
            tone,
            expires,
        });
    }

    pub fn apply(&mut self, cmd: &Value) -> Result<()> {
        let kind = cmd["type"].as_str().context("Missing drawing type")?;
        ensure!(is_drawing(kind), "Unsupported drawing type");
        let short = kind.rsplit('.').next().unwrap_or_default();
        if short == "reply" {
            let text = cmd["text"].as_str().context("Missing reply text")?;
            ensure!(!text.trim().is_empty(), "Empty ink text");
            ensure!(!text.contains('\0'), "Invalid display text");
            if cmd["points"].is_array() {
                let path = points(&cmd["points"], self.positions.get("text1").copied())?;
                self.positions.insert("text1".into(), *path.last().unwrap());
            }
            self.reply = Some(Message {
                text: text.to_owned(),
                tone: if cmd["tone"] == "warning" {
                    Tone::Warning
                } else {
                    Tone::Info
                },
                expires: cmd["expires"].clone(),
            });
            return Ok(());
        }
        self.revision += 1;
        match short {
            "clear" => {
                self.reply = None;
                self.surface = None;
                self.replies.clear();
                self.positions.clear();
                self.shapes.clear();
            }
            // Pen positions stay, since later relative points may refer to them.
            "expire" => {
                let id = &cmd["expires"];
                self.shapes.retain(|s| s["expires"] != *id);
                self.replies.retain(|r| r.expires != *id);
                for message in [&mut self.reply, &mut self.status] {
                    message.take_if(|m| m.expires == *id);
                }
                if self.surface_expires == *id {
                    self.surface = None;
                }
            }
            "ink" => self.draw_ink(cmd, cmd["tool"].as_str().unwrap_or("pen"))?,
            "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "eraser" => {
                self.draw_ink(cmd, short)?
            }
            "text1" if cmd["points"].is_array() => self.draw_ink(cmd, short)?,
            _ => {
                // Validate before storing a shape that must be replayable on every redraw.
                let mut scratch =
                    Pixmap::new(1, 1).context("Failed to allocate scratch surface")?;
                self.draw_shape(&mut scratch, Transform::identity(), cmd)?;
                if !cmd["drawing_id"].is_null() {
                    self.shapes.retain(|s| s["drawing_id"] != cmd["drawing_id"]);
                }
                if self.shapes.len() >= 200 {
                    self.shapes.remove(0);
                }
                self.shapes.push(cmd.clone());
            }
        }
        Ok(())
    }

    fn draw_ink(&mut self, cmd: &Value, tool: &str) -> Result<()> {
        ensure!(
            matches!(
                tool,
                "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "text1" | "eraser"
            ),
            "Unsupported ink tool: {tool}"
        );
        let size = cmd["size"]
            .as_f64()
            .unwrap_or(if tool == "text1" { 26.0 } else { 5.0 });
        ensure!(
            size > 0.0 && size <= 2.0 * f64::from(self.width.max(self.height)),
            "Invalid ink size"
        );
        let path = points(&cmd["points"], self.positions.get(tool).copied())?;
        let color = Color::parse(cmd["color"].as_str().unwrap_or("primary"));
        if tool == "text1" {
            let reply = Reply {
                at: path[0],
                text: cmd["text"].as_str().context("Missing ink text")?.to_owned(),
                size,
                color,
                expires: cmd["expires"].clone(),
            };
            // Validate before storing, as with shapes.
            let mut scratch = Pixmap::new(1, 1).context("Failed to allocate scratch surface")?;
            self.draw_reply(&mut scratch, Transform::identity(), &reply)?;
            if self.replies.len() >= 200 {
                self.replies.remove(0);
            }
            self.replies.push(reply);
        } else {
            if self.surface.is_none() {
                self.surface = Some(
                    Pixmap::new(
                        (self.width as f32 * STROKE_DENSITY) as u32,
                        (self.height as f32 * STROKE_DENSITY) as u32,
                    )
                    .context("Failed to allocate ink surface")?,
                );
            }
            let surface = self.surface.as_mut().unwrap();
            self.surface_expires = cmd["expires"].clone();
            let mut paint = color.paint();
            if tool == "eraser" {
                paint.blend_mode = BlendMode::Clear;
            }
            let dense = Transform::from_scale(STROKE_DENSITY, STROKE_DENSITY);
            stroke_path(surface, &path, size as f32, &paint, dense);
            if tool == "eraser" {
                self.erase_labels(&path, size as f32)?;
            }
        }
        self.positions
            .insert(tool.to_owned(), *path.last().unwrap());
        Ok(())
    }

    /// Removes whole labels the eraser touches. They are replayed on every redraw, so
    /// clearing pixels in the ink layer cannot hide them.
    fn erase_labels(&mut self, path: &[Point], size: f32) -> Result<()> {
        let is_label = |cmd: &Value| {
            let kind = cmd["type"].as_str().unwrap_or_default();
            matches!(
                kind.rsplit('.').next().unwrap_or_default(),
                "label" | "text" | "text1"
            )
        };
        if self.replies.is_empty() && !self.shapes.iter().any(is_label) {
            return Ok(());
        }
        let layer = || {
            Pixmap::new(self.width as u32, self.height as u32)
                .context("Failed to allocate eraser surface")
        };
        let mut erased = layer()?;
        let paint = Color(1.0, 1.0, 1.0, 1.0).paint();
        stroke_path(&mut erased, path, size, &paint, Transform::identity());
        let hit = |label: &Pixmap| {
            label
                .pixels()
                .iter()
                .zip(erased.pixels())
                .any(|(a, b)| a.alpha() > 0 && b.alpha() > 0)
        };
        let mut touched_replies = Vec::with_capacity(self.replies.len());
        for reply in &self.replies {
            let mut label = layer()?;
            self.draw_reply(&mut label, Transform::identity(), reply)?;
            touched_replies.push(hit(&label));
        }
        let mut kept = Vec::with_capacity(self.shapes.len());
        for cmd in &self.shapes {
            let mut touched = false;
            if is_label(cmd) {
                let mut label = layer()?;
                self.draw_shape(&mut label, Transform::identity(), cmd)?;
                touched = hit(&label);
            }
            if !touched {
                kept.push(cmd.clone());
            }
        }
        self.shapes = kept;
        let mut touched = touched_replies.into_iter();
        self.replies.retain(|_| !touched.next().unwrap_or_default());
        Ok(())
    }

    fn draw_reply(&self, pixmap: &mut Pixmap, transform: Transform, reply: &Reply) -> Result<()> {
        draw_label(
            pixmap,
            transform,
            self.width,
            self.height,
            reply.at,
            &reply.text,
            reply.size,
            reply.color,
        )
    }

    pub fn paint(&self, pixmap: &mut Pixmap, width: i32, height: i32) -> Result<()> {
        let sx = f32::from(width as u16) / self.width as f32;
        let sy = f32::from(height as u16) / self.height as f32;
        let scale = Transform::from_scale(sx, sy);
        for cmd in &self.shapes {
            self.draw_shape(pixmap, scale, cmd)?;
        }
        if let Some(ink) = &self.surface {
            let paint = PixmapPaint {
                opacity: 1.0,
                blend_mode: BlendMode::SourceOver,
                quality: FilterQuality::Bilinear,
            };
            let placed = scale.pre_scale(1.0 / STROKE_DENSITY, 1.0 / STROKE_DENSITY);
            pixmap.draw_pixmap(0, 0, ink.as_ref(), &paint, placed, None);
        }
        for reply in &self.replies {
            self.draw_reply(pixmap, scale, reply)?;
        }
        if let Some((text, tone)) = self.message()
            && !self.messages_elsewhere
        {
            draw_panel(pixmap, text, tone)?;
        }
        Ok(())
    }

    fn draw_shape(&self, pixmap: &mut Pixmap, transform: Transform, cmd: &Value) -> Result<()> {
        let short = cmd["type"]
            .as_str()
            .unwrap_or_default()
            .rsplit('.')
            .next()
            .unwrap_or_default();
        let style = &cmd["style"];
        let color = Color::parse(
            [
                &style["color"],
                &style["stroke"],
                &style["fill"],
                &cmd["color"],
                &cmd["stroke"],
                &cmd["fill"],
                &cmd["tint"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("cyan"),
        );
        let line = style["width"]
            .as_f64()
            .or_else(|| cmd["stroke_width"].as_f64())
            .or_else(|| {
                cmd["height"]
                    .is_null()
                    .then(|| cmd["width"].as_f64())
                    .flatten()
            })
            .unwrap_or(4.0)
            .clamp(2.0, 512.0) as f32;
        let label = ["label", "title", "text", "label_text"]
            .iter()
            .find_map(|k| cmd[*k].as_str());
        let stroke_paint = color.paint();
        let stroke = Stroke {
            width: line,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        match short {
            "box" | "rect" | "fill" | "platter" => {
                let (x, y, w, h) = rectangle(cmd)?;
                let (rx, ry, rw, rh) = (
                    x.min(x + w) as f32,
                    y.min(y + h) as f32,
                    w.abs() as f32,
                    h.abs() as f32,
                );
                if let Some(rect) = Rect::from_xywh(rx, ry, rw, rh) {
                    let path = PathBuilder::from_rect(rect);
                    if matches!(short, "fill" | "platter") {
                        let fill_paint = Color(
                            color.0,
                            color.1,
                            color.2,
                            if short == "fill" { 0.25 } else { 0.72 },
                        )
                        .paint();
                        pixmap.fill_path(&path, &fill_paint, FillRule::Winding, transform, None);
                    }
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                }
                if let Some(text) = label {
                    draw_label(
                        pixmap,
                        transform,
                        self.width,
                        self.height,
                        (x, y - 38.0),
                        text,
                        20.0,
                        color,
                    )?;
                }
            }
            "circle" | "arc" => {
                let (x, y) = point(cmd.get("center").unwrap_or(cmd), None)?;
                let r = cmd["radius"].as_f64().unwrap_or(30.0);
                ensure!(r > 0.0 && r <= 1_000_000.0, "Invalid radius");
                let (start, end) = if short == "circle" {
                    (0.0, 2.0 * PI)
                } else {
                    (
                        cmd["start_degrees"].as_f64().unwrap_or(0.0).to_radians(),
                        cmd["end_degrees"].as_f64().unwrap_or(180.0).to_radians(),
                    )
                };
                ensure!(
                    start.abs() <= 4.0 * PI && end.abs() <= 4.0 * PI,
                    "Invalid arc angles"
                );
                if let Some(path) = arc_path(x, y, r, start, end) {
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                }
            }
            "line" => {
                let endpoint = |name: &str, x: &str, y: &str| -> Result<Point> {
                    if let Some(p) = cmd.get(name) {
                        point(p, None)
                    } else {
                        Ok((coordinate(&cmd[x], None)?, coordinate(&cmd[y], None)?))
                    }
                };
                stroke_path(
                    pixmap,
                    &[endpoint("from", "x1", "y1")?, endpoint("to", "x2", "y2")?],
                    line,
                    &stroke_paint,
                    transform,
                );
            }
            "polyline" | "angle" => {
                let path = points(cmd.get("points").unwrap_or(&cmd["ink"]["points"]), None)?;
                stroke_path(pixmap, &path, line, &stroke_paint, transform);
            }
            "label" | "text" | "text1" => {
                let anchor = cmd.get("at").or_else(|| cmd.get("origin")).unwrap_or(cmd);
                draw_label(
                    pixmap,
                    transform,
                    self.width,
                    self.height,
                    point(anchor, None)?,
                    label.context("Missing label")?,
                    cmd["size"].as_f64().unwrap_or(22.0).max(1.0),
                    color,
                )?;
            }
            _ => bail!("Unsupported shape: {short}"),
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_label(
    pixmap: &mut Pixmap,
    transform: Transform,
    canvas_w: i32,
    canvas_h: i32,
    (px, py): Point,
    text: &str,
    size: f64,
    color: Color,
) -> Result<()> {
    ensure!(!text.trim().is_empty(), "Empty ink text");
    let (w, h) = (f64::from(canvas_w), f64::from(canvas_h));
    let size = size.min(h / 2.0).min(w / 2.0);
    // Lay the text out in output pixels. Scaling a finished picture would blur it.
    let k = f64::from(transform.sx).max(0.01);
    let pad = (size * 0.55).max(5.0);
    let dot = size * 0.34;
    let left = pad + dot + size * 0.42;
    let mut block = TextBlock::ui(text, size * k, ((w - left - pad) * k) as i32)?;
    let pad_y = size * 0.28;
    let (width, height) = (
        f64::from(block.width) / k + left + pad,
        f64::from(block.height.max(1)) / k + 2.0 * pad_y,
    );
    // Keep a single label below an adjacent box. Move multiline answers up to fit.
    let room = if block.line_count == 1 {
        h.min((h - py).max(20.0))
    } else {
        h
    };
    let fit = 1.0f64.min(room / height).min(w / width);
    let x = (px - pad * fit).min(w - width * fit).max(0.0);
    let y = py.min(h - height * fit).max(0.0);

    let (bw, bh) = ((width * k).ceil(), (height * k).ceil());
    let Some(mut chip) = Pixmap::new(bw.max(1.0) as u32, bh.max(1.0) as u32) else {
        return Ok(());
    };
    let radius = (size * 0.62 * k).min(bh / 2.0);
    draw_card(&mut chip, (0.0, 0.0), (bw, bh), radius, 1.0);
    let line = f64::from(block.height) / block.line_count as f64;
    if let Some(circle) = PathBuilder::from_circle(
        ((pad + dot / 2.0) * k) as f32,
        (pad_y * k + line / 2.0) as f32,
        (dot * k / 2.0) as f32,
    ) {
        let accent = Color(color.0, color.1, color.2, 1.0).paint();
        chip.fill_path(
            &circle,
            &accent,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    block.draw(
        &mut chip,
        (left * k).round() as i32,
        (pad_y * k).round() as i32,
        PANEL_TEXT,
    );

    let (at_x, at_y) = (
        (x * k).round() as f32,
        (y * f64::from(transform.sy)).round() as f32,
    );
    let placed = Transform::from_translate(at_x, at_y).pre_scale(fit as f32, fit as f32);
    let paint = PixmapPaint {
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    pixmap.draw_pixmap(0, 0, chip.as_ref(), &paint, placed, None);
    Ok(())
}

const PANEL_TEXT: Color = Color(0.96, 0.96, 0.97, 1.0);

/// The dark surface shared by labels and the panel, with a hairline edge.
fn draw_card(pixmap: &mut Pixmap, at: Point, size: Point, radius: f64, unit: f64) {
    let edge = unit as f32;
    if let Some(card) = rounded_rect_path(
        at.0 as f32 + edge / 2.0,
        at.1 as f32 + edge / 2.0,
        size.0 as f32 - edge,
        size.1 as f32 - edge,
        radius as f32,
    ) {
        let fill = Color(0.094, 0.094, 0.11, 0.94).paint();
        pixmap.fill_path(&card, &fill, FillRule::Winding, Transform::identity(), None);
        let stroke = Stroke {
            width: edge,
            ..Default::default()
        };
        let line = Color(1.0, 1.0, 1.0, 0.16).paint();
        pixmap.stroke_path(&card, &line, &stroke, Transform::identity(), None);
    }
}

/// Draws the message panel where the GNOME extension cannot.
fn draw_panel(pixmap: &mut Pixmap, text: &str, tone: Tone) -> Result<()> {
    let (width, height) = (f64::from(pixmap.width()), f64::from(pixmap.height()));
    let unit = (height / 1440.0).max(1.0);
    let limit = (560.0 * unit).min(width * 0.8);
    let mut block = TextBlock::ui(text, 17.0 * unit, limit as i32)?;
    let accent = match tone {
        Tone::Info => None,
        Tone::Warning => Some(Color(1.0, 0.70, 0.25, 1.0)),
        Tone::Error => Some(Color(1.0, 0.36, 0.34, 1.0)),
    };
    let (side, above) = (24.0 * unit, 14.0 * unit);
    let lead = if accent.is_some() { 19.0 * unit } else { 0.0 };
    let size = (
        f64::from(block.width) + 2.0 * side + lead,
        f64::from(block.height) + 2.0 * above,
    );
    // Clear of a desktop's top bar.
    let at = (
        ((width - size.0) / 2.0).round().max(0.0),
        (44.0 * unit).round().min(height * 0.1),
    );
    draw_card(pixmap, at, size, (size.1 / 2.0).min(28.0 * unit), unit);
    if let Some(accent) = accent
        && let Some(circle) = PathBuilder::from_circle(
            (at.0 + side + 2.0 * unit) as f32,
            (at.1 + size.1 / 2.0) as f32,
            (4.0 * unit) as f32,
        )
    {
        pixmap.fill_path(
            &circle,
            &accent.paint(),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    block.draw(
        pixmap,
        (at.0 + side + lead).round() as i32,
        (at.1 + above).round() as i32,
        PANEL_TEXT,
    );
    Ok(())
}

fn rectangle(cmd: &Value) -> Result<(f64, f64, f64, f64)> {
    if let (Some(origin), Some(size)) = (cmd.get("origin"), cmd.get("size")) {
        let (x, y) = point(origin, None)?;
        let (w, h) = if size.is_object() {
            (
                coordinate(&size["width"], None)?,
                coordinate(&size["height"], None)?,
            )
        } else {
            point(size, None)?
        };
        Ok((x, y, w, h))
    } else if let (Some(from), Some(to)) = (cmd.get("from"), cmd.get("to")) {
        let (x, y) = point(from, None)?;
        let (a, b) = point(to, Some((x, y)))?;
        Ok((x.min(a), y.min(b), (x - a).abs(), (y - b).abs()))
    } else {
        let (x, y) = point(cmd, None)?;
        let dimension = |keys: [&str; 3], default: f64| {
            keys.iter()
                .find_map(|k| cmd[*k].as_f64())
                .unwrap_or(default)
                .clamp(-1_000_000.0, 1_000_000.0)
        };
        Ok((
            x,
            y,
            dimension(["width_px", "w", "width"], 120.0),
            dimension(["height_px", "h", "height"], 60.0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn outline() -> Value {
        json!({"type":"computer.ink","tool":"pen","color":"cyan","size":6,
            "points":["156,288","464,288","464,436","156,436","156,288"]})
    }

    fn pixels(ink: &Ink) -> Result<Vec<u32>> {
        let mut pixmap = Pixmap::new(ink.width as u32, ink.height as u32)
            .context("Failed to allocate test pixmap")?;
        ink.paint(&mut pixmap, ink.width, ink.height)?;
        Ok(pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
            .collect())
    }

    #[test]
    fn ink_coordinates_are_relative_per_tool_and_validate_before_drawing() -> Result<()> {
        assert_eq!(point(&json!("+20,-5"), Some((10.0, 12.0)))?, (30.0, 7.0));
        assert_eq!(
            point(
                &json!({"x":{"absolute":1},"y":{"relative":2}}),
                Some((3.0, 4.0))
            )?,
            (1.0, 6.0)
        );
        let mut ink = Ink::new(640, 480);
        for invalid in [
            json!([]),
            json!(["+1,+2"]),
            json!(["nan,0"]),
            json!(["3,4", "bad"]),
        ] {
            let mut cmd = outline();
            cmd["points"] = invalid;
            assert!(ink.apply(&cmd).is_err());
            assert!(ink.surface.is_none());
        }
        ink.apply(&outline())?;
        let mut cmd = json!({"type":"computer.ink","tool":"pen2","points":["+5,+2"]});
        assert!(ink.apply(&cmd).is_err());
        cmd["tool"] = json!("pen");
        ink.apply(&cmd)?;
        assert_eq!(ink.positions["pen"], (161.0, 290.0));
        Ok(())
    }

    #[test]
    fn label_preserves_box_edge_and_eraser_only_clears_ink() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        ink.apply(&outline())?;
        let before = pixels(&ink)?;
        for (x, y) in [(156, 350), (464, 350), (300, 288), (300, 436)] {
            assert_ne!(before[y * 640 + x], 0);
        }
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":48,"points":["165,441"],"text":"TOTAL"}))?;
        let after = pixels(&ink)?;
        assert_eq!(&before[434 * 640..439 * 640], &after[434 * 640..439 * 640]);
        assert_ne!(before, after);
        ink.apply(&json!({"type":"computer.ink","tool":"eraser","size":500,"points":["130,330","490,330"]}))?;
        assert!(pixels(&ink)?.iter().all(|&p| p == 0));
        ink.apply(&outline())?;
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.surface.is_none() && ink.positions.is_empty());
        Ok(())
    }

    #[test]
    fn notices_expire_and_labels_can_be_erased() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        let notice = |n: u64| {
            json!({"type":"annotations.label","drawing_id":"freefall-action","expires":n,
                "x":36,"y":94,"size":28,"color":"cyan","text":"Saved"})
        };
        let visible = |ink: &Ink| -> Result<bool> { Ok(pixels(ink)?.iter().any(|&p| p != 0)) };
        ink.apply(&notice(1))?;
        ink.apply(&notice(2))?;
        // An older timer must not remove the notice that replaced it.
        ink.apply(&json!({"type":"annotations.expire","expires":1}))?;
        assert!(visible(&ink)?);
        ink.apply(&json!({"type":"annotations.expire","expires":2}))?;
        assert!(!visible(&ink)?);

        ink.apply(&notice(3))?;
        ink.apply(&json!({"type":"computer.ink","tool":"eraser","size":20,"points":["400,400","500,400"]}))?;
        assert!(visible(&ink)?);
        ink.apply(
            &json!({"type":"computer.ink","tool":"eraser","size":20,"points":["20,108","90,108"]}),
        )?;
        assert!(!visible(&ink)?);
        Ok(())
    }

    #[test]
    fn replies_and_strokes_expire_separately() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        let mut stroke = outline();
        stroke["expires"] = json!(1);
        ink.apply(&stroke)?;
        let only_stroke = pixels(&ink)?;
        ink.apply(
            &json!({"type":"computer.ink","tool":"text1","size":26,"expires":2,
            "points":["20,20"],"text":"Yellow"}),
        )?;
        assert_ne!(pixels(&ink)?, only_stroke);
        ink.apply(&json!({"type":"annotations.expire","expires":2}))?;
        assert_eq!(pixels(&ink)?, only_stroke);
        ink.apply(&json!({"type":"annotations.expire","expires":1}))?;
        assert!(pixels(&ink)?.iter().all(|&p| p == 0));
        // A relative point still continues from the expired stroke.
        ink.apply(&json!({"type":"computer.ink","tool":"pen","points":["+5,+2"]}))?;
        Ok(())
    }

    #[test]
    fn a_status_covers_a_reply_until_it_is_gone() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        ink.apply(&json!({"type":"annotations.reply","text":"Yellow","expires":1}))?;
        let drawings = ink.revision;
        ink.set_status("Safety check…".into(), Tone::Warning, json!(2));
        assert_eq!(ink.message(), Some(("Safety check…", Tone::Warning)));
        ink.apply(&json!({"type":"annotations.expire","expires":2}))?;
        assert_eq!(ink.message(), Some(("Yellow", Tone::Info)));
        assert!(pixels(&ink)?.iter().any(|&p| p != 0));
        ink.messages_elsewhere = true;
        assert!(pixels(&ink)?.iter().all(|&p| p == 0));
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert_eq!(ink.message(), None);
        assert!(ink.revision > drawings);
        Ok(())
    }

    #[test]
    fn reply_wraps_at_the_bottom_right_corner() -> Result<()> {
        let mut ink = Ink::new(340, 205);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":["324,190"],"text":"A blue planet with an ocean beneath a sheet of ice."}))?;
        let image = pixels(&ink)?;
        let rows: Vec<_> = image
            .chunks(340)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|p| p & 0xff > 150 && (p >> 8) & 0xff > 150))
            .map(|(y, _)| y)
            .collect();
        assert!(
            rows.len() > 45 && rows.last().unwrap() - rows[0] > 60 && *rows.last().unwrap() < 204
        );
        Ok(())
    }

    #[test]
    fn legacy_shape_geometry_and_replacement() -> Result<()> {
        assert_eq!(Color::parse("#336699cc"), Color(0.2, 0.4, 0.6, 0.8));
        assert_eq!(
            rectangle(&json!({"origin":[15,25],"size":[80,40]}))?,
            (15.0, 25.0, 80.0, 40.0)
        );
        assert_eq!(
            rectangle(&json!({"origin":{"x":10,"y":20},"size":{"width":100,"height":50}}))?,
            (10.0, 20.0, 100.0, 50.0)
        );
        assert_eq!(
            rectangle(&json!({"from":{"x":{"absolute":200},"y":100},"to":[50,40]}))?,
            (50.0, 40.0, 150.0, 60.0)
        );
        let mut ink = Ink::new(320, 180);
        for x in [5, 55] {
            ink.apply(&json!({"type":"box","x":x,"y":20,"style":{"stroke":"red","width":6},"drawing_id":"d1"}))?;
        }
        let image = pixels(&ink)?;
        assert_eq!(image[40 * 320 + 5], 0);
        assert!((image[40 * 320 + 55] >> 16) & 255 > 200);
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.shapes.is_empty());
        Ok(())
    }
}
