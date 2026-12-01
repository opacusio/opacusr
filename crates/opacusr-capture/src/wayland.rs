//! Linux/Wayland backend: xdg-desktop-portal ScreenCast + PipeWire.
//!
//! Part of the default feature set (build time needs `libpipewire-0.3-dev`
//! + `libspa-0.2-dev`):
//!
//! ```sh
//! cargo build --release
//! ```
//!
//! Flow: the agent asks the desktop portal (org.freedesktop.portal.ScreenCast)
//! for monitors — the consent dialog multi-selects them — then consumes
//! one PipeWire stream per picked monitor (BGRx/RGBA frames, raw memory
//! buffers). Everything runs on a dedicated thread so the sync
//! [`ScreenCapture`] trait stays thread-safe and the session future `Send`.
//!
//! Multi-monitor: every negotiated stream is a selectable screen (ids are
//! the PipeWire node ids, stable within the capture instance); `capture()`
//! serves the latest frame of the *selected* node and `select_screen`
//! switches instantly between the live streams — no renegotiation, no
//! second consent dialog. The output layout (wl_output + xdg-output probe,
//! see [`crate::wayland_layout`]) names the screens and feeds
//! [`ScreenCapture::output_mapping`], the per-output translation the
//! uinput injector needs on compositors that map absolute pointers over
//! the whole desktop.
//!
//! Frames arrive only when the desktop changes, exactly like DXGI
//! duplication: idle timeouts re-serve the last frame. When the portal is
//! unavailable (headless, X11 session), [`platform_capture`] falls back to
//! the X11 backend (XWayland covers most apps).
//!
//! Buffer memory follows the compositor: the stream advertises
//! `MemPtr | MemFd | DmaBuf` in the buffers negotiation — shared memory is
//! read as a plain slice, GPU dmabuf planes are mmap-imported per frame
//! (read bracketed by `DMA_BUF_IOCTL_SYNC`, see [`DmaBufMapping`]) so the
//! compositor does not have to copy the framebuffer into a memfd.
//!
//! The streams are negotiated with `CursorMode::Metadata`, so the
//! compositor attaches a `spa_meta_cursor` to every buffer (position +
//! inline bitmap when the sprite changes). Those updates land in a
//! per-node slot of the shared [`PwSessionState`]; [`PwCursor`] — the
//! session's `CursorSource` on Wayland — reads the *selected* node's slot,
//! closing the cursor gap with the X11 and Windows backends.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use pipewire as pw;

use crate::cursor::{CursorBitmap, CursorPosition, CursorSource};
use crate::cursor_meta::{
    bitmap_to_rgba, parse_cursor_meta, CursorMeta, CURSOR_BITMAP_MAX_BYTES, SPA_META_CURSOR,
};
use crate::source::{output_mapping_from_layout, OutputInfo, ScreenCapture, ScreenDesc};
use crate::wayland_layout;
use crate::{bgra_to_rgba, CaptureError, Frame};
use opacusr_proto::message::OutputMapping;

/// One portal-negotiated monitor stream.
#[derive(Debug, Clone)]
struct PwStreamInfo {
    /// PipeWire node id — the screen id on the wire.
    node: u32,
    /// Negotiated stream size (device px); refreshed on mode changes.
    w: u32,
    h: u32,
    /// Screen name from the layout probe (`DP-1`, monitor model, …).
    name: String,
}

/// What the worker thread sends the capture object.
enum PwMsg {
    /// Portal negotiation finished: the picked streams + probed layout.
    Streams {
        streams: Vec<PwStreamInfo>,
        layout: Vec<OutputInfo>,
    },
    /// Renegotiated stream geometry (mode change).
    Size {
        node: u32,
        w: u32,
        h: u32,
    },
    Frame {
        node: u32,
        frame: Frame,
    },
}

pub struct PipeWireCapture {
    rx: Receiver<PwMsg>,
    /// Latest frame per stream (key = node id); `capture()` serves the
    /// selected one so switching screens is instant.
    frames: HashMap<u32, Frame>,
    streams: Vec<PwStreamInfo>,
    layout: Vec<OutputInfo>,
    /// node id → index into `layout` (best-effort device-size match).
    matched: HashMap<u32, usize>,
    /// Node id streamed right now.
    selected: u32,
}

impl PipeWireCapture {
    /// Start the portal + PipeWire worker. Does not block on user consent —
    /// the portal dialog may sit unanswered while `capture()` keeps
    /// returning `Unsupported`/cached frames.
    pub fn connect() -> Result<Self, CaptureError> {
        // Make sure the shared cursor slot exists as soon as a portal
        // capture is created, so `platform_cursor` and the worker agree on
        // the same state no matter which is constructed first.
        let _ = pw_session();
        let (tx, rx) = channel::<PwMsg>();
        std::thread::Builder::new()
            .name("opacusr-pw".into())
            .spawn(move || {
                if let Err(e) = run_screencast(tx) {
                    tracing::warn!(target: "opacusr", "pipewire capture: {e}");
                }
            })
            .map_err(|e| CaptureError::Other(format!("pipewire thread: {e}")))?;
        Ok(Self {
            rx,
            frames: HashMap::new(),
            streams: Vec::new(),
            layout: Vec::new(),
            matched: HashMap::new(),
            selected: 0,
        })
    }

    /// Fold every pending worker message into the caches.
    fn drain(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                PwMsg::Streams { streams, layout } => {
                    self.frames
                        .retain(|node, _| streams.iter().any(|s| s.node == *node));
                    self.streams = streams;
                    self.layout = layout;
                    self.match_outputs();
                    if let Some(first) = self.streams.first() {
                        self.selected = first.node;
                        set_shared_selected(first.node);
                    }
                }
                PwMsg::Size { node, w, h } => {
                    if let Some(s) = self.streams.iter_mut().find(|s| s.node == node) {
                        s.w = w;
                        s.h = h;
                    }
                }
                PwMsg::Frame { node, frame } => {
                    self.frames.insert(node, frame);
                }
            }
        }
    }

    /// Name the streams and match each one to a probed output. The
    /// compositor streams an output upright at its native mode size, so
    /// device size is the (best-effort, first-unclaimed-wins) match key;
    /// identical monitors may swap — harmless for the mapping math, which
    /// only needs *an* output of that size.
    fn match_outputs(&mut self) {
        self.matched.clear();
        let mut claimed: Vec<usize> = Vec::new();
        for (n, s) in self.streams.iter_mut().enumerate() {
            s.name = format!("Monitor {}", n + 1);
            let hit =
                self.layout.iter().enumerate().find(|(idx, o)| {
                    o.device_w == s.w && o.device_h == s.h && !claimed.contains(idx)
                });
            if let Some((idx, o)) = hit {
                claimed.push(idx);
                self.matched.insert(s.node, idx);
                if !o.name.is_empty() {
                    s.name = o.name.clone();
                }
            }
        }
    }
}

impl ScreenCapture for PipeWireCapture {
    fn capture(&mut self) -> Result<Frame, CaptureError> {
        self.drain();
        match self.frames.get(&self.selected) {
            Some(f) => Ok(f.clone()),
            None => Err(CaptureError::Unsupported),
        }
    }

    fn size(&mut self) -> Result<(u32, u32), CaptureError> {
        self.drain();
        match self.streams.iter().find(|s| s.node == self.selected) {
            Some(s) if s.w > 0 && s.h > 0 => Ok((s.w, s.h)),
            Some(s) => self
                .frames
                .get(&s.node)
                .map(|f| (f.width, f.height))
                .ok_or(CaptureError::Unsupported),
            None => Err(CaptureError::Unsupported),
        }
    }

    fn screens(&mut self) -> Vec<ScreenDesc> {
        self.drain();
        self.streams
            .iter()
            .map(|s| ScreenDesc {
                id: s.node,
                name: s.name.clone(),
                w: s.w,
                h: s.h,
            })
            .collect()
    }

    fn select_screen(&mut self, id: u32) -> Result<bool, CaptureError> {
        self.drain();
        if !self.streams.iter().any(|s| s.node == id) {
            return Err(CaptureError::Other(format!(
                "no portal stream for screen {id}"
            )));
        }
        if self.selected == id {
            return Ok(false);
        }
        self.selected = id;
        set_shared_selected(id);
        Ok(true)
    }

    fn output_mapping(&mut self) -> Option<OutputMapping> {
        self.drain();
        let idx = *self.matched.get(&self.selected)?;
        output_mapping_from_layout(&self.layout, idx)
    }

    fn backend(&self) -> &'static str {
        "pipewire"
    }
}

// ---------------------------------------------------------------------------
// Cursor metadata (portal CursorMode::Metadata)
// ---------------------------------------------------------------------------

/// Per-stream cursor state, written by the PipeWire worker threads and
/// read by [`PwCursor`] for the selected node.
#[derive(Default)]
struct PwCursorState {
    /// Last reported position (hotspot in stream pixels).
    pos: Option<CursorPosition>,
    /// Current sprite; keyed by `serial`.
    bitmap: Option<CursorBitmap>,
    /// Bumped whenever the sprite bitmap changes (compositor-independent:
    /// we diff the converted RGBA, not the metadata `id`).
    serial: u64,
    /// `false` after the compositor signals an empty sprite or parks the
    /// cursor at (-1, -1).
    visible: bool,
}

/// Shared session state: which node is streamed (the capture object owns
/// the truth, but [`PwCursor`] is constructed independently) + per-node
/// cursor metadata. Static because `platform_capture` and `platform_cursor`
/// are created separately — the same trick the X11/Windows cursor backends
/// use for their globals.
#[derive(Default)]
struct PwSessionState {
    selected: u32,
    cursors: HashMap<u32, PwCursorState>,
}

static PW_SESSION: OnceLock<Arc<Mutex<PwSessionState>>> = OnceLock::new();

/// The shared session slot (created on first use).
fn pw_session() -> Arc<Mutex<PwSessionState>> {
    PW_SESSION
        .get_or_init(|| Arc::new(Mutex::new(PwSessionState::default())))
        .clone()
}

/// The worker tells everyone which node is streamed now.
fn set_shared_selected(node: u32) {
    if let Ok(mut st) = pw_session().lock() {
        st.selected = node;
    }
}

/// `CursorSource` fed by the selected PipeWire stream's cursor metadata.
/// Always succeeds; `poll` yields `None` until that stream has produced
/// its first cursor update.
pub struct PwCursor;

impl PwCursor {
    /// Create the Wayland cursor poller.
    pub fn new() -> Self {
        Self
    }
}

impl Default for PwCursor {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorSource for PwCursor {
    fn poll(&mut self) -> Option<CursorPosition> {
        let st = pw_session();
        let g = st.lock().ok()?;
        g.cursors.get(&g.selected)?.pos
    }

    fn shape(&mut self, serial: u64) -> Option<CursorBitmap> {
        let st = pw_session();
        let g = st.lock().ok()?;
        let cur = g.cursors.get(&g.selected)?;
        if cur.serial == serial {
            cur.bitmap.clone()
        } else {
            None
        }
    }

    fn backend(&self) -> &'static str {
        "pipewire-cursor"
    }
}

/// Extract the `spa_meta_cursor` of one dequeued buffer and fold it into
/// the shared state. The safe `Buffer` wrapper exposes only the data
/// planes, so the containing `spa_buffer` (and with it the metadata
/// array) is reached from element 0 of the `datas` array via the
/// (computed) offset of the `datas` field.
fn update_cursor_from_buffer(node: u32, datas: &[pipewire::spa::buffer::Data]) {
    use pipewire::spa::sys::{spa_buffer, spa_meta};

    let Some(first) = datas.first() else {
        return;
    };
    let probe = std::mem::MaybeUninit::<spa_buffer>::zeroed();
    let datas_off =
        unsafe { std::ptr::addr_of!((*probe.as_ptr()).datas) as usize } - probe.as_ptr() as usize;
    let Some(base) = (std::ptr::from_ref(first) as usize).checked_sub(datas_off) else {
        return;
    };
    if base == 0 {
        return;
    }
    // SAFETY: `first` points at element 0 of this buffer's `datas` array,
    // so `base` is the start of the `spa_buffer` owning it; both stay
    // valid for the duration of the process callback.
    let sbuf = unsafe { &*(base as *const spa_buffer) };
    if sbuf.n_metas == 0 || sbuf.n_metas > 64 || sbuf.metas.is_null() {
        return;
    }
    // SAFETY: `metas` is `n_metas` valid `spa_meta` entries.
    let metas =
        unsafe { std::slice::from_raw_parts(sbuf.metas as *const spa_meta, sbuf.n_metas as usize) };
    for m in metas {
        if m.type_ != SPA_META_CURSOR || m.data.is_null() || m.size == 0 {
            continue;
        }
        let len = (m.size as usize).min(CURSOR_BITMAP_MAX_BYTES);
        // SAFETY: `m.data` covers `m.size` writable bytes of this buffer's
        // metadata region.
        let bytes = unsafe { std::slice::from_raw_parts(m.data as *const u8, len) };
        if let Some(cur) = parse_cursor_meta(bytes) {
            if cur.id == 0 {
                continue; // "an id of 0 is an invalid id and means that
                          // there is no new cursor data"
            }
            apply_cursor_meta(node, cur);
        }
    }
}

fn apply_cursor_meta(node: u32, cur: CursorMeta<'_>) {
    let slot = pw_session();
    let Ok(mut g) = slot.lock() else {
        return;
    };
    let st = g.cursors.entry(node).or_default();

    if let Some(bm) = &cur.bitmap {
        match bm.pixels {
            Some(pixels) => {
                if let Some(rgba) =
                    bitmap_to_rgba(bm.format, bm.width, bm.height, bm.stride, pixels)
                {
                    let bitmap = CursorBitmap {
                        width: bm.width,
                        height: bm.height,
                        hotspot_x: cur.hotspot_x.clamp(0, bm.width as i32) as u32,
                        hotspot_y: cur.hotspot_y.clamp(0, bm.height as i32) as u32,
                        rgba,
                    };
                    if st.bitmap.as_ref() != Some(&bitmap) {
                        st.serial = st.serial.wrapping_add(1);
                        st.bitmap = Some(bitmap);
                    }
                    st.visible = true;
                }
            }
            // Valid bitmap header without image data: the cursor became
            // invisible (compositor's "empty sprite").
            None => st.visible = false,
        }
    }

    let visible = st.visible && !(cur.x == -1 && cur.y == -1);
    st.pos = Some(CursorPosition {
        x: cur.x,
        y: cur.y,
        visible,
        serial: st.serial,
    });
}

// ---------------------------------------------------------------------------
// Worker: portal handshake + one PipeWire stream per monitor
// ---------------------------------------------------------------------------

fn run_screencast(tx: Sender<PwMsg>) -> Result<(), String> {
    pipewire::init();

    // Probe the compositor layout BEFORE the consent dialog: it names the
    // screens and drives the per-output input mapping, and it must not
    // wait behind a dialog the user may leave unanswered for minutes.
    let layout = wayland_layout::probe_outputs();

    let (fd, streams) = portal_negotiate()?;
    tracing::info!(target: "opacusr", "portal streams: {}",
        streams.iter().map(|s| format!("[{}] {} {}x{}", s.node, s.name, s.w, s.h)).collect::<Vec<_>>().join(", "));
    let _ = tx.send(PwMsg::Streams {
        streams: streams.clone(),
        layout,
    });

    pipewire_loop(tx, fd, &streams)
}

/// Ask xdg-desktop-portal for monitor streams. Blocks on the user's
/// consent dialog (the portal UI) — with multi-select, every picked
/// monitor comes back as its own stream. Returns (fd, per-monitor info).
fn portal_negotiate() -> Result<(std::os::fd::OwnedFd, Vec<PwStreamInfo>), String> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
    use ashpd::desktop::PersistMode;

    async fn inner() -> Result<(std::os::fd::OwnedFd, Vec<PwStreamInfo>), String> {
        let proxy = Screencast::new()
            .await
            .map_err(|e| format!("portal connect: {e}"))?;
        let session = proxy
            .create_session()
            .await
            .map_err(|e| format!("portal session: {e}"))?;
        proxy
            .select_sources(
                &session,
                // Metadata mode: the compositor attaches spa_meta_cursor
                // to every buffer, giving us the real pointer even though
                // capture APIs see none.
                CursorMode::Metadata,
                SourceType::Monitor.into(),
                // Multiple: the dialog lists every monitor; each picked
                // one becomes its own stream + selectable screen.
                true,
                None,
                PersistMode::DoNot,
            )
            .await
            .map_err(|e| format!("portal select: {e}"))?;
        let response = proxy
            // ashpd 0.11: the parent-window identifier is now
            // Option<&WindowIdentifier>. None = unparented portal dialog —
            // the 0.9 WindowIdentifier::default() carried no real window
            // either, so the DBus payload is unchanged.
            .start(&session, None)
            .await
            .map_err(|e| format!("portal start: {e}"))?
            .response()
            .map_err(|e| format!("portal response: {e}"))?;
        let streams: Vec<PwStreamInfo> = response
            .streams()
            .iter()
            .map(|s| {
                let (w, h) = s.size().unwrap_or((0, 0));
                PwStreamInfo {
                    node: s.pipe_wire_node_id(),
                    w: w.max(0) as u32,
                    h: h.max(0) as u32,
                    name: String::new(),
                }
            })
            .filter(|s| s.node != 0)
            .collect();
        if streams.is_empty() {
            return Err("portal returned no streams".to_string());
        }
        let fd = proxy
            .open_pipe_wire_remote(&session)
            .await
            .map_err(|e| format!("portal fd: {e}"))?;
        Ok((fd, streams))
    }

    async_std::task::block_on(inner())
}

/// User data of one PipeWire stream (one per picked monitor).
struct PwUserData {
    tx: Sender<PwMsg>,
    node: u32,
    format: pw::spa::param::video::VideoInfoRaw,
    negotiated: bool,
}

fn pipewire_loop(
    tx: Sender<PwMsg>,
    fd: std::os::fd::OwnedFd,
    streams: &[PwStreamInfo],
) -> Result<(), String> {
    use pw::properties::properties;
    use pw::spa::param::format::{FormatProperties, MediaSubtype};
    use pw::spa::param::format_utils;
    use pw::spa::param::video::VideoFormat;
    use pw::spa::param::ParamType;
    use pw::spa::pod::Pod;
    use pw::spa::pod::{object, property};
    use pw::spa::utils::{Direction, SpaTypes};
    use pw::stream::StreamFlags;

    // pipewire-rs 0.10 split owned types into *Box/*Rc wrappers; the
    // callback-connected session thread uses the Rc family (MainLoopRc
    // is the loop type IsLoopRc accepts, and CoreRc is what StreamRc
    // consumes).
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| format!("mainloop: {e}"))?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).map_err(|e| format!("context: {e}"))?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|e| format!("connect fd: {e}"))?;

    // One pw stream per negotiated monitor — all live at once, so
    // switching screens never renegotiates with the portal.
    let mut alive: Vec<(pw::stream::StreamRc, pw::stream::StreamListener<PwUserData>)> = Vec::new();
    for s in streams {
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            &format!("opacusr-screencast-{}", s.node),
            properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(|e| format!("stream {}: {e}", s.node))?;

        let listener = stream
            .add_local_listener_with_user_data(PwUserData {
                tx: tx.clone(),
                node: s.node,
                format: Default::default(),
                negotiated: false,
            })
            .state_changed(|_, _, old, new| {
                tracing::debug!(target: "opacusr", "pw stream: {old:?} → {new:?}");
                if let pw::stream::StreamState::Error(e) = new {
                    tracing::warn!(target: "opacusr", "pw stream error: {e}");
                }
            })
            .param_changed(|_, ud, id, param| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else { return };
                let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                    return;
                };
                if media_type != pw::spa::param::format::MediaType::Video
                    || media_subtype != MediaSubtype::Raw
                {
                    return;
                }
                if ud.format.parse(param).is_err() {
                    tracing::warn!(target: "opacusr", "pw: failed to parse video format");
                    return;
                }
                ud.negotiated = true;
                tracing::info!(
                    target: "opacusr",
                    "pw stream {}: format {:?} {}×{}",
                    ud.node,
                    ud.format.format().as_raw(),
                    ud.format.size().width,
                    ud.format.size().height
                );
                // Mode changes resize the stream — the capture object
                // tracks per-node sizes from these.
                let _ = ud.tx.send(PwMsg::Size {
                    node: ud.node,
                    w: ud.format.size().width,
                    h: ud.format.size().height,
                });
            })
            .process(|stream, ud| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                if datas.is_empty() || !ud.negotiated {
                    return;
                }
                // Cursor metadata rides on the same buffer; the frame path
                // below only looks at `datas[0]`, so read the metadata first.
                update_cursor_from_buffer(ud.node, datas);
                let data = &mut datas[0];
                let w = ud.format.size().width;
                let h = ud.format.size().height;
                if w == 0 || h == 0 {
                    return;
                }
                let stride = {
                    let s = data.chunk().stride();
                    if s > 0 {
                        s as usize
                    } else {
                        (w as usize) * 4
                    }
                };
                let expected = stride * h as usize;

                // Frame pixels: whatever memory the compositor chose.
                // Shared memory (MemPtr, and MAP_BUFFERS-mapped MemFd)
                // arrives as a plain slice; a GPU dmabuf is mmap'd below
                // (zero-copy path). Everything else (MemId) is dropped.
                let (chunk_off, chunk_size) = {
                    let chunk = data.chunk();
                    (chunk.offset() as usize, chunk.size() as usize)
                };

                // A GPU dmabuf is imported (mmap'd) before the pixels
                // are read; the mapping must outlive `bytes` below, so
                // it is built first and matched by reference.
                let dmabuf = match data.type_() {
                    pw::spa::buffer::DataType::DmaBuf => match DmaBufMapping::map(data.as_raw()) {
                        Some(m) => Some(m),
                        None => return,
                    },
                    _ => None,
                };

                let bytes: &[u8] = match &dmabuf {
                    Some(m) => match m.frame_bytes(chunk_off, chunk_size, expected) {
                        Some(b) => b,
                        None => return,
                    },
                    None => {
                        // Shared memory: MemPtr, and MemFd pre-mapped by
                        // MAP_BUFFERS. Everything else (MemId) drops.
                        let Some(b) = data.data() else {
                            return;
                        };
                        if b.len() < expected {
                            return;
                        }
                        &b[..expected]
                    }
                };

                let Some(rgba) = frame_rgba(ud.format.format(), w, h, stride, bytes) else {
                    // YUV planar formats are a roadmap item.
                    return;
                };
                let _ = ud.tx.send(PwMsg::Frame {
                    node: ud.node,
                    frame: Frame::new(w, h, rgba),
                });
            })
            .register()
            .map_err(|e| format!("listener {}: {e}", s.node))?;

        // Offer the raw formats we can consume, preferring BGRx
        // (compositors hand that out natively), at the negotiated size.
        let (w, h) = (s.w.max(1), s.h.max(1));
        let obj = object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            property!(
                FormatProperties::MediaType,
                Id,
                pw::spa::param::format::MediaType::Video
            ),
            property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::RGBA,
                VideoFormat::RGBx,
                VideoFormat::RGB
            ),
            property!(
                FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                pw::spa::utils::Rectangle {
                    width: w,
                    height: h
                },
                pw::spa::utils::Rectangle {
                    width: 1,
                    height: 1
                },
                pw::spa::utils::Rectangle {
                    width: 7680,
                    height: 4320
                }
            ),
            property!(
                FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                pw::spa::utils::Fraction { num: 30, denom: 1 },
                pw::spa::utils::Fraction { num: 0, denom: 1 },
                pw::spa::utils::Fraction { num: 60, denom: 1 }
            ),
        );
        let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(obj),
        )
        .map_err(|e| format!("pod: {e}"))?
        .0
        .into_inner();

        // And which buffer memory we can consume: shared memory always
        // works, the dmabuf flag lets the compositor stream straight
        // out of its GPU buffer (zero-copy — we mmap the fd per frame).
        // Without a buffers param some compositors never consider
        // dmabuf and memcpy every frame into a memfd instead.
        let buffers_values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &pw::spa::pod::Value::Object(buffers_param()),
        )
        .map_err(|e| format!("buffers pod: {e}"))?
        .0
        .into_inner();

        let mut params = [
            Pod::from_bytes(&values).ok_or("bad pod")?,
            Pod::from_bytes(&buffers_values).ok_or("bad buffers pod")?,
        ];

        stream
            .connect(
                Direction::Input,
                Some(s.node),
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|e| format!("connect {}: {e}", s.node))?;

        alive.push((stream, listener));
    }

    // The per-stream listeners and senders must stay alive; the capture
    // object holds `rx` for the session thread.
    drop(tx);

    mainloop.run();
    Ok(())
}

// ---------------------------------------------------------------------------
// DmaBuf import (zero-copy path)
// ---------------------------------------------------------------------------

/// linux/dma-buf.h: `DMA_BUF_IOCTL_SYNC = _IOW('b', 0, struct
/// dma_buf_sync)` — spelled out so the import needs nothing beyond
/// `libc` (_IOW: dir WRITE 1<<30 | size 8<<16 | type 'b'<<8 | nr 0).
const DMA_BUF_IOCTL_SYNC: libc::c_ulong =
    ((1u64 << 30) | (8u64 << 16) | (('b' as u64) << 8)) as libc::c_ulong;
/// CPU read access (`DMA_BUF_SYNC_READ`).
const DMA_BUF_SYNC_READ: u64 = 1;
/// Begin of CPU access (`DMA_BUF_SYNC_START` = 0 << 2).
const DMA_BUF_SYNC_START: u64 = 0;
/// End of CPU access (`DMA_BUF_SYNC_END` = 1 << 2).
const DMA_BUF_SYNC_END: u64 = 1 << 2;

/// A CPU mapping of one dmabuf plane, synced + unmapped on drop.
///
/// The zero-copy path: the compositor exports the frame straight out
/// of its GPU buffer instead of memcpy'ing it into a shared-memory
/// blob — mapping the fd reads the pixels where the producer rendered
/// them. The dma-buf sync protocol brackets the CPU read so the GPU's
/// writes are visible before we sample them.
struct DmaBufMapping {
    fd: std::os::fd::RawFd,
    ptr: *mut std::ffi::c_void,
    len: usize,
}

impl DmaBufMapping {
    /// Map the whole dmabuf object: offset 0, `maxsize` bytes (dmabuf
    /// mmaps must be page-aligned; chunk offsets index into the same
    /// mapping). `None` on invalid fd/size or mmap failure.
    fn map(raw: &pipewire::spa::sys::spa_data) -> Option<Self> {
        if raw.fd < 0 || raw.maxsize == 0 {
            return None;
        }
        let len = raw.maxsize as usize;
        // SAFETY: fd is a dmabuf handed to us by PipeWire for exactly
        // this purpose; reading `len` bytes from offset 0 is within the
        // object's contract (`frame_bytes` range-checks chunk offset+
        // size against it before the region is touched).
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                raw.fd as std::os::fd::RawFd,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            tracing::debug!(target: "opacusr", "pw: dmabuf mmap failed (fd {})", raw.fd);
            return None;
        }
        let m = Self {
            fd: raw.fd as std::os::fd::RawFd,
            ptr,
            len,
        };
        m.dma_buf_sync(DMA_BUF_SYNC_START);
        Some(m)
    }

    /// `DMA_BUF_IOCTL_SYNC` — begin/end CPU access so the producer's
    /// GPU writes are coherent with our read. Best-effort: objects
    /// without the ioctl (memfd stand-ins, exotic drivers) just
    /// ENOTTY, which is harmless for linear coherent buffers.
    fn dma_buf_sync(&self, phase: u64) {
        let mut flags = DMA_BUF_SYNC_READ | phase;
        // SAFETY: the sync ioctl takes this mapping's own fd and a
        // pointer to one u64 (struct dma_buf_sync).
        unsafe {
            libc::ioctl(
                self.fd,
                DMA_BUF_IOCTL_SYNC,
                &mut flags as *mut u64 as *mut std::ffi::c_void,
            );
        }
    }

    /// The pixel region of this frame: `chunk.offset` bytes into the
    /// mapping, `chunk.size` long; the full `stride * height` payload
    /// (`min_bytes`) must fit, otherwise the buffer metadata is
    /// inconsistent and the frame is dropped.
    fn frame_bytes(&self, offset: usize, size: usize, min_bytes: usize) -> Option<&[u8]> {
        if offset.checked_add(size)? > self.len || size < min_bytes {
            return None;
        }
        // SAFETY: offset+size <= len and the whole mapping is readable.
        Some(unsafe { std::slice::from_raw_parts((self.ptr as *const u8).add(offset), size) })
    }
}

impl Drop for DmaBufMapping {
    fn drop(&mut self) {
        self.dma_buf_sync(DMA_BUF_SYNC_END);
        // SAFETY: exactly what `map` mapped.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

/// A raw numeric SPA property key for object types libspa does not
/// name (the `property!` macro calls `as_raw()` on the key).
struct RawSpaKey(u32);

impl RawSpaKey {
    fn as_raw(&self) -> u32 {
        self.0
    }
}

/// SPA_PARAM_Buffers: `dataType = MemPtr | MemFd | DmaBuf` (flags
/// choice). The key id 6 is `SPA_PARAM_BUFFERS_dataType` (spa/param/
/// buffers.h); the memory-type values are `spa_data_type`.
fn buffers_param() -> pw::spa::pod::Object {
    use pw::spa::buffer::DataType;
    use pw::spa::pod::{object, property};
    use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Id};

    let mem_ptr = DataType::MemPtr.as_raw();
    let mem_fd = DataType::MemFd.as_raw();
    let dma_buf = DataType::DmaBuf.as_raw();

    let data_types = Choice::<Id>(
        ChoiceFlags::empty(),
        ChoiceEnum::Flags {
            default: Id(mem_ptr | mem_fd | dma_buf),
            flags: vec![Id(mem_ptr), Id(mem_fd), Id(dma_buf)],
        },
    );

    object!(
        pw::spa::utils::SpaTypes::ObjectParamBuffers,
        pw::spa::param::ParamType::Buffers,
        property!(
            RawSpaKey(6),
            pw::spa::pod::Value::Choice(pw::spa::pod::ChoiceValue::Id(data_types))
        ),
    )
}

/// Convert one raw buffer into RGBA bytes per the negotiated format.
/// `None` for formats we cannot consume yet (YUV planar — roadmap).
fn frame_rgba(
    fmt: pw::spa::param::video::VideoFormat,
    w: u32,
    h: u32,
    stride: usize,
    bytes: &[u8],
) -> Option<Vec<u8>> {
    use pw::spa::param::video::VideoFormat;

    let expected = stride * h as usize;
    match fmt {
        VideoFormat::BGRA | VideoFormat::BGRx => {
            let mut v = bytes[..expected].to_vec();
            bgra_to_rgba(&mut v);
            Some(v)
        }
        VideoFormat::RGBA | VideoFormat::RGBx => {
            // RGBx: alpha byte may be garbage → force opaque.
            let mut v = bytes[..expected].to_vec();
            for px in v.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            Some(v)
        }
        VideoFormat::RGB => {
            let mut v = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for row in bytes[..expected].chunks_exact(stride) {
                for px in row[..(w as usize) * 3].as_chunks::<3>().0 {
                    v.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            Some(v)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DMA_BUF_IOCTL_SYNC` encodes as `_IOW('b', 0, u64)` =
    /// 0x40086200 (linux/dma-buf.h), and the sync phases keep their
    /// documented bit positions.
    #[test]
    fn dma_buf_sync_ioctl_encoding() {
        assert_eq!(DMA_BUF_IOCTL_SYNC, 0x4008_6200);
        assert_eq!(DMA_BUF_SYNC_READ, 1);
        assert_eq!(DMA_BUF_SYNC_START, 0);
        assert_eq!(DMA_BUF_SYNC_END, 1 << 2);
    }

    /// The SPA_PARAM_Buffers negotiation object: one property, the
    /// dataType flags choice naming MemPtr/MemFd/DmaBuf with the OR of
    /// all three as the default.
    #[test]
    fn buffers_param_advertises_all_memory_types() {
        use pw::spa::buffer::DataType;
        use pw::spa::pod::{ChoiceValue, Value};
        use pw::spa::utils::ChoiceEnum;

        let obj = buffers_param();
        assert_eq!(obj.properties.len(), 1);
        assert_eq!(obj.properties[0].key, 6);
        let Value::Choice(ChoiceValue::Id(choice)) = &obj.properties[0].value else {
            panic!("dataType must be an Id choice");
        };
        let ChoiceEnum::Flags { default, flags } = &choice.1 else {
            panic!("dataType must be a flags choice");
        };
        let all = DataType::MemPtr.as_raw() | DataType::MemFd.as_raw() | DataType::DmaBuf.as_raw();
        assert_eq!(default.0, all);
        assert_eq!(
            flags.iter().map(|f| f.0).collect::<Vec<_>>(),
            vec![
                DataType::MemPtr.as_raw(),
                DataType::MemFd.as_raw(),
                DataType::DmaBuf.as_raw()
            ]
        );
    }

    /// The mapping plumbing (mmap fd → frame_bytes slice math) with a
    /// plain memfd standing in for a dmabuf: the pattern written at
    /// chunk.offset is exactly what the slice exposes, inconsistent
    /// offset/size requests are refused, and an invalid fd does not
    /// map. The ioctl is best-effort — a memfd ENOTTYs, the mapping
    /// still works.
    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_mapping_reads_offset_region() {
        let fd = unsafe { libc::memfd_create(c"opacusr-test".as_ptr(), 0) };
        assert!(fd >= 0);
        assert_eq!(unsafe { libc::ftruncate(fd, 64) }, 0);
        let pattern: [u8; 8] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        assert_eq!(
            unsafe { libc::pwrite(fd, pattern.as_ptr() as *const _, 8, 32) },
            8
        );

        let raw = pipewire::spa::sys::spa_data {
            fd: fd as i64,
            maxsize: 64,
            ..unsafe { std::mem::zeroed() }
        };
        let m = DmaBufMapping::map(&raw).expect("memfd maps");
        assert_eq!(m.frame_bytes(32, 8, 8).expect("region fits"), &pattern);
        assert!(
            m.frame_bytes(60, 8, 8).is_none(),
            "offset+size past the mapping"
        );
        assert!(
            m.frame_bytes(32, 4, 8).is_none(),
            "region smaller than stride*h"
        );
        drop(m); // sync END + munmap paths run

        let bad = pipewire::spa::sys::spa_data {
            fd: -1,
            maxsize: 64,
            ..unsafe { std::mem::zeroed() }
        };
        assert!(DmaBufMapping::map(&bad).is_none());
        unsafe { libc::close(fd) };
    }
}
