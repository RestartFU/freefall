//! Keep rendering and platform overlay handles on one dedicated thread.
//! Each command is acknowledged after it has been applied to the sandbox or committed.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
#[cfg(any(target_os = "linux", windows))]
use tokio::runtime::Handle;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    ink::{Point, Tone, is_drawing, point},
    overlay::OutputTarget,
    protocol::Screen,
    sandbox::Sandbox,
};

/// Drawings on the desktop go away by themselves. Longer text stays longer.
fn lifetime(text: &str) -> Duration {
    let chars = text.chars().count() as u64;
    Duration::from_millis((5_000 + 60 * chars).min(20_000))
}

const STATUS_LIFETIME: Duration = Duration::from_secs(12);

/// Marks one drawing or message, so a timer removes only what it belongs to.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) enum Request {
    Apply(Value, oneshot::Sender<Result<u8>>),
    Status(String, Tone, u64, oneshot::Sender<Result<()>>),
    /// Loudness from 0 to 1 while the user speaks, negative when they stop.
    Voice(f64),
    Reset(oneshot::Sender<Result<()>>),
    Frame(oneshot::Sender<Result<Vec<u8>>>),
}

#[derive(Clone)]
pub struct Renderer {
    requests: mpsc::Sender<Request>,
    /// On a desktop, drawings fade and replies go to one panel. The sandbox keeps its ink
    /// in place, since the model works on that picture.
    desktop: bool,
    replies: Arc<Mutex<Replies>>,
}

/// Longest text that still counts as a label for something next to it.
const LABEL_CHARS: usize = 48;
/// Labels point at things, so they stay small. In video pixels.
const LABEL_SIZE: f64 = 9.5;
/// How far a label may be from the drawing it belongs to, in video pixels.
const LABEL_REACH: f64 = 90.0;
const LABEL_DELAY: Duration = Duration::from_secs(10);
/// Skydive often sends one answer as several lines.
const SAME_REPLY: Duration = Duration::from_secs(3);
const REPLY_LINES: usize = 8;

#[derive(Default)]
struct Replies {
    text: String,
    last: Option<Instant>,
    /// Where each tool stopped, to resolve relative points.
    positions: HashMap<String, Point>,
    /// Corners of the latest strokes and when they were drawn.
    strokes: Vec<(Point, Point, Instant)>,
}

impl Replies {
    fn stroke(&mut self, tool: &str, points: &Value, now: Instant) {
        let (mut low, mut high) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
        for value in points.as_array().into_iter().flatten() {
            let Ok((x, y)) = point(value, self.positions.get(tool).copied()) else {
                return;
            };
            self.positions.insert(tool.to_owned(), (x, y));
            low = (low.0.min(x), low.1.min(y));
            high = (high.0.max(x), high.1.max(y));
        }
        self.strokes
            .retain(|(_, _, at)| now.duration_since(*at) < LABEL_DELAY);
        self.strokes.push((low, high, now));
    }

    /// The panel text if this command is a message to the user. Short text right next to
    /// a fresh drawing is a label for it and stays where it is.
    fn accept(&mut self, cmd: &Value, now: Instant) -> Option<String> {
        let kind = cmd["type"].as_str()?.rsplit('.').next()?;
        let local = cmd["drawing_id"] == "freefall-action";
        let tool = cmd["tool"].as_str().unwrap_or(kind);
        if !local && tool != "text1" {
            if tool.starts_with("pen") {
                self.stroke(tool, &cmd["points"], now);
            }
            return None;
        }
        let text = cmd["text"].as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        let at = point(&cmd["points"][0], self.positions.get(tool).copied()).ok();
        if let Some(at) = at {
            self.positions.insert(tool.to_owned(), at);
        }
        let labels = at.is_some_and(|(x, y)| {
            self.strokes.iter().any(|(low, high, drawn)| {
                now.duration_since(*drawn) < LABEL_DELAY
                    && (low.0 - LABEL_REACH..=high.0 + LABEL_REACH).contains(&x)
                    && (low.1 - LABEL_REACH..=high.1 + LABEL_REACH).contains(&y)
            })
        });
        if !local && labels && text.chars().count() <= LABEL_CHARS {
            return None;
        }
        let recent = self
            .last
            .is_some_and(|last| now.duration_since(last) < SAME_REPLY);
        if !recent || local || self.text.lines().count() >= REPLY_LINES {
            self.text.clear();
        }
        if !self.text.is_empty() {
            // Continue a sentence that was cut to fit a line.
            let continues = text.starts_with(char::is_lowercase)
                && !self.text.ends_with(['.', '!', '?', ':', ';']);
            self.text.push(if continues { ' ' } else { '\n' });
        }
        self.text.push_str(text);
        self.last = Some(now);
        Some(self.text.clone())
    }
}

impl Renderer {
    pub fn sandbox(demo: bool) -> Result<Self> {
        let (send, mut requests) = mpsc::channel(8);
        thread::Builder::new()
            .name("sandbox".into())
            .spawn(move || {
                let mut sandbox = Sandbox::new(demo);
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, reply) => {
                            let _ = reply.send(sandbox.execute(&cmd));
                        }
                        Request::Frame(reply) => {
                            let _ = reply.send(sandbox.frame());
                        }
                        Request::Voice(_) => {}
                        Request::Status(text, tone, id, reply) => {
                            sandbox.ink.set_status(text, tone, id.into());
                            let _ = reply.send(Ok(()));
                        }
                        Request::Reset(reply) => {
                            sandbox = Sandbox::new(demo);
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            })?;
        Ok(Self {
            requests: send,
            desktop: false,
            replies: Arc::default(),
        })
    }

    #[cfg(target_os = "linux")]
    pub async fn wayland(screen: Screen, target: Option<OutputTarget>) -> Result<Self> {
        let (send, requests) = mpsc::channel(8);
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(
                move || match crate::overlay::Overlay::open(screen, target.as_ref()) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Overlay startup timed out")???;
        Ok(Self {
            requests: send,
            desktop: true,
            replies: Arc::default(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn wayland(_screen: Screen, _target: Option<OutputTarget>) -> Result<Self> {
        bail!("Wayland overlay is only supported on Linux")
    }

    #[cfg(target_os = "linux")]
    pub async fn gnome_dbus(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let (send, requests) = mpsc::channel(8);
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("gnome-overlay".into())
            .spawn(move || {
                match runtime.block_on(crate::gnome_overlay::GnomeOverlay::open(screen, rect)) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("GNOME overlay startup timed out")???;
        Ok(Self {
            requests: send,
            desktop: true,
            replies: Arc::default(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn gnome_dbus(_screen: Screen, _rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        bail!("GNOME overlay is only supported on Linux")
    }

    #[cfg(windows)]
    pub async fn windows(
        screen: Screen,
        offset: (i32, i32),
        dimensions: (u32, u32),
    ) -> Result<Self> {
        let (send, requests) = mpsc::channel(8);
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(
                move || match crate::overlay::WinOverlay::open(screen, offset, dimensions) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = overlay.run(&runtime, requests)
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Windows overlay startup timed out")???;
        Ok(Self {
            requests: send,
            desktop: true,
            replies: Arc::default(),
        })
    }

    #[cfg(not(windows))]
    pub async fn windows(
        _screen: Screen,
        _offset: (i32, i32),
        _dimensions: (u32, u32),
    ) -> Result<Self> {
        bail!("Windows overlay is only supported on Windows")
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        timeout(Duration::from_secs(3), async {
            let (reply, wait) = oneshot::channel();
            if self.requests.send(message(reply)).await.is_err() {
                bail!("Renderer unavailable");
            }
            wait.await.context("Renderer closed")?
        })
        .await
        .context("Renderer timed out")?
    }

    pub async fn apply(&self, cmd: &Value) -> Result<u8> {
        let kind = cmd["type"].as_str().unwrap_or_default();
        if !self.desktop || !is_drawing(kind) || kind.ends_with("clear") {
            *self.replies.lock().unwrap() = Replies::default();
            return self
                .request(|reply| Request::Apply(cmd.clone(), reply))
                .await;
        }
        let mut cmd = cmd.clone();
        let reply = self.replies.lock().unwrap().accept(&cmd, Instant::now());
        if let Some(text) = reply {
            let warning = matches!(cmd["color"].as_str(), Some("orange" | "red"));
            cmd = json!({"type":"annotations.reply", "text":text, "points":cmd["points"],
                "tone":if warning { "warning" } else { "info" }});
        } else if cmd["text"].is_string() {
            cmd["size"] = LABEL_SIZE.into();
        }
        let id = next_id();
        cmd["expires"] = json!(id);
        let lifetime = lifetime(cmd["text"].as_str().unwrap_or_default());
        let result = self.request(|reply| Request::Apply(cmd, reply)).await?;
        self.expire(id, lifetime);
        Ok(result)
    }

    /// Removes whatever carries this ID after a while.
    fn expire(&self, id: u64, lifetime: Duration) {
        // A weak handle lets the overlay close as soon as its session ends.
        let requests = self.requests.downgrade();
        tokio::spawn(async move {
            tokio::time::sleep(lifetime).await;
            if let Some(requests) = requests.upgrade() {
                let (reply, wait) = oneshot::channel();
                let expire = json!({"type":"annotations.expire", "expires":id});
                if requests.send(Request::Apply(expire, reply)).await.is_ok() {
                    let _ = wait.await;
                }
            }
        });
    }

    /// Passes on how loud the user is. Dropped when the overlay is busy.
    pub fn voice(&self, level: f64) {
        let _ = self.requests.try_send(Request::Voice(level));
    }

    /// Shows a short local message at the top of the screen.
    pub async fn notice(&self, text: &str, color: &str) -> Result<()> {
        self.apply(&json!({
            "type":"annotations.label", "drawing_id":"freefall-action",
            "x":36, "y":94, "size":28, "color":color, "text":text
        }))
        .await
        .map(|_| ())
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        let id = next_id();
        self.request(|reply| Request::Status(text.to_owned(), tone, id, reply))
            .await?;
        if self.desktop && !text.trim().is_empty() {
            self.expire(id, STATUS_LIFETIME);
        }
        Ok(())
    }

    pub async fn frame(&self) -> Result<Vec<u8>> {
        self.request(Request::Frame).await
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_go_to_the_panel_and_labels_stay_in_place() {
        let text = |at: &str, text: &str| json!({"type":"computer.ink","tool":"text1","points":[at],"text":text});
        let start = Instant::now();
        let later = |s| start + Duration::from_secs(s);
        let mut replies = Replies::default();
        let pen = json!({"type":"computer.ink","tool":"pen","points":["300,100","+80,+60"]});
        assert_eq!(replies.accept(&pen, start), None);
        assert_eq!(replies.accept(&text("300,200", "Click here"), start), None);
        assert_eq!(replies.accept(&text("+0,+30", "then here"), start), None);

        let mut show = |cmd: Value, at| replies.accept(&cmd, at).unwrap_or_default();
        assert_eq!(
            show(text("0,0", "Its latest update says"), start),
            "Its latest update says"
        );
        assert_eq!(
            show(text("+0,+30", "the check is pending."), later(1)),
            "Its latest update says the check is pending."
        );
        assert_eq!(
            show(text("0,60", "Nothing was merged."), later(2)),
            "Its latest update says the check is pending.\nNothing was merged."
        );
        // Nothing was drawn there, so this is an answer wherever it was put.
        assert_eq!(show(text("900,600", "Yellow"), later(12)), "Yellow");
        // A new answer replaces the old one, also when it was placed somewhere else.
        let long = "The working tree is clean. All 48 comparisons passed.";
        assert_eq!(show(text("300,200", long), later(20)), long);
    }
}
