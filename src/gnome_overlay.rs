//! GNOME Shell D-Bus click-through overlay client and extension installer.
//!
//! GNOME Mutter does not implement `zwlr_layer_shell_v1`. When the optional
//! `freefall-overlay@freefall.local` GNOME Shell extension is enabled, this
//! module renders `Ink` via `tiny-skia` to a private PNG in `$XDG_RUNTIME_DIR`
//! and asks the extension to composite it onto a non-reactive `St.DrawingArea`
//! in `Main.uiGroup`.
use std::{env, path::PathBuf};
#[cfg(any(target_os = "linux", test))]
use std::{fs, path::Path};

use anyhow::{Context as _, Result};

#[cfg(target_os = "linux")]
use anyhow::{anyhow, ensure};
#[cfg(target_os = "linux")]
use ashpd::zbus::Connection;
#[cfg(target_os = "linux")]
use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
#[cfg(target_os = "linux")]
use std::{os::unix::fs::OpenOptionsExt, time::Duration};
#[cfg(target_os = "linux")]
use tiny_skia::Pixmap;
#[cfg(target_os = "linux")]
use tokio::{sync::mpsc, time::timeout};

#[cfg(target_os = "linux")]
use crate::{
    ink::{Ink, Tone},
    options::executable,
    protocol::Screen,
    renderer::Request,
};

pub const EXTENSION_UUID: &str = "freefall-overlay@freefall.local";
#[cfg(target_os = "linux")]
const DBUS_DEST: &str = "org.gnome.Shell";
#[cfg(target_os = "linux")]
const DBUS_PATH: &str = "/org/freefall/Overlay";
#[cfg(target_os = "linux")]
const DBUS_IFACE: &str = "org.freefall.Overlay";

#[cfg(any(target_os = "linux", test))]
const EXTENSION_METADATA: &str = include_str!("../contrib/gnome-extension/metadata.json");
#[cfg(any(target_os = "linux", test))]
const EXTENSION_JS: &str = include_str!("../contrib/gnome-extension/extension.js");
#[cfg(any(target_os = "linux", test))]
const OVERLAY_JS: &str = include_str!("../contrib/gnome-extension/overlay.js");
/// First version with the animated panel. It also reloads without a new login.
#[cfg(target_os = "linux")]
const PANEL_VERSION: u32 = 2;

#[cfg(target_os = "linux")]
pub async fn extension_version() -> Result<u32> {
    timeout(Duration::from_millis(1500), async {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay extension not active ({e})"))?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        Ok(version)
    })
    .await
    .context("GNOME overlay extension probe timed out")?
}

fn extension_base_dir() -> Result<PathBuf> {
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("Could not determine XDG_DATA_HOME or HOME")?;
    Ok(data.join("gnome-shell/extensions"))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn install_extension_into(extensions_dir: &Path) -> Result<PathBuf> {
    let target = extensions_dir.join(EXTENSION_UUID);
    fs::create_dir_all(&target).with_context(|| format!("Creating {}", target.display()))?;
    fs::write(target.join("metadata.json"), EXTENSION_METADATA)?;
    fs::write(target.join("extension.js"), EXTENSION_JS)?;
    // GNOME Shell caches modules by name, so every version needs its own.
    let digest = OVERLAY_JS
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let name = format!("overlay-{digest:016x}.js");
    for entry in fs::read_dir(&target)?.flatten() {
        let old = entry.file_name();
        if old
            .to_str()
            .is_some_and(|n| n.starts_with("overlay-") && n != name)
        {
            fs::remove_file(entry.path())?;
        }
    }
    fs::write(target.join(&name), OVERLAY_JS)?;
    fs::write(target.join("current"), &name)?;
    Ok(target)
}

#[cfg(target_os = "linux")]
pub async fn install_extension() -> Result<()> {
    let base = extension_base_dir()?;
    let target = install_extension_into(&base)?;
    println!("Installed GNOME Shell extension to {}", target.display());
    if executable("gnome-extensions").is_some() {
        // A running loader picks up the new overlay when it is turned off and on.
        let reload = extension_version().await.is_ok_and(|v| v >= PANEL_VERSION);
        if reload {
            let _ = tokio::process::Command::new("gnome-extensions")
                .args(["disable", EXTENSION_UUID])
                .status()
                .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let status = tokio::process::Command::new("gnome-extensions")
            .args(["enable", EXTENSION_UUID])
            .status()
            .await;
        match status {
            Ok(s) if s.success() => {
                println!("Enabled {EXTENSION_UUID}.");
                println!(
                    "If GNOME Shell has not loaded it yet, log out and back in, then verify with `freefall --probe`."
                );
                return Ok(());
            }
            _ => {}
        }
    }
    println!(
        "Log out and back in so GNOME Shell discovers the extension, then run:\n  gnome-extensions enable {EXTENSION_UUID}"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn install_extension() -> Result<()> {
    let _ = extension_base_dir;
    anyhow::bail!("--install-gnome-extension is only supported on Linux")
}

#[cfg(any(target_os = "linux", test))]
fn premul_rgba_to_straight_rgba(premul: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(premul.len());
    for px in premul.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            rgba.extend_from_slice(px);
        } else {
            let unpremul =
                |c: u8| ((u16::from(c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8;
            rgba.extend_from_slice(&[unpremul(px[0]), unpremul(px[1]), unpremul(px[2]), a]);
        }
    }
    rgba
}

#[cfg(target_os = "linux")]
pub struct GnomeOverlay {
    conn: Connection,
    ink: Ink,
    width: u32,
    height: u32,
    png_path: PathBuf,
    tmp_path: PathBuf,
    /// The extension draws messages itself.
    panel: bool,
    shown: Option<(String, Tone)>,
    drawn: u64,
}

#[cfg(target_os = "linux")]
impl GnomeOverlay {
    pub async fn open(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = timeout(
            Duration::from_millis(1500),
            conn.call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &()),
        )
        .await
        .context("GNOME overlay extension timed out")?
        .map_err(|e| {
            anyhow!(
                "GNOME overlay extension not active ({e}). Run `freefall --install-gnome-extension` for click-through ink on GNOME Wayland"
            )
        })?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        ensure!(version >= 1, "Unsupported GNOME overlay extension version");

        let (x, y, w, h) = rect.unwrap_or((0, 0, 0, 0));
        conn.call_method(
            Some(DBUS_DEST),
            DBUS_PATH,
            Some(DBUS_IFACE),
            "SetMonitor",
            &(x, y, w as i32, h as i32),
        )
        .await
        .map_err(|e| anyhow!("GNOME overlay SetMonitor failed: {e}"))?;

        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let pid = std::process::id();
        let png_path = runtime_dir.join(format!("freefall-overlay-{pid}.png"));
        let tmp_path = runtime_dir.join(format!("freefall-overlay-{pid}.tmp.png"));

        let (render_w, render_h) = if w > 0 && h > 0 {
            (w, h)
        } else {
            (screen.width, screen.height)
        };
        let panel = version >= PANEL_VERSION;
        if !panel {
            eprintln!(
                "[OVERLAY] Run `freefall --install-gnome-extension` and log in again for the animated panel"
            );
        }
        let mut ink = Ink::new(screen.width, screen.height);
        ink.messages_elsewhere = panel;
        let overlay = Self {
            conn,
            ink,
            panel,
            shown: None,
            drawn: 0,
            width: render_w.clamp(1, 8192),
            height: render_h.clamp(1, 8192),
            png_path,
            tmp_path,
        };
        overlay.clear_remote().await?;
        Ok(overlay)
    }

    async fn clear_remote(&self) -> Result<()> {
        let _ = fs::remove_file(&self.png_path);
        let _ = fs::remove_file(&self.tmp_path);
        self.conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Clear", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay Clear failed: {e}"))?;
        Ok(())
    }

    async fn call(
        &self,
        method: &str,
        body: &(impl serde::Serialize + ashpd::zbus::zvariant::Type),
    ) -> Result<()> {
        self.conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), method, body)
            .await
            .map_err(|e| anyhow!("GNOME overlay {method} failed: {e}"))?;
        Ok(())
    }

    /// Sends what changed: the message to the panel, and drawings as a picture.
    async fn update(&mut self) -> Result<()> {
        if !self.panel {
            return self.redraw().await;
        }
        let message = self
            .ink
            .message()
            .map(|(text, tone)| (text.to_owned(), tone));
        if message != self.shown {
            let (text, tone) = message
                .as_ref()
                .map_or(("", Tone::Info), |(text, tone)| (text.as_str(), *tone));
            let tone = match tone {
                Tone::Info => "info",
                Tone::Warning => "warning",
                Tone::Error => "error",
            };
            self.call("ShowPanel", &(text, tone)).await?;
            self.shown = message;
        }
        if self.ink.revision != self.drawn {
            self.redraw().await?;
            self.drawn = self.ink.revision;
        }
        Ok(())
    }

    async fn redraw(&self) -> Result<()> {
        let mut pixmap =
            Pixmap::new(self.width, self.height).context("Failed to allocate overlay buffer")?;
        self.ink
            .paint(&mut pixmap, self.width as i32, self.height as i32)?;
        let rgba = premul_rgba_to_straight_rgba(pixmap.data());
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.tmp_path)?;
            PngEncoder::new(&mut file).write_image(
                &rgba,
                self.width,
                self.height,
                ColorType::Rgba8.into(),
            )?;
        }
        fs::rename(&self.tmp_path, &self.png_path)?;
        let path_str = self
            .png_path
            .to_str()
            .context("Overlay PNG path is not valid UTF-8")?;
        self.conn
            .call_method(
                Some(DBUS_DEST),
                DBUS_PATH,
                Some(DBUS_IFACE),
                "SetPng",
                &(path_str,),
            )
            .await
            .map_err(|e| anyhow!("GNOME overlay SetPng failed: {e}"))?;
        Ok(())
    }

    pub(crate) async fn run(mut self, mut requests: mpsc::Receiver<Request>) -> Result<()> {
        while let Some(request) = requests.recv().await {
            match request {
                Request::Apply(cmd, reply) => {
                    let res = match self.ink.apply(&cmd) {
                        Ok(()) => self.update().await.map(|()| 0),
                        Err(e) => Err(e),
                    };
                    let _ = reply.send(res);
                }
                Request::Voice(level) => {
                    if self.panel {
                        // Only decoration, so a failure must not end the session.
                        let _ = self.call("Voice", &(level,)).await;
                    }
                }
                Request::Status(text, tone, id, reply) => {
                    self.ink.set_status(text, tone, id.into());
                    let _ = reply.send(self.update().await);
                }
                Request::Reset(reply) => {
                    self.ink.reset();
                    self.shown = None;
                    self.drawn = self.ink.revision;
                    let _ = reply.send(self.clear_remote().await);
                }
                Request::Frame(reply) => {
                    let _ = reply.send(Err(anyhow!("Use PipeWire portal for GNOME capture")));
                }
            }
        }
        let _ = self.clear_remote().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_extension_installer_writes_valid_metadata_and_esm_script() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let installed = install_extension_into(dir.path())?;
        assert_eq!(installed, dir.path().join(EXTENSION_UUID));

        let meta_raw = fs::read_to_string(installed.join("metadata.json"))?;
        let meta: serde_json::Value = serde_json::from_str(&meta_raw)?;
        assert_eq!(meta["uuid"], EXTENSION_UUID);
        let versions = meta["shell-version"].as_array().context("shell-version")?;
        assert!(versions.iter().any(|v| v == "46"));
        assert!(versions.iter().any(|v| v == "48"));

        let js = fs::read_to_string(installed.join("extension.js"))?;
        assert!(js.contains("export default class"));
        fs::write(installed.join("overlay-old.js"), "")?;
        install_extension_into(dir.path())?;
        let name = fs::read_to_string(installed.join("current"))?;
        let overlay = fs::read_to_string(installed.join(&name))?;
        assert!(overlay.contains("export class Overlay"));
        assert!(overlay.contains("reactive: false"));
        assert!(!installed.join("overlay-old.js").exists());
        Ok(())
    }

    #[test]
    fn premultiplied_rgba_unpremultiplies_to_straight_rgba() {
        // Transparent, opaque (R=30, G=20, B=10, A=255), half-alpha cyan (R=0, G=128, B=128, A=128)
        let premul = [0, 0, 0, 0, 30, 20, 10, 255, 0, 128, 128, 128];
        let rgba = premul_rgba_to_straight_rgba(&premul);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[30, 20, 10, 255]);
        assert_eq!(&rgba[8..12], &[0, 255, 255, 128]);
    }
}
