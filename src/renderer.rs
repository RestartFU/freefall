//! Keep rendering and platform overlay handles on one dedicated thread.
//! Each command is acknowledged after it has been applied to the sandbox or committed.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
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
    ink::{Tone, is_drawing},
    overlay::OutputTarget,
    protocol::Screen,
    sandbox::Sandbox,
};

/// Drawings on the desktop go away by themselves. Longer text stays a little longer.
fn lifetime(cmd: &Value) -> Duration {
    let chars = cmd["text"].as_str().map_or(0, |t| t.chars().count()) as u64;
    Duration::from_millis((5_000 + 60 * chars).min(12_000))
}

pub(crate) enum Request {
    Apply(Value, oneshot::Sender<Result<u8>>),
    Status(String, Tone, oneshot::Sender<Result<()>>),
    Reset(oneshot::Sender<Result<()>>),
    Frame(oneshot::Sender<Result<Vec<u8>>>),
}

#[derive(Clone)]
pub struct Renderer {
    requests: mpsc::Sender<Request>,
    /// The sandbox keeps its ink, since the model works on that picture.
    fades: bool,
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
                        Request::Status(text, tone, reply) => {
                            sandbox.ink.set_status(text, tone);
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
            fades: false,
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
            fades: true,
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
            fades: true,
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
            fades: true,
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
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let kind = cmd["type"].as_str().unwrap_or_default();
        if !self.fades || !is_drawing(kind) || kind.ends_with("clear") {
            return self
                .request(|reply| Request::Apply(cmd.clone(), reply))
                .await;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut tagged = cmd.clone();
        tagged["expires"] = json!(id);
        let result = self.request(|reply| Request::Apply(tagged, reply)).await?;
        // A weak handle lets the overlay close as soon as its session ends.
        let requests = self.requests.downgrade();
        let lifetime = lifetime(cmd);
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
        Ok(result)
    }

    /// Shows a short local message near the top left.
    pub async fn notice(&self, text: &str, color: &str) -> Result<()> {
        self.apply(&json!({
            "type":"annotations.label", "drawing_id":"freefall-action",
            "x":36, "y":94, "size":28, "color":color, "text":text
        }))
        .await
        .map(|_| ())
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        self.request(|reply| Request::Status(text.to_owned(), tone, reply))
            .await
    }

    pub async fn frame(&self) -> Result<Vec<u8>> {
        self.request(Request::Frame).await
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}
