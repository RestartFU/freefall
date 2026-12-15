//! Unified XDG Desktop Portal backend for GNOME and KDE Plasma Wayland sessions.
//!
//! Uses `org.freedesktop.portal.ScreenCast` + PipeWire for continuous capture,
//! combined with `org.freedesktop.portal.RemoteDesktop` + `libei` (`reis`)
//! (with D-Bus `Notify*` fallback) for input.
use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    env, fs,
    io::{Cursor as IoCursor, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{
        Axis as PortalAxis, ConnectToEISOptions, DeviceType, KeyState as PortalKeyState,
        RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        Stream as PortalStream,
    },
};
use image::RgbaImage;
use pipewire::{
    channel as pw_channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{self, Pod, serialize::PodSerializer},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc, StreamState},
};
use reis::{
    PendingRequestResult, ei,
    enumflags2::BitFlags,
    event::{
        Connection as EiConnection, Device as EiDevice, DeviceCapability, EiEvent,
        EiEventConverter, Region as ReisRegion,
    },
    handshake::EiHandshaker,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::timeout,
};
use xkbcommon::xkb;

use super::{
    capture::{Dimensions, encode_rgba, scale_screen},
    keys,
};
use crate::{cursor::Cursor, protocol::Screen};

const REMOTE_DESKTOP_TOKEN_FILE: &str = "portal-remote-desktop.token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelFormat {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
    Rgb,
}

impl PixelFormat {
    fn from_spa(format: VideoFormat) -> Option<Self> {
        match format {
            VideoFormat::RGBA => Some(Self::Rgba),
            VideoFormat::RGBx => Some(Self::Rgbx),
            VideoFormat::BGRA => Some(Self::Bgra),
            VideoFormat::BGRx => Some(Self::Bgrx),
            VideoFormat::RGB => Some(Self::Rgb),
            _ => None,
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba | Self::Rgbx | Self::Bgra | Self::Bgrx => 4,
        }
    }
}

/// Copy a raw PipeWire video buffer respecting chunk offset and row stride into
/// tightly packed `RgbaImage`.
pub(crate) fn copy_video_frame(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
) -> Result<RgbaImage> {
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
        "Invalid PipeWire frame dimensions {width}x{height}"
    );
    let bpp = format.bytes_per_pixel();
    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .context("Row size overflow")?;
    let effective_stride = if stride == 0 { row_bytes } else { stride };
    ensure!(
        effective_stride >= row_bytes,
        "PipeWire stride {effective_stride} smaller than row {row_bytes}"
    );
    let required = effective_stride
        .checked_mul(height as usize - 1)
        .and_then(|v| v.checked_add(row_bytes))
        .context("Buffer size overflow")?;
    ensure!(
        src.len() >= required,
        "Truncated PipeWire buffer: got {} bytes, need {required}",
        src.len()
    );

    let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height as usize {
        let src_row = &src[y * effective_stride..y * effective_stride + row_bytes];
        let dst_row = &mut out[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        match format {
            PixelFormat::Rgba => dst_row.copy_from_slice(src_row),
            PixelFormat::Rgbx => {
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            PixelFormat::Bgra => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            PixelFormat::Bgrx => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            PixelFormat::Rgb => {
                for (s, d) in src_row
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
        }
    }
    RgbaImage::from_raw(width, height, out).context("Failed to assemble RGBA frame")
}

fn state_dir() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("freefall"))
}

pub(crate) fn load_restore_token_from(dir: &std::path::Path, file_name: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(file_name)).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn save_restore_token_to(
    dir: &std::path::Path,
    file_name: &str,
    token: &str,
) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let path = dir.join(file_name);
    let tmp = dir.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(trimmed.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn load_restore_token(file_name: &str) -> Option<String> {
    load_restore_token_from(&state_dir()?, file_name)
}

fn save_restore_token(file_name: &str, token: Option<&str>) {
    let Some(token) = token else { return };
    let Some(dir) = state_dir() else { return };
    if let Err(e) = save_restore_token_to(&dir, file_name, token) {
        eprintln!("[PORTAL] Could not save restore token: {e:#}");
    }
}

fn clear_restore_token(file_name: &str) {
    if let Some(dir) = state_dir() {
        let _ = fs::remove_file(dir.join(file_name));
    }
}

struct SessionCloser {
    session: Mutex<Option<Arc<Session<RemoteDesktop>>>>,
    runtime: Handle,
}

impl Drop for SessionCloser {
    fn drop(&mut self) {
        let Some(session) = self.session.lock().unwrap().take() else {
            return;
        };
        let handle = self.runtime.clone();
        handle.spawn(async move {
            let _ = session.close().await;
        });
    }
}

#[derive(Default)]
struct FrameSlot {
    latest: Option<Arc<RgbaImage>>,
    error: Option<String>,
    closed: bool,
}

struct PipeWireHandle {
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    quit: Mutex<Option<pw_channel::Sender<()>>>,
    _session: Arc<SessionCloser>,
}

impl Drop for PipeWireHandle {
    fn drop(&mut self) {
        if let Some(quit) = self.quit.lock().unwrap().take() {
            let _ = quit.send(());
        }
    }
}

#[derive(Clone)]
pub struct PortalCapture {
    inner: Arc<PipeWireHandle>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
}

impl PortalCapture {
    fn start(pw_fd: OwnedFd, stream: &PortalStream, session: Arc<SessionCloser>) -> Result<Self> {
        let node_id = stream.pipe_wire_node_id();
        let logical_rect = match (stream.position(), stream.size()) {
            (Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Some((x, y, w as u32, h as u32)),
            (None, Some((w, h))) if w > 0 && h > 0 => Some((0, 0, w as u32, h as u32)),
            _ => None,
        };
        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let (quit_tx, quit_rx) = pw_channel::channel::<()>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();
        let slot_thread = slot.clone();

        thread::Builder::new()
            .name("pipewire-capture".into())
            .spawn(move || {
                let result =
                    run_pipewire_loop(pw_fd, node_id, slot_thread.clone(), quit_rx, init_tx);
                let (lock, cv) = &*slot_thread;
                let mut state = lock.lock().unwrap();
                state.closed = true;
                if let Err(e) = result
                    && state.error.is_none()
                {
                    state.error = Some(format!("{e:#}"));
                }
                cv.notify_all();
            })
            .context("Failed to spawn PipeWire capture thread")?;

        init_rx
            .recv_timeout(Duration::from_secs(5))
            .context("Timed out initializing PipeWire capture")??;

        Ok(Self {
            inner: Arc::new(PipeWireHandle {
                slot,
                quit: Mutex::new(Some(quit_tx)),
                _session: session,
            }),
            logical_rect,
        })
    }

    pub async fn wait_first_frame(&self, max_wait: Duration) -> Result<(u32, u32)> {
        let slot = self.inner.slot.clone();
        tokio::task::spawn_blocking(move || {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap();
            let deadline = Instant::now() + max_wait;
            while guard.latest.is_none() && !guard.closed {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (next, res) = cv.wait_timeout(guard, rem).unwrap();
                guard = next;
                if res.timed_out() {
                    break;
                }
            }
            if let Some(frame) = &guard.latest {
                Ok(frame.dimensions())
            } else if let Some(err) = &guard.error {
                bail!("PipeWire capture failed: {err}")
            } else {
                bail!("Timed out waiting for first PipeWire frame")
            }
        })
        .await?
    }

    pub async fn jpeg(&self, screen: Screen, dimensions: Dimensions) -> Result<Vec<u8>> {
        let slot = self.inner.slot.clone();
        tokio::task::spawn_blocking(move || {
            let image = {
                let (lock, cv) = &*slot;
                let mut guard = lock.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                while guard.latest.is_none() && !guard.closed {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (next, res) = cv.wait_timeout(guard, rem).unwrap();
                    guard = next;
                    if res.timed_out() {
                        break;
                    }
                }
                if let Some(err) = &guard.error {
                    bail!("PipeWire capture error: {err}");
                }
                if guard.closed && guard.latest.is_none() {
                    bail!("PipeWire capture stream closed");
                }
                guard
                    .latest
                    .as_ref()
                    .context("No PipeWire frame received yet")?
                    .as_ref()
                    .clone()
            };
            encode_rgba(image, screen, Some(dimensions))
        })
        .await?
    }
}

struct PwUserData {
    format: VideoInfoRaw,
    has_format: bool,
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    quit_rx: pw_channel::Receiver<()>,
    init_tx: std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).map_err(|e| anyhow!("PipeWire main loop failed: {e}"))?;
    let context =
        ContextRc::new(&main_loop, None).map_err(|e| anyhow!("PipeWire context failed: {e}"))?;
    let core = context
        .connect_fd_rc(pw_fd, None)
        .map_err(|e| anyhow!("PipeWire connect_fd failed: {e}"))?;

    let stream = StreamRc::new(
        core,
        "freefall-capture",
        properties::properties! {
            *MEDIA_TYPE => "Video",
            *MEDIA_CATEGORY => "Capture",
            *MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| anyhow!("PipeWire stream creation failed: {e}"))?;

    let slot_state = slot.clone();
    let slot_proc = slot.clone();
    let loop_err = main_loop.clone();

    let _listener = stream
        .add_local_listener_with_user_data(PwUserData {
            format: Default::default(),
            has_format: false,
        })
        .state_changed(move |_, _, _, new_state| {
            if let StreamState::Error(msg) = new_state {
                let (lock, cv) = &*slot_state;
                let mut guard = lock.lock().unwrap();
                guard.error = Some(msg.to_owned());
                guard.closed = true;
                cv.notify_all();
                loop_err.quit();
            }
        })
        .param_changed(|_, user_data, id, param| {
            let Some(param) = param else { return };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            if user_data.format.parse(param).is_ok() {
                user_data.has_format = true;
            }
        })
        .process(move |stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !user_data.has_format {
                return;
            }
            let Some(pixel_format) = PixelFormat::from_spa(user_data.format.format()) else {
                return;
            };
            let size = user_data.format.size();
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let chunk = datas[0].chunk();
            let offset = chunk.offset() as usize;
            let chunk_size = chunk.size() as usize;
            let stride = chunk.stride().max(0) as usize;
            let Some(raw) = datas[0].data() else {
                return;
            };
            if chunk_size == 0 || offset.saturating_add(chunk_size) > raw.len() {
                return;
            }
            let slice = &raw[offset..offset + chunk_size];
            if let Ok(image) =
                copy_video_frame(slice, size.width, size.height, stride, pixel_format)
            {
                let (lock, cv) = &*slot_proc;
                let mut guard = lock.lock().unwrap();
                guard.latest = Some(Arc::new(image));
                cv.notify_all();
            }
        })
        .register()
        .map_err(|e| anyhow!("PipeWire listener register failed: {e}"))?;

    let obj = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
            VideoFormat::RGB,
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 120, denom: 1 }
        ),
    );
    let pod_bytes = PodSerializer::serialize(IoCursor::new(Vec::new()), &pod::Value::Object(obj))
        .map_err(|e| anyhow!("PipeWire pod serialization failed: {e:?}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&pod_bytes).context("Invalid PipeWire format pod")?];

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| anyhow!("PipeWire stream connect failed: {e}"))?;

    let loop_quit = main_loop.clone();
    let _quit_attach = quit_rx.attach(main_loop.loop_(), move |_| {
        loop_quit.quit();
    });

    let _ = init_tx.send(Ok(()));
    main_loop.run();
    Ok(())
}

// ============================================================================
// Portal Input: EIS (libei / reis) with RemoteDesktop D-Bus fallback
// ============================================================================

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EiRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub mapping_id: Option<String>,
}

impl From<&ReisRegion> for EiRegion {
    fn from(r: &ReisRegion) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            mapping_id: r.mapping_id.clone(),
        }
    }
}

pub(crate) fn select_ei_region<'a>(
    regions: &'a [EiRegion],
    mapping_id: Option<&str>,
    logical_rect: Option<(i32, i32, u32, u32)>,
) -> Option<&'a EiRegion> {
    if let Some(id) = mapping_id
        && let Some(found) = regions.iter().find(|r| r.mapping_id.as_deref() == Some(id))
    {
        return Some(found);
    }
    if let Some((x, y, w, h)) = logical_rect
        && x >= 0
        && y >= 0
        && let Some(found) = regions
            .iter()
            .find(|r| r.x == x as u32 && r.y == y as u32 && r.width == w && r.height == h)
    {
        return Some(found);
    }
    regions.first()
}

pub(crate) fn map_cursor_to_region(
    cursor: Cursor,
    screen: Screen,
    region: &EiRegion,
) -> (f32, f32) {
    let sw = f64::from(screen.width.max(1));
    let sh = f64::from(screen.height.max(1));
    let rw = f64::from(region.width.max(1));
    let rh = f64::from(region.height.max(1));
    let local_x = (((f64::from(cursor.x) + 0.5) / sw) * rw).clamp(0.0, (rw - 1.0).max(0.0));
    let local_y = (((f64::from(cursor.y) + 0.5) / sh) * rh).clamp(0.0, (rh - 1.0).max(0.0));
    (
        region.x as f32 + local_x as f32,
        region.y as f32 + local_y as f32,
    )
}

pub(crate) fn map_cursor_to_logical(
    cursor: Cursor,
    screen: Screen,
    logical_size: (u32, u32),
) -> (f64, f64) {
    let sw = f64::from(screen.width.max(1));
    let sh = f64::from(screen.height.max(1));
    let lw = f64::from(logical_size.0.max(1));
    let lh = f64::from(logical_size.1.max(1));
    (
        (((f64::from(cursor.x) + 0.5) / sw) * lw).clamp(0.0, (lw - 1.0).max(0.0)),
        (((f64::from(cursor.y) + 0.5) / sh) * lh).clamp(0.0, (lh - 1.0).max(0.0)),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyStroke {
    pub evdev_code: u32,
    pub shift: bool,
    pub altgr: bool,
}

pub(crate) struct KeymapLookup {
    shift_evdev: u32,
    altgr_evdev: Option<u32>,
    chars: HashMap<u32, KeyStroke>,
}

impl KeymapLookup {
    pub(crate) fn from_xkb_string(source: &str) -> Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            source.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("Failed to compile EIS XKB keymap")?;
        Ok(Self::from_keymap(&keymap))
    }

    fn from_keymap(keymap: &xkb::Keymap) -> Self {
        let min = keymap.min_keycode().raw();
        let max = keymap.max_keycode().raw();
        let mut shift_evdev = 42u32;
        let mut altgr_evdev = None;
        let mut chars = HashMap::new();

        for raw in min..=max {
            let Some(evdev) = raw.checked_sub(8) else {
                continue;
            };
            let kc = xkb::Keycode::new(raw);
            let syms0 = keymap.key_get_syms_by_level(kc, 0, 0);
            if syms0.contains(&xkb::Keysym::Shift_L) {
                shift_evdev = evdev;
            }
            if syms0.contains(&xkb::Keysym::ISO_Level3_Shift) {
                altgr_evdev = Some(evdev);
            }
        }

        // Prefer lower levels first (unshifted -> Shift -> AltGr -> Shift+AltGr)
        for level in 0..4u32 {
            let shift = (level & 1) != 0;
            let altgr = (level & 2) != 0;
            if altgr && altgr_evdev.is_none() {
                continue;
            }
            for raw in min..=max {
                let Some(evdev) = raw.checked_sub(8) else {
                    continue;
                };
                let kc = xkb::Keycode::new(raw);
                for sym in keymap.key_get_syms_by_level(kc, 0, level) {
                    chars.entry(sym.raw()).or_insert(KeyStroke {
                        evdev_code: evdev,
                        shift,
                        altgr,
                    });
                }
            }
        }

        Self {
            shift_evdev,
            altgr_evdev,
            chars,
        }
    }

    pub(crate) fn lookup_char(&self, ch: char) -> Option<KeyStroke> {
        let sym = xkb::Keysym::from_char(ch);
        if sym == xkb::Keysym::NoSymbol {
            return None;
        }
        self.chars.get(&sym.raw()).copied()
    }
}

fn read_keymap_fd(fd: &OwnedFd, size: u32) -> Result<String> {
    let dup = fd.try_clone()?;
    let mut file = fs::File::from(dup);
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = vec![0u8; size as usize];
    file.read_exact(&mut buf)?;
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).context("EIS keymap is not valid UTF-8")
}

enum EisCommand {
    MoveAbsolute {
        cursor: Cursor,
        screen: Screen,
        reply: oneshot::Sender<Result<()>>,
    },
    Button {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    Scroll {
        dx: i32,
        dy: i32,
        reply: oneshot::Sender<Result<()>>,
    },
    KeyCode {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    PressChord {
        code: u32,
        mods: Vec<u32>,
        reply: oneshot::Sender<Result<()>>,
    },
    TypeText {
        text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<()>>,
    },
}

struct EisDeviceSlot {
    device: EiDevice,
    resumed: bool,
    /// Shared by every slot backed by the same device. Mutter exposes motion, buttons
    /// and scrolling as one device and disconnects clients that start it twice.
    emulating: Rc<Cell<bool>>,
}

impl EisDeviceSlot {
    fn ensure_emulating(
        &mut self,
        conn: &reis::event::Connection,
        sequence: &mut u32,
    ) -> Result<()> {
        ensure!(self.resumed, "EIS device is paused by compositor");
        if !self.emulating.get() {
            *sequence = sequence.wrapping_add(1);
            self.device
                .device()
                .start_emulating(conn.serial(), *sequence);
            self.emulating.set(true);
        }
        Ok(())
    }

    fn stop_if_emulating(&mut self, conn: &reis::event::Connection) {
        if self.emulating.get() {
            self.device.device().stop_emulating(conn.serial());
            self.emulating.set(false);
        }
    }
}

struct EisActor {
    connection: reis::event::Connection,
    epoch: Instant,
    sequence: u32,
    mapping_id: Option<String>,
    logical_rect: Option<(i32, i32, u32, u32)>,
    pointer_abs: Option<EisDeviceSlot>,
    button: Option<EisDeviceSlot>,
    scroll: Option<EisDeviceSlot>,
    keyboard: Option<EisDeviceSlot>,
    keymap: Option<KeymapLookup>,
    held_buttons: BTreeSet<u32>,
    held_keys: BTreeSet<u32>,
}

impl EisActor {
    fn timestamp_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn is_ready(&self) -> bool {
        let pointer_ready = self.pointer_abs.as_ref().is_some_and(|d| d.resumed)
            && self.button.as_ref().is_some_and(|d| d.resumed);
        let keyboard_ready = self.keyboard.as_ref().is_some_and(|d| d.resumed);
        pointer_ready && keyboard_ready
    }

    fn handle_event(&mut self, event: EiEvent) -> Result<bool> {
        match event {
            EiEvent::Disconnected(_) => return Ok(false),
            EiEvent::SeatAdded(added) => {
                added.seat.bind_capabilities(
                    BitFlags::from(DeviceCapability::PointerAbsolute)
                        | DeviceCapability::Button
                        | DeviceCapability::Scroll
                        | DeviceCapability::Keyboard,
                );
                let _ = self.connection.flush();
            }
            EiEvent::DeviceAdded(added) => {
                let dev = added.device;
                let emulating = Rc::new(Cell::new(false));
                if dev.interface::<ei::PointerAbsolute>().is_some() {
                    self.pointer_abs = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                        emulating: emulating.clone(),
                    });
                }
                if dev.interface::<ei::Button>().is_some() {
                    self.button = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                        emulating: emulating.clone(),
                    });
                }
                if dev.interface::<ei::Scroll>().is_some() {
                    self.scroll = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                        emulating: emulating.clone(),
                    });
                }
                if dev.interface::<ei::Keyboard>().is_some() {
                    if let Some(km) = dev.keymap()
                        && let Ok(src) = read_keymap_fd(&km.fd, km.size)
                        && let Ok(lookup) = KeymapLookup::from_xkb_string(&src)
                    {
                        self.keymap = Some(lookup);
                    }
                    self.keyboard = Some(EisDeviceSlot {
                        device: dev,
                        resumed: false,
                        emulating: emulating.clone(),
                    });
                }
            }
            EiEvent::DeviceResumed(resumed) => {
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == resumed.device {
                        slot.resumed = true;
                    }
                }
            }
            EiEvent::DevicePaused(paused) => {
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == paused.device {
                        slot.resumed = false;
                        slot.emulating.set(false);
                    }
                }
            }
            EiEvent::DeviceRemoved(removed) => {
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ] {
                    if slot.as_ref().is_some_and(|s| s.device == removed.device) {
                        *slot = None;
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    }

    fn send_key(&mut self, code: u32, down: bool) -> Result<()> {
        let ts = self.timestamp_us();
        let slot = self
            .keyboard
            .as_mut()
            .context("EIS keyboard device unavailable")?;
        slot.ensure_emulating(&self.connection, &mut self.sequence)?;
        let kb = slot
            .device
            .interface::<ei::Keyboard>()
            .context("EIS keyboard interface missing")?;
        let state = if down {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        kb.key(code, state);
        slot.device.device().frame(self.connection.serial(), ts);
        flush(&self.connection)?;
        if down {
            self.held_keys.insert(code);
        } else {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    fn handle_command(&mut self, cmd: EisCommand) {
        match cmd {
            EisCommand::MoveAbsolute {
                cursor,
                screen,
                reply,
            } => {
                let res = (|| -> Result<()> {
                    let ts = self.timestamp_us();
                    let slot = self
                        .pointer_abs
                        .as_mut()
                        .context("EIS absolute pointer device unavailable")?;
                    slot.ensure_emulating(&self.connection, &mut self.sequence)?;
                    let regions: Vec<EiRegion> =
                        slot.device.regions().iter().map(EiRegion::from).collect();
                    let fallback = self.logical_rect.map(|(x, y, w, h)| EiRegion {
                        x: x.max(0) as u32,
                        y: y.max(0) as u32,
                        width: w,
                        height: h,
                        mapping_id: None,
                    });
                    let region =
                        select_ei_region(&regions, self.mapping_id.as_deref(), self.logical_rect)
                            .or(fallback.as_ref())
                            .context("EIS pointer device reported no coordinate region")?;
                    let (x, y) = map_cursor_to_region(cursor, screen, region);
                    let ptr = slot
                        .device
                        .interface::<ei::PointerAbsolute>()
                        .context("EIS pointer_absolute interface missing")?;
                    ptr.motion_absolute(x, y);
                    slot.device.device().frame(self.connection.serial(), ts);
                    flush(&self.connection)?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::Button { code, down, reply } => {
                let res = (|| -> Result<()> {
                    let ts = self.timestamp_us();
                    let slot = self
                        .button
                        .as_mut()
                        .context("EIS button device unavailable")?;
                    slot.ensure_emulating(&self.connection, &mut self.sequence)?;
                    let btn = slot
                        .device
                        .interface::<ei::Button>()
                        .context("EIS button interface missing")?;
                    let state = if down {
                        ei::button::ButtonState::Press
                    } else {
                        ei::button::ButtonState::Released
                    };
                    btn.button(code, state);
                    slot.device.device().frame(self.connection.serial(), ts);
                    flush(&self.connection)?;
                    if down {
                        self.held_buttons.insert(code);
                    } else {
                        self.held_buttons.remove(&code);
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::Scroll { dx, dy, reply } => {
                let res = (|| -> Result<()> {
                    if dx == 0 && dy == 0 {
                        return Ok(());
                    }
                    let ts = self.timestamp_us();
                    let slot = self
                        .scroll
                        .as_mut()
                        .context("EIS scroll device unavailable")?;
                    slot.ensure_emulating(&self.connection, &mut self.sequence)?;
                    let scroll = slot
                        .device
                        .interface::<ei::Scroll>()
                        .context("EIS scroll interface missing")?;
                    // EIS uses 120 units per wheel detent; positive Y scrolls down (opposite to Skydive).
                    scroll.scroll_discrete(-dx * 120, -dy * 120);
                    slot.device.device().frame(self.connection.serial(), ts);
                    flush(&self.connection)?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::KeyCode { code, down, reply } => {
                let _ = reply.send(self.send_key(code, down));
            }
            EisCommand::PressChord { code, mods, reply } => {
                let res = (|| -> Result<()> {
                    for &m in &mods {
                        self.send_key(m, true)?;
                    }
                    let press_res = self
                        .send_key(code, true)
                        .and_then(|()| self.send_key(code, false));
                    for &m in mods.iter().rev() {
                        let _ = self.send_key(m, false);
                    }
                    press_res
                })();
                let _ = reply.send(res);
            }
            EisCommand::TypeText { text, reply } => {
                let res = (|| -> Result<()> {
                    for ch in text.chars() {
                        let stroke = if let Some(km) = &self.keymap {
                            km.lookup_char(ch)
                        } else {
                            None
                        };
                        let (evdev, shift_mod, altgr_mod) = if let Some(stroke) = stroke {
                            let shift_code = self.keymap.as_ref().map_or(42, |k| k.shift_evdev);
                            let altgr_code = self.keymap.as_ref().and_then(|k| k.altgr_evdev);
                            (
                                stroke.evdev_code,
                                stroke.shift.then_some(shift_code),
                                stroke.altgr.then_some(altgr_code).flatten(),
                            )
                        } else {
                            let s = ch.to_string();
                            let (code, shifted) = keys::key(&s)
                                .with_context(|| format!("Character not in EIS keymap: {ch:?}"))?;
                            (code, shifted.then_some(42), None)
                        };
                        if let Some(m) = altgr_mod {
                            self.send_key(m, true)?;
                        }
                        if let Some(m) = shift_mod {
                            self.send_key(m, true)?;
                        }
                        let key_res = self
                            .send_key(evdev, true)
                            .and_then(|()| self.send_key(evdev, false));
                        if let Some(m) = shift_mod {
                            let _ = self.send_key(m, false);
                        }
                        if let Some(m) = altgr_mod {
                            let _ = self.send_key(m, false);
                        }
                        key_res?;
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::ReleaseAll { reply } => {
                for code in self.held_buttons.clone() {
                    if let Some(slot) = &mut self.button
                        && slot.resumed
                        && let Some(btn) = slot.device.interface::<ei::Button>()
                    {
                        let ts = self.epoch.elapsed().as_micros() as u64;
                        btn.button(code, ei::button::ButtonState::Released);
                        slot.device.device().frame(self.connection.serial(), ts);
                    }
                }
                self.held_buttons.clear();
                for code in self.held_keys.clone() {
                    if let Some(slot) = &mut self.keyboard
                        && slot.resumed
                        && let Some(kb) = slot.device.interface::<ei::Keyboard>()
                    {
                        let ts = self.epoch.elapsed().as_micros() as u64;
                        kb.key(code, ei::keyboard::KeyState::Released);
                        slot.device.device().frame(self.connection.serial(), ts);
                    }
                }
                self.held_keys.clear();
                let _ = self.connection.flush();
                let _ = reply.send(Ok(()));
            }
        }
    }

    fn shutdown(&mut self) {
        for slot in [
            &mut self.pointer_abs,
            &mut self.button,
            &mut self.scroll,
            &mut self.keyboard,
        ]
        .into_iter()
        .flatten()
        {
            slot.stop_if_emulating(&self.connection);
        }
        let _ = self.connection.flush();
    }
}

/// Sends queued input. Long text can fill the socket faster than the compositor reads it;
/// the unsent part stays queued, so wait for room instead of cutting the text short.
fn flush(connection: &reis::event::Connection) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match connection.flush().map_err(std::io::Error::from) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => bail!("EIS flush failed: {e}"),
        }
    }
}

/// Reads EIS events without losing wakeups.
///
/// The stream in `reis::tokio` returns `Pending` without registering a waker when
/// a readiness notification yields no complete message, which happens whenever an
/// earlier read already drained the socket. Device discovery then stalls until an
/// unrelated timer fires. Waiting for readiness again in a loop avoids that.
struct EisReader {
    fd: AsyncFd<ei::Context>,
}

impl EisReader {
    fn new(context: ei::Context) -> Result<Self> {
        Ok(Self {
            // SAFETY: the context owns its socket and returns the same descriptor until drop.
            fd: unsafe { AsyncFd::register_with_interest(context, Interest::READABLE) }
                .map_err(std::io::Error::from)?,
        })
    }

    /// Next protocol event, or `None` at end of file. Cancel safe.
    async fn next(&mut self) -> Result<Option<ei::Event>> {
        loop {
            match self.fd.get_ref().pending_event() {
                Some(PendingRequestResult::Request(event)) => return Ok(Some(event)),
                Some(PendingRequestResult::ParseError(e)) => bail!("EIS protocol error: {e}"),
                // Events for objects that were just destroyed are harmless.
                Some(PendingRequestResult::InvalidObject(_)) => continue,
                None => {}
            }
            let mut guard = self.fd.readable().await?;
            match guard.get_inner().read() {
                Ok(_) => guard.clear_ready(),
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

struct EisEvents {
    reader: EisReader,
    converter: EiEventConverter,
}

impl EisEvents {
    async fn handshake(context: ei::Context) -> Result<(EiConnection, Self)> {
        let mut reader = EisReader::new(context)?;
        let mut handshaker = EiHandshaker::new("freefall", ei::handshake::ContextType::Sender);
        loop {
            let event = reader
                .next()
                .await?
                .context("EIS connection closed during handshake")?;
            if let Some(response) = handshaker
                .handle_event(event)
                .map_err(|e| anyhow!("EIS handshake failed: {e}"))?
            {
                let converter = EiEventConverter::new(reader.fd.get_ref(), response);
                let connection = converter.connection().clone();
                return Ok((connection, Self { reader, converter }));
            }
        }
    }

    /// Next high-level event, or `None` at end of file. Cancel safe.
    async fn next(&mut self) -> Result<Option<EiEvent>> {
        loop {
            if let Some(event) = self.converter.next_event() {
                return Ok(Some(event));
            }
            let Some(event) = self.reader.next().await? else {
                return Ok(None);
            };
            self.converter
                .handle_event(event)
                .map_err(|e| anyhow!("EIS protocol error: {e}"))?;
        }
    }
}

async fn run_eis_actor(
    eis_fd: OwnedFd,
    mapping_id: Option<String>,
    logical_rect: Option<(i32, i32, u32, u32)>,
    mut rx: mpsc::Receiver<EisCommand>,
    ready_tx: oneshot::Sender<Result<()>>,
) {
    let init = async {
        let stream = UnixStream::from(eis_fd);
        stream.set_nonblocking(true)?;
        let context =
            ei::Context::new(stream).map_err(|e| anyhow!("Failed to create EIS context: {e}"))?;
        let (connection, mut events) =
            timeout(Duration::from_secs(3), EisEvents::handshake(context))
                .await
                .context("EIS handshake timed out")??;

        let mut actor = EisActor {
            connection,
            epoch: Instant::now(),
            sequence: 0,
            mapping_id,
            logical_rect,
            pointer_abs: None,
            button: None,
            scroll: None,
            keyboard: None,
            keymap: None,
            held_buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !actor.is_ready() {
            let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await else {
                break;
            };
            let event = next?.context("EIS connection closed during device discovery")?;
            if !actor.handle_event(event)? {
                bail!("EIS server disconnected during device discovery");
            }
        }
        ensure!(
            actor.pointer_abs.is_some() || actor.keyboard.is_some(),
            "EIS server advertised no usable pointer or keyboard devices"
        );
        Ok::<_, anyhow::Error>((actor, events))
    }
    .await;

    let (mut actor, mut events) = match init {
        Ok(pair) => {
            let _ = ready_tx.send(Ok(()));
            pair
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    loop {
        tokio::select! {
            ev = events.next() => {
                match ev {
                    Ok(Some(ev)) => {
                        if !actor.handle_event(ev).unwrap_or(false) {
                            eprintln!("[INPUT] The desktop disconnected Freefall's input devices");
                            break;
                        }
                    }
                    Ok(None) => {
                        eprintln!("[INPUT] The desktop closed the input connection");
                        break;
                    }
                    Err(e) => {
                        eprintln!("[INPUT] Input connection failed: {e:#}");
                        break;
                    }
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => actor.handle_command(cmd),
                    None => break,
                }
            }
        }
    }
    actor.shutdown();
}

struct EisClient {
    tx: mpsc::Sender<EisCommand>,
}

impl EisClient {
    async fn connect(
        eis_fd: OwnedFd,
        mapping_id: Option<String>,
        logical_rect: Option<(i32, i32, u32, u32)>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<EisCommand>(32);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("eis-input".into())
            .spawn(move || {
                runtime.block_on(run_eis_actor(
                    eis_fd,
                    mapping_id,
                    logical_rect,
                    rx,
                    ready_tx,
                ));
            })
            .context("Failed to spawn EIS input thread")?;

        timeout(Duration::from_secs(6), ready_rx)
            .await
            .context("EIS startup timed out")?
            .context("EIS thread exited before handshake")??;
        Ok(Self { tx })
    }

    async fn call<F>(&self, build: F) -> Result<()>
    where
        F: FnOnce(oneshot::Sender<Result<()>>) -> EisCommand,
    {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(build(reply))
            .await
            .map_err(|_| anyhow!("EIS input actor closed"))?;
        timeout(Duration::from_secs(3), wait)
            .await
            .context("EIS input timed out")?
            .context("EIS input dropped reply")?
    }
}

struct DbusPortalInput {
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    node_id: u32,
    logical_size: (u32, u32),
    held_buttons: BTreeSet<u32>,
    held_keys: BTreeSet<u32>,
}

enum PortalInputTransport {
    Eis(EisClient),
    Dbus(DbusPortalInput),
}

pub struct PortalInput {
    transport: PortalInputTransport,
    _session: Arc<SessionCloser>,
}

impl PortalInput {
    pub fn backend_label(&self) -> &'static str {
        match self.transport {
            PortalInputTransport::Eis(_) => "EIS (libei)",
            PortalInputTransport::Dbus(_) => "RemoteDesktop D-Bus",
        }
    }

    pub async fn move_to(&mut self, cursor: Cursor, screen: Screen) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::MoveAbsolute {
                    cursor,
                    screen,
                    reply,
                })
                .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let (x, y) = map_cursor_to_logical(cursor, screen, dbus.logical_size);
                dbus.proxy
                    .notify_pointer_motion_absolute(
                        &dbus.session,
                        dbus.node_id,
                        x,
                        y,
                        Default::default(),
                    )
                    .await
                    .map_err(|e| anyhow!("Portal pointer move failed: {e}"))
            }
        }
    }

    pub async fn button(&mut self, code: u32, down: bool) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Button { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let state = if down {
                    PortalKeyState::Pressed
                } else {
                    PortalKeyState::Released
                };
                dbus.proxy
                    .notify_pointer_button(&dbus.session, code as i32, state, Default::default())
                    .await
                    .map_err(|e| anyhow!("Portal button failed: {e}"))?;
                if down {
                    dbus.held_buttons.insert(code);
                } else {
                    dbus.held_buttons.remove(&code);
                }
                Ok(())
            }
        }
    }

    pub async fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Scroll { dx, dy, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                if dy != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Vertical,
                            -dy,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal vertical scroll failed: {e}"))?;
                }
                if dx != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Horizontal,
                            -dx,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal horizontal scroll failed: {e}"))?;
                }
                Ok(())
            }
        }
    }

    pub async fn key_code(&mut self, code: u32, down: bool) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::KeyCode { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let state = if down {
                    PortalKeyState::Pressed
                } else {
                    PortalKeyState::Released
                };
                dbus.proxy
                    .notify_keyboard_keycode(&dbus.session, code as i32, state, Default::default())
                    .await
                    .map_err(|e| anyhow!("Portal keycode failed: {e}"))?;
                if down {
                    dbus.held_keys.insert(code);
                } else {
                    dbus.held_keys.remove(&code);
                }
                Ok(())
            }
        }
    }

    pub async fn press_chord(&mut self, code: u32, mods: &[u32]) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let mods = mods.to_vec();
                eis.call(|reply| EisCommand::PressChord { code, mods, reply })
                    .await
            }
            PortalInputTransport::Dbus(_) => {
                for &m in mods {
                    self.key_code(m, true).await?;
                }
                let res = async {
                    self.key_code(code, true).await?;
                    self.key_code(code, false).await
                }
                .await;
                for &m in mods.iter().rev() {
                    let _ = self.key_code(m, false).await;
                }
                res
            }
        }
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let text = text.to_owned();
                eis.call(|reply| EisCommand::TypeText { text, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                for ch in text.chars() {
                    let sym = xkb::Keysym::from_char(ch);
                    ensure!(
                        sym != xkb::Keysym::NoSymbol,
                        "Unsupported character for portal typing: {ch:?}"
                    );
                    let raw = sym.raw() as i32;
                    dbus.proxy
                        .notify_keyboard_keysym(
                            &dbus.session,
                            raw,
                            PortalKeyState::Pressed,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal keysym press failed: {e}"))?;
                    dbus.proxy
                        .notify_keyboard_keysym(
                            &dbus.session,
                            raw,
                            PortalKeyState::Released,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal keysym release failed: {e}"))?;
                }
                Ok(())
            }
        }
    }

    pub async fn release_all(&mut self) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::ReleaseAll { reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                for code in dbus.held_buttons.clone() {
                    let _ = dbus
                        .proxy
                        .notify_pointer_button(
                            &dbus.session,
                            code as i32,
                            PortalKeyState::Released,
                            Default::default(),
                        )
                        .await;
                }
                dbus.held_buttons.clear();
                for code in dbus.held_keys.clone() {
                    let _ = dbus
                        .proxy
                        .notify_keyboard_keycode(
                            &dbus.session,
                            code as i32,
                            PortalKeyState::Released,
                            Default::default(),
                        )
                        .await;
                }
                dbus.held_keys.clear();
                Ok(())
            }
        }
    }
}

pub struct PortalOpenResult {
    pub capture: PortalCapture,
    pub input: Option<PortalInput>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub dimensions: (u32, u32),
    pub screen: Screen,
}

async fn preferred_cursor_mode(screencast: &Screencast) -> CursorMode {
    match screencast.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    }
}

pub async fn open() -> Result<PortalOpenResult> {
    let runtime = Handle::current();
    let screencast = Screencast::new()
        .await
        .map_err(|e| anyhow!("XDG Desktop Portal ScreenCast unavailable: {e}"))?;
    let cursor_mode = preferred_cursor_mode(&screencast).await;

    let remote_desktop = RemoteDesktop::new()
        .await
        .map_err(|e| anyhow!("XDG Desktop Portal RemoteDesktop unavailable: {e}"))?;
    let session = Arc::new(
        remote_desktop
            .create_session(Default::default())
            .await
            .map_err(|e| anyhow!("RemoteDesktop CreateSession failed: {e}"))?,
    );
    let saved_token = load_restore_token(REMOTE_DESKTOP_TOKEN_FILE);
    remote_desktop
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(saved_token.as_deref()),
        )
        .await
        .map_err(|e| anyhow!("RemoteDesktop SelectDevices failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("RemoteDesktop SelectDevices rejected: {e}"))?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_cursor_mode(cursor_mode),
        )
        .await
        .map_err(|e| anyhow!("ScreenCast SelectSources failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("ScreenCast SelectSources rejected: {e}"))?;

    let started = remote_desktop
        .start(&session, None, StartOptions::default())
        .await
        .map_err(|e| anyhow!("RemoteDesktop Start failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("RemoteDesktop permission denied or cancelled: {e}"))?;
    // A saved view-only grant would be restored silently on every later connection,
    // so only keep grants that can control the desktop.
    let granted = started.devices();
    if !granted.contains(DeviceType::KEYBOARD) || !granted.contains(DeviceType::POINTER) {
        clear_restore_token(REMOTE_DESKTOP_TOKEN_FILE);
        let _ = session.close().await;
        bail!(
            "The screen was shared without keyboard and mouse control. Connect again and turn on \u{201c}Allow Remote Interaction\u{201d} in the share dialog"
        );
    }
    save_restore_token(REMOTE_DESKTOP_TOKEN_FILE, started.restore_token());

    let stream = started
        .streams()
        .first()
        .context("Portal RemoteDesktop session returned no monitor stream")?
        .clone();
    let pw_fd = screencast
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(|e| anyhow!("OpenPipeWireRemote failed: {e}"))?;

    let closer = Arc::new(SessionCloser {
        session: Mutex::new(Some(session.clone())),
        runtime,
    });
    let capture = PortalCapture::start(pw_fd, &stream, closer.clone())?;
    let first_dims = capture.wait_first_frame(Duration::from_secs(5)).await?;
    let logical_rect = capture.logical_rect;
    let logical_size = logical_rect.map_or(first_dims, |(_, _, w, h)| (w, h));
    let screen = scale_screen(first_dims.0, first_dims.1)?;

    let transport = match remote_desktop
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await
    {
        Ok(eis_fd) => {
            // The portal refuses D-Bus Notify* calls once ConnectToEIS has succeeded, so
            // falling back here would leave a session whose every input fails.
            let eis = EisClient::connect(
                eis_fd,
                stream.mapping_id().map(ToOwned::to_owned),
                logical_rect,
            )
            .await
            .context("Desktop input error")?;
            PortalInputTransport::Eis(eis)
        }
        Err(e) => {
            eprintln!("[INPUT] ConnectToEIS unavailable ({e}); using RemoteDesktop D-Bus input");
            PortalInputTransport::Dbus(DbusPortalInput {
                proxy: remote_desktop,
                session,
                node_id: stream.pipe_wire_node_id(),
                logical_size,
                held_buttons: BTreeSet::new(),
                held_keys: BTreeSet::new(),
            })
        }
    };

    let input = PortalInput {
        transport,
        _session: closer,
    };
    println!(
        "[PORTAL] Combined RemoteDesktop + ScreenCast ready (node {}, input {}, frame {}x{} -> {}x{})",
        stream.pipe_wire_node_id(),
        input.backend_label(),
        first_dims.0,
        first_dims.1,
        screen.width,
        screen.height
    );
    Ok(PortalOpenResult {
        capture,
        input: Some(input),
        logical_rect,
        dimensions: first_dims,
        screen,
    })
}

#[derive(Debug, Default)]
pub struct PortalProbe {
    pub screencast: String,
    pub remote_desktop: String,
}

pub async fn probe_portals() -> PortalProbe {
    let sc = match timeout(Duration::from_secs(2), Screencast::new()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            let cursor = match timeout(Duration::from_secs(1), proxy.available_cursor_modes()).await
            {
                Ok(Ok(m)) if m.contains(CursorMode::EMBEDDED) => ", embedded cursor",
                _ => "",
            };
            format!("available (v{v}{cursor})")
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    let rd = match timeout(Duration::from_secs(2), RemoteDesktop::new()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            if v >= 2 {
                format!("available (v{v}, ConnectToEIS supported)")
            } else {
                format!("available (v{v}, D-Bus Notify* fallback)")
            }
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    PortalProbe {
        screencast: sc,
        remote_desktop: rd,
    }
}

#[allow(dead_code)]
fn _assert_fd_trait(fd: &OwnedFd) -> i32 {
    fd.as_raw_fd()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn copy_video_frame_handles_bgra_bgrx_rgb_and_padded_stride() -> Result<()> {
        // 2x2 BGRA with padded stride of 12 bytes (row_bytes = 8, 4 bytes padding)
        let mut bgra = vec![0xAA; 24];
        // Row 0: (B=10, G=20, R=30, A=255), (B=40, G=50, R=60, A=128)
        bgra[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        // Row 1 at offset 12: (B=70, G=80, R=90, A=64), (B=1, G=2, R=3, A=0)
        bgra[12..20].copy_from_slice(&[70, 80, 90, 64, 1, 2, 3, 0]);

        let img = copy_video_frame(&bgra, 2, 2, 12, PixelFormat::Bgra)?;
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [60, 50, 40, 128]);
        assert_eq!(img.get_pixel(0, 1).0, [90, 80, 70, 64]);
        assert_eq!(img.get_pixel(1, 1).0, [3, 2, 1, 0]);

        let bgrx = copy_video_frame(&bgra, 2, 2, 12, PixelFormat::Bgrx)?;
        assert_eq!(bgrx.get_pixel(1, 1).0, [3, 2, 1, 255]);

        let rgb = [11u8, 22, 33, 44, 55, 66, 0xFF, 0xFF, 77, 88, 99, 1, 2, 3];
        let rgb_img = copy_video_frame(&rgb, 2, 2, 8, PixelFormat::Rgb)?;
        assert_eq!(rgb_img.get_pixel(0, 0).0, [11, 22, 33, 255]);
        assert_eq!(rgb_img.get_pixel(1, 1).0, [1, 2, 3, 255]);

        assert!(copy_video_frame(&[0; 4], 2, 2, 8, PixelFormat::Rgba).is_err());
        Ok(())
    }

    #[test]
    fn select_ei_region_prefers_mapping_id_then_logical_rect_and_maps_coordinates() {
        let regions = vec![
            EiRegion {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                mapping_id: Some("left".into()),
            },
            EiRegion {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                mapping_id: Some("right".into()),
            },
        ];
        assert_eq!(
            select_ei_region(&regions, Some("right"), Some((0, 0, 1920, 1080))),
            Some(&regions[1])
        );
        assert_eq!(
            select_ei_region(&regions, Some("unknown"), Some((1920, 0, 2560, 1440))),
            Some(&regions[1])
        );
        assert_eq!(select_ei_region(&regions, None, None), Some(&regions[0]));

        let screen = Screen {
            width: 1280,
            height: 720,
            ink: false,
        };
        let (x, y) = map_cursor_to_region(Cursor { x: 640, y: 360 }, screen, &regions[1]);
        assert!((x - (1920.0 + 1281.0)).abs() <= 2.0, "got x={x}");
        assert!((y - 721.0).abs() <= 2.0, "got y={y}");
    }

    #[test]
    fn xkb_keymap_lookup_maps_shifted_and_unshifted_us_characters() -> Result<()> {
        let map = KeymapLookup::from_xkb_string(
            r#"xkb_keymap {
                xkb_keycodes { include "evdev+aliases(qwerty)" };
                xkb_types { include "complete" };
                xkb_compatibility { include "complete" };
                xkb_symbols { include "pc+us+inet(evdev)" };
            };"#,
        )?;
        let a = map.lookup_char('a').context("missing 'a'")?;
        assert_eq!(a.evdev_code, 30);
        assert!(!a.shift);

        let upper_a = map.lookup_char('A').context("missing 'A'")?;
        assert_eq!(upper_a.evdev_code, 30);
        assert!(upper_a.shift);

        let bang = map.lookup_char('!').context("missing '!'")?;
        assert_eq!(bang.evdev_code, 2);
        assert!(bang.shift);
        Ok(())
    }

    #[test]
    fn restore_tokens_round_trip_with_private_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(
            load_restore_token_from(dir.path(), REMOTE_DESKTOP_TOKEN_FILE),
            None
        );
        save_restore_token_to(dir.path(), REMOTE_DESKTOP_TOKEN_FILE, "tok-12345")?;
        assert_eq!(
            load_restore_token_from(dir.path(), REMOTE_DESKTOP_TOKEN_FILE).as_deref(),
            Some("tok-12345")
        );
        let mode = fs::metadata(dir.path().join(REMOTE_DESKTOP_TOKEN_FILE))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }
}
