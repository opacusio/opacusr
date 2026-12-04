//! One host session: handshake → capabilities → stream/input/files/terminal
//! pump until `Bye` or error.
//!
//! Session policies applied here:
//! * **view-only** — input, file-transfer and terminal requests are ignored
//!   (files/terminal get explicit refusals), regardless of what the viewer
//!   sends (set by the consent dialog / ACL, announced via `SessionAccept`);
//! * **clipboard sync** — both directions, with echo suppression;
//! * **adaptive quality** — `LinkStats` reports drive the tier controller
//!   from [`crate::adaptive`]; a manual `QualitySet` disables it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;

use opacusr_capture::{resize_nearest, CursorSource, Frame, ScreenCapture};
use opacusr_codec::{make_encoder, make_pair, VideoEncoder};
use opacusr_input::clipboard::{
    hash_clip, ChunkAssembler, ChunkKind, ChunkPayload, ClipContent, ClipboardHandle,
    CLIPBOARD_CHUNK_SIZE,
};
use opacusr_input::InputInjector;
use opacusr_proto::message::{self, ByeReason, CodecId, SessionAccept};
use opacusr_proto::{Message, Platform};
use opacusr_transport::auth::host_handshake;
use opacusr_transport::ft::{FtEngine, FtEvent};
use opacusr_transport::lockout::AuthGate;
use opacusr_transport::secure::SecureSession;
use opacusr_transport::TransportError;

use crate::adaptive::AdaptiveQuality;
use crate::config::Permission;
use crate::recording::SessionRecorder;

/// At least one full-frame encode per this interval, even when every tick
/// in between carried a tiny dirty patch: bounds how long a viewer's
/// composited picture can drift from the host's truth (a lost patch on a
/// lossy path, encoder state drift) before it is re-baselined.
const FULL_FRAME_BEAT: std::time::Duration = std::time::Duration::from_secs(10);

/// What to do with one captured frame under the incremental encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncrementalPlan {
    /// Pixel-identical to the previous frame: skip the tick entirely (no
    /// encoder call, no wire traffic, no seq advance).
    Skip,
    /// Only this rectangle changed: stream a region patch (proto v11).
    Region(message::FrameRect),
    /// Encode the whole picture (first frame, big change, beat, recording).
    Full,
}

/// Pure decision logic of the incremental encode (unit-tested): `prev` is
/// the last frame the stream actually carried, `regions_allowed` folds the
/// config cap and the recording guard, `beat_due` forces a full frame.
fn incremental_plan(
    prev: Option<&Frame>,
    frame: &Frame,
    region_max_frac: f32,
    regions_allowed: bool,
    beat_due: bool,
) -> IncrementalPlan {
    let Some(prev) = prev else {
        return IncrementalPlan::Full;
    };
    match opacusr_codec::diff::dirty_rect(prev, frame) {
        None => IncrementalPlan::Skip,
        Some(rect) => {
            let area = frame.width as f32 * frame.height as f32;
            let frac = rect.w as f32 * rect.h as f32 / area.max(1.0);
            if regions_allowed && !beat_due && frac <= region_max_frac {
                IncrementalPlan::Region(rect)
            } else {
                IncrementalPlan::Full
            }
        }
    }
}

/// Tunables for one host session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Session password; `None` rejects the handshake outright — never
    /// pass an empty string for "no password configured".
    pub password: Option<String>,
    pub display_name: String,
    pub fps: u8,
    pub jpeg_quality: u8,
    pub scale_percent: u16,
    pub download_dir: PathBuf,
    pub auto_accept_files: bool,
    pub codec: CodecChoice,
    /// Ignore input/files/terminal from the viewer.
    pub view_only: bool,
    /// Two-way clipboard synchronization.
    pub clipboard_sync: bool,
    /// Adapt fps/quality/scale to `LinkStats` reports.
    pub adaptive_quality: bool,
    /// H.264 incremental/region encode (proto v11): skip identical ticks,
    /// stream small dirty patches, full frames otherwise. See
    /// `AgentConfig.incremental_encode` for the full contract.
    pub incremental_encode: bool,
    /// Max share of the picture (%) a dirty region may cover before a
    /// full-frame encode; 0 disables regions.
    pub region_max_percent: u16,
    /// Audio streaming offered to viewers.
    pub audio: bool,
    /// Audio capture device filter (empty = default / Windows loopback).
    pub audio_device: String,
    /// Swallow the host's physical keyboard/mouse while the viewer has
    /// full control (TeamViewer-style; view-only sessions never lock,
    /// fail-open when the platform cannot take the lock).
    pub lock_input: bool,
    /// Privacy mode v1: put the host's physical displays to sleep while
    /// a session is active (Windows `SC_MONITORPOWER`, X11 `xset dpms
    /// force off`, macOS `pmset displaysleepnow`). Capture keeps running
    /// — the viewer still sees the desktop — but a bystander sees a dark
    /// monitor. Fail-open: when the platform cannot blank (Wayland,
    /// headless) the session continues unblanked with a notice.
    pub privacy_mode: bool,
    /// Optional RFC 6238 secret (base32). When set, viewers must present
    /// a valid TOTP code in addition to the password.
    pub totp_secret: Option<String>,
    /// Host-side TCP tunnel policy for this session (SSH-style local
    /// forwarding). View-only sessions never get tunnels.
    pub tunnel: crate::tunnel::TunnelPolicy,
    /// Opt-in session recording (MP4, H.264 codec only).
    pub record: bool,
    /// Directory for session recording files.
    pub record_dir: PathBuf,
    /// Print channel (proto v12): watch `print_spool_dir` and offer the
    /// documents there to this session's viewer. View-only sessions get
    /// the channel too — printing pushes TO the viewer and touches
    /// nothing on the host.
    pub print_redirect: bool,
    /// Spool directory the watcher scans for printable documents.
    pub print_spool_dir: PathBuf,
    /// Shared auth-failure limiter (rate limiting + lockout). One instance
    /// per accept path (signaling / LAN), shared by all its sessions.
    pub auth_gate: Option<Arc<AuthGate>>,
    /// Strong-ACL policy carried from `AgentConfig` (proto v13): the
    /// verified-fingerprint rules and the default permission applied
    /// AFTER the handshake succeeds (the pre-handshake layer in the
    /// service still matches self-reported names only).
    pub default_permission: String,
    /// Fingerprint/name rules matched against the proven device identity
    /// and the self-reported name (see `AgentConfig::permission_for_identity`).
    pub acl_rules: Vec<crate::config::AclRule>,
    /// This host's assigned 9-digit ID, sent to the viewer inside the
    /// handshake `Hello` (`None` = unknown — older behavior). The viewer
    /// uses it to verify direct-LAN dials and remember
    /// `ID → ip:port` for reconnects.
    pub host_id: Option<opacusr_proto::PeerId>,
}

/// Preferred video codec for outgoing streams (from `agent.toml` `codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecChoice {
    /// H.264 when the binary has the `h264` feature, JPEG otherwise.
    #[default]
    Auto,
    Jpeg,
    H264,
    /// AV1 via rav1e/rav1d (opt-in `codec = "av1"`); see docs/codecs.md.
    Av1,
}

impl CodecChoice {
    /// Parse the config value (`auto` | `jpeg` | `h264` | `av1`); anything
    /// else → auto.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "jpeg" => Self::Jpeg,
            "h264" | "h.264" => Self::H264,
            "av1" | "aom" => Self::Av1,
            _ => Self::Auto,
        }
    }

    /// The codec actually streamed by this build. An explicitly configured
    /// codec that this binary was built without falls back like `auto`.
    pub fn resolve(self) -> CodecId {
        match self {
            Self::Jpeg => CodecId::Jpeg,
            Self::H264 if opacusr_codec::H264_AVAILABLE => CodecId::H264,
            Self::Av1 if opacusr_codec::AV1_AVAILABLE => CodecId::Av1,
            Self::Auto | Self::H264 | Self::Av1 => {
                if opacusr_codec::H264_AVAILABLE {
                    CodecId::H264
                } else {
                    CodecId::Jpeg
                }
            }
        }
    }
}

/// Session lifecycle events for the UI / CLI.
#[derive(Debug, Clone)]
pub enum HostEvent {
    Started { viewer: String, platform: Platform },
    Ended { reason: String },
    Chat(String),
    Ft(FtEvent),
    Notice(String),
}

/// Commands the host UI can push into a live session.
#[derive(Debug, Clone)]
pub enum HostCommand {
    /// Send a local file to the connected viewer.
    SendFile(std::path::PathBuf),
}

/// Everything needed to run one session.
pub struct SessionHost {
    pub cfg: SessionConfig,
    pub events: mpsc::UnboundedSender<HostEvent>,
    /// Commands from the host UI (send files, ...). The UI may drop the
    /// sender — the loop then simply never fires the command branch.
    pub commands: mpsc::UnboundedReceiver<HostCommand>,
}

impl SessionHost {
    /// Drive the session to completion. `capture`, `injector` and `cursor`
    /// are created by the caller so tests can plug mocks in.
    pub async fn run(
        self,
        mut session: SecureSession,
        mut capture: Box<dyn ScreenCapture>,
        mut injector: Box<dyn InputInjector>,
        mut cursor: Box<dyn CursorSource>,
    ) {
        let cfg = self.cfg;
        let events = self.events;
        let mut commands = self.commands;

        // TeamViewer-style physical input lock for full-control sessions.
        // The guard covers every exit path below; if the lock cannot be
        // taken the session continues unlocked with a notice (fail-open).
        // Mobile targets never host sessions (no capture backend) and
        // have nothing physical to lock — the module is desktop-only.
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let _input_lock = if cfg.lock_input && !cfg.view_only {
            match opacusr_input::lock::HostInputLock::enable() {
                Ok(lock) => {
                    let _ = events.send(HostEvent::Notice("physical input locked".into()));
                    Some(lock)
                }
                Err(e) => {
                    let _ = events.send(HostEvent::Notice(format!("input lock unavailable: {e}")));
                    None
                }
            }
        } else {
            None
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let _input_lock = ();

        // Privacy mode: blank the physical displays while the session is
        // active (capture keeps running). Same fail-open contract as the
        // input lock; the guard wakes the displays on every exit path.
        let _display_blank = if cfg.privacy_mode {
            match opacusr_input::privacy::DisplayBlank::enable() {
                Ok(blank) => {
                    let _ = events.send(HostEvent::Notice("privacy mode: displays blanked".into()));
                    Some(blank)
                }
                Err(e) => {
                    let _ =
                        events.send(HostEvent::Notice(format!("privacy mode unavailable: {e}")));
                    None
                }
            }
        } else {
            None
        };

        // Opt-in session recording: started inside `run_session` (the peer
        // name for the file name comes from the handshake), finalized here
        // on every exit path.
        let mut recorder: Option<SessionRecorder> = None;

        let outcome = run_session(
            &cfg,
            &events,
            &mut commands,
            &mut session,
            capture.as_mut(),
            injector.as_mut(),
            cursor.as_mut(),
            &mut recorder,
        )
        .await;

        if let Some(mut rec) = recorder.take() {
            let path = rec.path();
            match rec.finish() {
                Ok(()) => {
                    let _ = events.send(HostEvent::Notice(format!(
                        "recording saved: {}",
                        path.display()
                    )));
                }
                Err(e) => {
                    let _ = events.send(HostEvent::Notice(format!("recording: {e}")));
                }
            }
        }

        // Politely close (best effort — the wire may already be gone).
        let _ = session.send_msg(&Message::Bye(ByeReason::Normal)).await;
        session.close().await;

        let reason = match outcome {
            Ok(r) => r,
            Err(e) => format!("{e}"),
        };
        let _ = events.send(HostEvent::Ended { reason });
    }
}

/// Clipboard size cap for viewer → host transfers.
const CLIPBOARD_MAX_BYTES: usize = opacusr_input::clipboard::CLIPBOARD_MAX_BYTES;

/// PNG cap for image clipboard transfers (transport frame limit is 8 MiB).
const CLIPBOARD_IMAGE_MAX_PNG_BYTES: usize =
    opacusr_input::clipboard::CLIPBOARD_IMAGE_MAX_PNG_BYTES;

/// Cap for chunked clipboard payloads (reassembly guard on the peer).
const CLIPBOARD_CHUNKED_MAX_BYTES: usize = opacusr_input::clipboard::CLIPBOARD_CHUNKED_MAX_BYTES;

/// Send `payload` as a chunked clipboard transfer (proto v8): a
/// `ClipboardBegin` followed by fixed-size `ClipboardChunk`s on the
/// ordered control channel.
async fn send_clipboard_chunked(
    session: &mut SecureSession,
    transfer_id: u32,
    kind: message::ClipboardKind,
    width: u32,
    height: u32,
    payload: &[u8],
) -> Result<(), TransportError> {
    session
        .send_msg(&Message::ClipboardBegin(message::ClipboardBegin {
            transfer_id,
            kind,
            width,
            height,
            total_len: payload.len() as u64,
            chunk_size: CLIPBOARD_CHUNK_SIZE as u32,
        }))
        .await?;
    for (seq, data) in payload.chunks(CLIPBOARD_CHUNK_SIZE).enumerate() {
        session
            .send_msg(&Message::ClipboardChunk(message::ClipboardChunk {
                transfer_id,
                seq: seq as u32,
                data: data.to_vec(),
            }))
            .await?;
    }
    Ok(())
}

/// Apply a completed chunked clipboard payload like its single-message
/// equivalent (write the system clipboard, refresh the echo markers).
fn apply_clipboard_payload(
    clip_applied: &mut Option<u64>,
    clip_sent: &mut Option<u64>,
    payload: ChunkPayload,
) {
    match payload {
        ChunkPayload::Text(text) => {
            set_clipboard(&text);
            let hash = hash_clip(&ClipContent::Text(text));
            *clip_applied = Some(hash);
            *clip_sent = Some(hash);
        }
        ChunkPayload::Image(_, _, png) => match opacusr_input::clipboard::decode_png(&png) {
            Some((width, height, rgba)) => {
                set_clipboard_image(width, height, &rgba);
                let hash = hash_clip(&ClipContent::Image {
                    width,
                    height,
                    rgba,
                });
                *clip_applied = Some(hash);
                *clip_sent = Some(hash);
            }
            None => {
                tracing::debug!(target: "opacusr",
                        "malformed chunked clipboard image, dropped");
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    cfg: &SessionConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    commands: &mut mpsc::UnboundedReceiver<HostCommand>,
    session: &mut SecureSession,
    capture: &mut dyn ScreenCapture,
    injector: &mut dyn InputInjector,
    cursor: &mut dyn CursorSource,
    recorder: &mut Option<SessionRecorder>,
) -> Result<String, TransportError> {
    // --- handshake ---------------------------------------------------------
    let auth = host_handshake(
        session,
        cfg.password.as_deref(),
        cfg.totp_secret.as_deref(),
        &cfg.display_name,
        cfg.host_id,
        cfg.auth_gate.as_deref(),
    )
    .await?;
    let _ = events.send(HostEvent::Started {
        viewer: auth.viewer_hello.display_name.clone(),
        platform: auth.viewer_hello.platform,
    });

    // Strong identity layer (proto v13): the viewer's device fingerprint
    // was proven by the challenge signature in the handshake — it cannot
    // be claimed without the device's private key, unlike the self-
    // reported display name. Fingerprint ACL rules refine the pre-
    // handshake decision made from the name alone: `deny` terminates the
    // (already authenticated) session, `view-only` narrows it — a name
    // rule can never widen a verified fingerprint rule.
    let mut cfg = cfg.clone();
    match auth.viewer_fingerprint.as_deref() {
        Some(fp) => {
            tracing::info!(target: "opacusr",
                "viewer identity verified: {}… (name {:?})",
                &fp[..16.min(fp.len())], auth.viewer_hello.display_name);
        }
        None => {
            tracing::debug!(target: "opacusr", "viewer offered no device identity");
        }
    }
    match crate::config::permission_for_identity(
        &cfg.acl_rules,
        &cfg.default_permission,
        &auth.viewer_hello.display_name,
        auth.viewer_fingerprint.as_deref(),
    ) {
        Permission::Deny => {
            tracing::warn!(target: "opacusr", "session denied by device-identity policy");
            let _ = session
                .send_msg(&Message::SessionReject(message::SessionReject {
                    reason: "denied by policy (device identity)".into(),
                }))
                .await;
            return Ok("denied by identity policy".into());
        }
        Permission::ViewOnly if !cfg.view_only => {
            tracing::info!(target: "opacusr",
                "verified fingerprint rule narrows the session to view-only");
            cfg.view_only = true;
        }
        _ => {}
    }

    // --- capabilities ------------------------------------------------------
    let (mut cur_w, mut cur_h) = capture.size().unwrap_or((1280, 720));
    // Absolute-pointer backends (Wayland uinput) normalize coordinates
    // against the real capture viewport; other backends ignore it. The
    // output mapping (native Wayland multi-monitor) rides along — also a
    // no-op for every other backend.
    injector.set_viewport(cur_w, cur_h);
    injector.set_output_mapping(capture.output_mapping());
    let screens = capture.screens();
    // The first entry is the default streamed screen for every backend.
    let active_screen = screens.first().map(|s| s.id).unwrap_or(0);
    let codec = cfg.codec.resolve();

    // Opt-in recording: MP4 muxing needs Annex-B parameter sets, so it is
    // H.264-only in this release. Viewers are told via `SessionAccept`.
    if cfg.record {
        if codec == CodecId::H264 {
            match SessionRecorder::start(&cfg.record_dir, &auth.viewer_hello.display_name, cfg.fps)
            {
                Ok(rec) => {
                    let _ = events.send(HostEvent::Notice(format!(
                        "recording → {}",
                        rec.path().display()
                    )));
                    *recorder = Some(rec);
                }
                Err(e) => {
                    let _ = events.send(HostEvent::Notice(format!("recording unavailable: {e}")));
                }
            }
        } else {
            let _ = events.send(HostEvent::Notice(
                "recording needs the H.264 codec (set codec = \"h264\")".into(),
            ));
        }
    }

    session
        .send_msg(&Message::SessionAccept(SessionAccept {
            screen_w: cur_w,
            screen_h: cur_h,
            codec,
            fps_hint: cfg.fps,
            view_only: cfg.view_only,
            screens: screens
                .iter()
                .map(|s| message::ScreenInfo {
                    id: s.id,
                    name: s.name.clone(),
                    w: s.w,
                    h: s.h,
                    active: s.id == active_screen,
                })
                .collect(),
            audio_available: cfg.audio && cfg!(feature = "audio"),
            recording: recorder.is_some(),
            tunnel: cfg.tunnel != crate::tunnel::TunnelPolicy::Off && !cfg.view_only,
        }))
        .await?;
    // Coordinate space the viewer currently maps its input against.
    let mut viewer_screen = (cur_w, cur_h);

    let (mut encoder, _decoder) = make_pair(codec);

    // H.264 incremental/region encode (proto v11): diff consecutive scaled
    // frames, skip identical ticks entirely, stream small dirty patches
    // through a second encoder context, full frames otherwise (first
    // frame, big changes, the 10 s beat). H.264-only: JPEG is
    // self-contained by design, AV1 pipelines its own window; recording
    // forces full frames (the MP4 muxer needs a uniform stream).
    let incremental = cfg.incremental_encode && codec == CodecId::H264;
    let region_max_frac = cfg.region_max_percent as f32 / 100.0;
    let mut prev_frame: Option<Frame> = None;
    let mut region_encoder: Option<Box<dyn VideoEncoder>> = None;
    let mut last_full = std::time::Instant::now();
    // Frames actually sent in the current stats window — guards the
    // adaptive controller's starvation heuristic against content-driven
    // low recv_fps (an idle screen receives nothing on a perfect link).
    let mut sent_since_stats: u32 = 0;
    let mut ft = FtEngine::new();
    // Folder sends queue their members here (path, rel path inside the
    // dropped folder): one file transfers at a time, the advance check
    // after every inbound message pulls the next offer.
    let mut send_queue: std::collections::VecDeque<(PathBuf, String)> = Default::default();
    let mut send_active: Option<u32> = None;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let mut terms: HashMap<u32, crate::pty::TermSession> = HashMap::new();
    #[allow(unused_mut)]
    let mut next_term_id: u32 = 1;

    // Host-side TCP tunnels (viewer-initiated, policy-checked on open).
    let mut tunnels: HashMap<u32, crate::tunnel::TunnelConn> = HashMap::new();

    let mut adaptive = AdaptiveQuality::new(
        cfg.adaptive_quality,
        cfg.fps,
        cfg.jpeg_quality,
        cfg.scale_percent,
    );
    let mut fps = adaptive.params().fps.max(1);
    let mut quality = adaptive.params().jpeg_quality;
    let mut scale = adaptive.params().scale_percent;

    // Tell the viewer where the adaptive-quality controller starts (also
    // covers the disabled case: `enabled = false` hides the tier UI).
    session
        .send_msg(&Message::QualityTier(message::QualityTier {
            tier: adaptive.tier() as u8,
            fps,
            jpeg_quality: quality,
            scale_percent: scale,
            enabled: adaptive.is_enabled(),
        }))
        .await?;

    let mut paused = false;
    let mut seq: u64 = 0;
    // Half-open link watchdog: the viewer pings every 5 s. If NOTHING
    // arrives for 60 s the link is dead (NAT timeout, cable pull) while
    // `send` keeps "succeeding" into the OS buffer — end the session
    // instead of streaming into a black hole forever.
    let mut last_inbound = std::time::Instant::now();

    // Cursor overlay state: the shape is pushed once per serial change,
    // the position only when it actually moves (keeps idle links quiet).
    let mut cursor_serial: Option<u64> = None;
    let mut last_cursor: Option<(i32, i32, bool)> = None;
    // A one-shot shape() failure (GetIconInfo can hiccup while the
    // pointer changes) used to be marked «seen» immediately and the
    // cursor went dark for the whole session — retry a few frames
    // before giving up.
    let mut shape_tries: u32 = 0;

    // Clipboard sync state (echo suppression). Markers are content hashes
    // so text and images share one mechanism.
    let mut clipboard = if cfg.clipboard_sync {
        ClipboardHandle::spawn()
    } else {
        None
    };
    let mut clip_sent: Option<u64> = None;
    let mut clip_applied: Option<u64> = None;
    let mut next_clip_xfer: u32 = 1;
    let mut clip_chunks = ChunkAssembler::default();

    // Audio stream (started/stopped via AudioControl from the viewer).
    #[cfg(feature = "audio")]
    let mut audio_stream: Option<crate::audio::HostAudioStream> = None;

    // Outbound queue (terminal output, engine replies, ...).
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();

    // Print channel (proto v12): one watcher per session scans the spool
    // dir and drives offer → accept → chunks → result through the same
    // outbound queue. Inbound Print replies are forwarded to it by the
    // loop below; at session teardown `print_replies` is dropped and the
    // watcher exits cooperatively, releasing any claimed document back
    // into the spool (Reply::Gone paths) — no abort, so a mid-job claim
    // is never orphaned.
    let print_replies = if cfg.print_redirect {
        let (r_tx, r_rx) = mpsc::unbounded_channel::<crate::print::PrintReply>();
        tokio::spawn(crate::print::run_spool_watcher(
            cfg.print_spool_dir.clone(),
            out_tx.clone(),
            r_rx,
            events.clone(),
        ));
        Some(r_tx)
    } else {
        None
    };
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(1000 / fps as u64));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut clip_ticker = tokio::time::interval(std::time::Duration::from_millis(1000));
    clip_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Host-side pipeline snapshot for the viewer's stats panel (proto
    // v10): encode/capture wall-time EWMAs + the fps we tick at.
    let mut stats_ticker = tokio::time::interval(std::time::Duration::from_secs(5));
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut encode_ms = 0.0_f32;
    let mut capture_ms = 0.0_f32;

    #[allow(unused_assignments)]
    let mut reason = String::from("session ended");

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if paused { continue; }

                // Cursor overlay: independent of the capture result, so the
                // pointer keeps tracking even while frames error out.
                // Positions are native streamed-screen pixels (the viewer
                // scales the whole frame to fit, so quality scaling does
                // not affect them).
                if let Some(pos) = cursor.poll() {
                    let (ox, oy) = capture.origin();
                    let (cx, cy) = (pos.x - ox, pos.y - oy);
                    if cursor_serial != Some(pos.serial) {
                        match cursor.shape(pos.serial) {
                            Some(sh) => {
                                session.send_msg(&Message::CursorShape(message::CursorShape {
                                    id: pos.serial,
                                    width: sh.width,
                                    height: sh.height,
                                    hotspot_x: sh.hotspot_x,
                                    hotspot_y: sh.hotspot_y,
                                    rgba: sh.rgba,
                                }))
                                .await?;
                                cursor_serial = Some(pos.serial);
                                shape_tries = 0;
                            }
                            None => {
                                shape_tries += 1;
                                if shape_tries >= 5 {
                                    // Give up on this serial: retrying
                                    // every frame would spam the wire
                                    // for genuinely missing shapes.
                                    cursor_serial = Some(pos.serial);
                                }
                            }
                        }
                    }
                    let next = (cx, cy, pos.visible);
                    if last_cursor.as_ref() != Some(&next) {
                        last_cursor = Some(next);
                        session.send_msg(&Message::CursorPos(message::CursorPos {
                            x: cx,
                            y: cy,
                            visible: pos.visible,
                            shape_id: pos.serial,
                        })).await?;
                    }
                }

                let t_capture = std::time::Instant::now();
                match capture.capture() {
                    Ok(frame) => {
                        capture_ms = ewma_ms(capture_ms, t_capture.elapsed().as_millis() as f32);
                        cur_w = frame.width;
                        cur_h = frame.height;
                        let frame = if scale < 100 {
                            resize_nearest(&frame, frame.width * scale as u32 / 100, frame.height * scale as u32 / 100)
                        } else { frame };
                        let t_encode = std::time::Instant::now();
                        let plan = if incremental {
                            incremental_plan(
                                prev_frame.as_ref(),
                                &frame,
                                region_max_frac,
                                recorder.is_none() && cfg.region_max_percent > 0,
                                last_full.elapsed() >= FULL_FRAME_BEAT,
                            )
                        } else {
                            IncrementalPlan::Full
                        };
                        match plan {
                            IncrementalPlan::Skip => {
                                // Pixel-identical screen: no encoder call,
                                // no wire traffic, no seq advance — the
                                // viewer keeps the last picture, the host
                                // CPU drops to the capture+diff cost.
                            }
                            IncrementalPlan::Region(rect) => {
                                let patch = frame.crop(rect.x, rect.y, rect.w, rect.h);
                                let region_enc =
                                    region_encoder.get_or_insert_with(|| make_encoder(codec));
                                match region_enc.encode(&patch, quality) {
                                    Ok(Some(data)) => {
                                        encode_ms = ewma_ms(
                                            encode_ms,
                                            t_encode.elapsed().as_millis() as f32,
                                        );
                                        seq += 1;
                                        sent_since_stats += 1;
                                        session
                                            .send_msg(&Message::VideoFrame(message::VideoFrame {
                                                seq,
                                                width: frame.width,
                                                height: frame.height,
                                                keyframe: false,
                                                codec,
                                                data,
                                                region: Some(rect),
                                            }))
                                            .await?;
                                        prev_frame = Some(frame);
                                    }
                                    Ok(None) => {
                                        // H.264 never pipelines, but keep the
                                        // EWMA honest if that ever changes.
                                        encode_ms = ewma_ms(
                                            encode_ms,
                                            t_encode.elapsed().as_millis() as f32,
                                        );
                                    }
                                    Err(e) => {
                                        // The patch path failed (a rebuild
                                        // hiccup): drop the reference frame —
                                        // the next tick re-baselines with a
                                        // full frame.
                                        let _ = events.send(HostEvent::Notice(format!(
                                            "region encode: {e}"
                                        )));
                                        prev_frame = None;
                                    }
                                }
                            }
                            IncrementalPlan::Full => {
                                match encoder.encode(&frame, quality) {
                                    Ok(Some(data)) => {
                                        encode_ms = ewma_ms(
                                            encode_ms,
                                            t_encode.elapsed().as_millis() as f32,
                                        );
                                        seq += 1;
                                        sent_since_stats += 1;
                                        last_full = std::time::Instant::now();
                                        let still_on = recorder
                                            .as_mut()
                                            .map(|rec| {
                                                rec.write(
                                                    std::time::Instant::now(),
                                                    &data,
                                                    frame.width,
                                                    frame.height,
                                                )
                                            })
                                            .unwrap_or(true);
                                        if !still_on {
                                            if let Some(mut rec) = recorder.take() {
                                                let why = rec
                                                    .last_error()
                                                    .unwrap_or("unknown error")
                                                    .to_string();
                                                let _ = rec.finish();
                                                let _ = events.send(HostEvent::Notice(format!(
                                                    "recording stopped: {why}"
                                                )));
                                            }
                                        }
                                        let msg = Message::VideoFrame(message::VideoFrame {
                                            seq,
                                            width: frame.width,
                                            height: frame.height,
                                            keyframe: encoder.codec() == CodecId::Jpeg,
                                            codec,
                                            data,
                                            region: None,
                                        });
                                        session.send_msg(&msg).await?;
                                        if incremental {
                                            prev_frame = Some(frame);
                                        }
                                    }
                                    Ok(None) => {
                                        // pipelined encoder warm-up (AV1): the
                                        // window is filling, skip this capture tick
                                        // without touching the wire or the recorder
                                        encode_ms = ewma_ms(
                                            encode_ms,
                                            t_encode.elapsed().as_millis() as f32,
                                        );
                                    }
                                    Err(e) => {
                                        let _ = events
                                            .send(HostEvent::Notice(format!("encode: {e}")));
                                        // Re-baseline from a clean full frame.
                                        prev_frame = None;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => { let _ = events.send(HostEvent::Notice(format!("capture: {e}"))); }
                }
            }
            // Periodic host-side pipeline snapshot (proto v10): the
            // viewer's stats panel shows how heavy capture+encode are on
            // the host and what fps the stream is actually targeting.
            _ = stats_ticker.tick() => {
                session
                    .send_msg(&Message::HostStats(message::HostStats {
                        encode_ms: encode_ms.round().clamp(0.0, u32::MAX as f32) as u32,
                        capture_ms: capture_ms.round().clamp(0.0, u32::MAX as f32) as u32,
                        target_fps: fps,
                    }))
                    .await?;
                // The starvation guard compares against the frames sent in
                // THIS window; a fresh window starts empty.
                sent_since_stats = 0;
            }
            _ = clip_ticker.tick() => {
                if last_inbound.elapsed() > std::time::Duration::from_secs(60) {
                    reason = "viewer silent: connection lost".into();
                    break;
                }
                // Host → viewer clipboard push with echo suppression: skip
                // content we sent ourselves earlier or applied from the viewer.
                if let Some(clip) = &mut clipboard {
                    clip.request_get();
                    while let Some(content) = clip.poll() {
                        let hash = hash_clip(&content);
                        if Some(hash) == clip_sent || Some(hash) == clip_applied {
                            continue;
                        }
                        match content {
                            ClipContent::Text(text) => {
                                if text.len() > CLIPBOARD_CHUNKED_MAX_BYTES {
                                    tracing::debug!(target: "opacusr",
                                        "clipboard text too large, dropped");
                                    continue;
                                }
                                clip_sent = Some(hash);
                                if text.len() <= CLIPBOARD_MAX_BYTES {
                                    session.send_msg(&Message::ClipboardText(
                                        message::ClipboardText { text },
                                    ))
                                    .await?;
                                } else {
                                    // Oversized text rides the chunked path
                                    // (proto v8) instead of being dropped.
                                    send_clipboard_chunked(
                                        session,
                                        next_clip_xfer,
                                        message::ClipboardKind::Text,
                                        0,
                                        0,
                                        text.as_bytes(),
                                    )
                                    .await?;
                                    next_clip_xfer = next_clip_xfer.wrapping_add(1);
                                }
                            }
                            ClipContent::Image { width, height, rgba } => {
                                // Encoding happens only for *new* content —
                                // suppressed copies cost one hash, not one PNG.
                                let Some(png) = opacusr_input::clipboard::encode_png(
                                    width, height, &rgba,
                                ) else {
                                    continue;
                                };
                                if png.len() > CLIPBOARD_CHUNKED_MAX_BYTES {
                                    tracing::debug!(target: "opacusr",
                                        "clipboard image too large after encode, dropped");
                                    continue;
                                }
                                clip_sent = Some(hash);
                                if png.len() <= CLIPBOARD_IMAGE_MAX_PNG_BYTES {
                                    session.send_msg(&Message::ClipboardImage(
                                        message::ClipboardImage { width, height, png },
                                    ))
                                    .await?;
                                } else {
                                    // Big screenshots ride the chunked path
                                    // (proto v8) instead of being dropped.
                                    send_clipboard_chunked(
                                        session,
                                        next_clip_xfer,
                                        message::ClipboardKind::Image,
                                        width,
                                        height,
                                        &png,
                                    )
                                    .await?;
                                    next_clip_xfer = next_clip_xfer.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
            }
            Some(cmd) = commands.recv(), if !commands.is_closed() => {
                match cmd {
                    HostCommand::SendFile(path) => {
                        if cfg.view_only {
                            let _ = events.send(HostEvent::Notice(
                                "view-only session: sending files is disabled".into(),
                            ));
                            continue;
                        }
                        if path.is_dir() {
                            // Folder send: walk the tree, queue every file
                            // with its position inside the folder, start
                            // the first one — the inbound-message advance
                            // check pulls the rest.
                            match opacusr_transport::ft::walk_folder(&path) {
                                Ok(files) if !files.is_empty() => {
                                    let mut it = files.into_iter();
                                    let (p0, r0) = it.next().expect("non-empty");
                                    send_queue.extend(it);
                                    match ft.start_push_rel(&p0, Some(&r0)) {
                                        Ok(Message::FtOffer(offer)) => {
                                            send_active = Some(offer.id);
                                            let _ = events.send(HostEvent::Notice(format!(
                                                "sending {} to the viewer…",
                                                r0
                                            )));
                                            session.send_msg(&Message::FtOffer(offer)).await?;
                                        }
                                        Ok(_) => {}
                                        Err(e) => {
                                            send_queue.clear();
                                            let _ = events.send(HostEvent::Notice(format!(
                                                "send file: {e}"
                                            )));
                                        }
                                    }
                                }
                                Ok(_) => {
                                    let _ = events
                                        .send(HostEvent::Notice("в папке нет файлов".into()));
                                }
                                Err(e) => {
                                    let _ = events
                                        .send(HostEvent::Notice(format!("send file: {e}")));
                                }
                            }
                        } else {
                            match ft.start_push(&path) {
                                Ok(Message::FtOffer(offer)) => {
                                    let _ = events.send(HostEvent::Notice(format!(
                                        "sending {} to the viewer…",
                                        path.display()
                                    )));
                                    session.send_msg(&Message::FtOffer(offer)).await?;
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    let _ = events.send(HostEvent::Notice(format!(
                                        "send file: {e}"
                                    )));
                                }
                            }
                        }
                    }
                }
            }
            msg = session.recv_msg() => {
                last_inbound = std::time::Instant::now();
                match msg? {
                    Message::MouseMove(m) => {
                        if cfg.view_only { continue; }
                        let (x, y) = rescale(m.x, m.y, viewer_screen.0, viewer_screen.1, cur_w, cur_h);
                        let _ = injector.mouse_move(x, y);
                    }
                    Message::MouseButton(m) => {
                        if cfg.view_only { continue; }
                        let (x, y) = rescale(m.x, m.y, viewer_screen.0, viewer_screen.1, cur_w, cur_h);
                        let _ = injector.mouse_button(x, y, m.button, m.down);
                    }
                    Message::MouseWheel(w) => {
                        if cfg.view_only { continue; }
                        let _ = injector.wheel(w.dx, w.dy);
                    }
                    Message::KeyEvent(k) => {
                        if cfg.view_only { continue; }
                        if let Err(e) = injector.key(k.key, k.mods, k.down) {
                            tracing::debug!(target: "opacusr", "key injection: {e}");
                        }
                    }
                    Message::TextInput(t) => {
                        if cfg.view_only { continue; }
                        let _ = injector.text(&t.text);
                    }
                    Message::ChatMessage(c) => {
                        let _ = events.send(HostEvent::Chat(c.text));
                    }
                    Message::ClipboardText(c) => {
                        if c.text.len() > CLIPBOARD_MAX_BYTES {
                            tracing::debug!(target: "opacusr", "clipboard text too large, dropped");
                            continue;
                        }
                        let content = ClipContent::Text(c.text.clone());
                        set_clipboard(&c.text);
                        let hash = hash_clip(&content);
                        clip_applied = Some(hash);
                        clip_sent = Some(hash);
                    }
                    Message::ClipboardImage(c) => {
                        if c.png.len() > CLIPBOARD_IMAGE_MAX_PNG_BYTES {
                            tracing::debug!(target: "opacusr", "clipboard image too large, dropped");
                            continue;
                        }
                        match opacusr_input::clipboard::decode_png(&c.png) {
                            Some((width, height, rgba)) => {
                                let content = ClipContent::Image {
                                    width,
                                    height,
                                    rgba: rgba.clone(),
                                };
                                set_clipboard_image(width, height, &rgba);
                                let hash = hash_clip(&content);
                                clip_applied = Some(hash);
                                clip_sent = Some(hash);
                            }
                            None => {
                                tracing::debug!(target: "opacusr",
                                    "malformed clipboard image, dropped");
                            }
                        }
                    }
                    Message::ClipboardBegin(b) => {
                        let kind = match b.kind {
                            message::ClipboardKind::Text => ChunkKind::Text,
                            message::ClipboardKind::Image => ChunkKind::Image,
                        };
                        if let Err(e) = clip_chunks.begin(
                            kind, b.width, b.height, b.total_len, b.chunk_size,
                        ) {
                            tracing::debug!(target: "opacusr",
                                "clipboard transfer rejected: {e}");
                        }
                    }
                    Message::ClipboardChunk(c) => {
                        match clip_chunks.chunk(c.seq, &c.data) {
                            Ok(Some(payload)) => {
                                apply_clipboard_payload(&mut clip_applied, &mut clip_sent, payload);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::debug!(target: "opacusr",
                                    "clipboard chunk dropped: {e}");
                            }
                        }
                    }
                    Message::QualitySet(q) => {
                        // A manual setting wins for the rest of the session.
                        adaptive.manual_override();
                        let old_fps = fps;
                        fps = q.fps.max(1);
                        quality = q.jpeg_quality.clamp(1, 100);
                        scale = q.scale_percent.clamp(10, 100);
                        if fps != old_fps {
                            ticker = tokio::time::interval(std::time::Duration::from_millis(1000 / fps as u64));
                            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                        }
                        // Tell the viewer adaptation is off (hides the tier
                        // badge in the UI).
                        session
                            .send_msg(&Message::QualityTier(message::QualityTier {
                                tier: 0,
                                fps,
                                jpeg_quality: quality,
                                scale_percent: scale,
                                enabled: false,
                            }))
                            .await?;
                    }
                    Message::LinkStats(s) => {
                        // Content-driven recv_fps guard: when the host itself
                        // streamed only a few frames in this stats window (a
                        // static screen under the incremental encode), a low
                        // recv_fps says nothing about the link — neutralize
                        // the starvation heuristic instead of downgrading on
                        // an idle desktop.
                        let sent_fps = sent_since_stats / 5;
                        let recv_fps = if s.recv_fps > 0
                            && s.recv_fps < crate::adaptive::STARVED_FPS
                            && sent_fps < u32::from(crate::adaptive::STARVED_FPS)
                        {
                            0
                        } else {
                            s.recv_fps
                        };
                        if let Some(p) = adaptive.on_link_stats(s.rtt_ms, recv_fps, s.jitter_ms) {
                            let old_fps = fps;
                            fps = p.fps.max(1);
                            quality = p.jpeg_quality;
                            scale = p.scale_percent;
                            if fps != old_fps {
                                ticker = tokio::time::interval(std::time::Duration::from_millis(1000 / fps as u64));
                                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                            }
                            tracing::debug!(target: "opacusr",
                                "adaptive tier {} → fps {fps} quality {quality} scale {scale}%",
                                adaptive.tier());
                            // Surface the new tier in the viewer UI.
                            session
                                .send_msg(&Message::QualityTier(message::QualityTier {
                                    tier: adaptive.tier() as u8,
                                    fps,
                                    jpeg_quality: quality,
                                    scale_percent: scale,
                                    enabled: true,
                                }))
                                .await?;
                        }
                    }
                    Message::AdaptiveQuality(on) => {
                        // The «Авто» preset (true): hand control back to the
                        // controller after a manual setting and jump straight
                        // to the CURRENT tier's parameters — the next LinkStats
                        // (up to 5 s away) must not keep the manual shape on
                        // the wire while the UI already shows «Авто».
                        if on {
                            if adaptive.re_enable() {
                                let p = adaptive.params();
                                let old_fps = fps;
                                fps = p.fps.max(1);
                                quality = p.jpeg_quality;
                                scale = p.scale_percent;
                                if fps != old_fps {
                                    ticker = tokio::time::interval(std::time::Duration::from_millis(
                                        1000 / fps as u64,
                                    ));
                                    ticker.set_missed_tick_behavior(
                                        tokio::time::MissedTickBehavior::Skip,
                                    );
                                }
                                tracing::debug!(target: "opacusr",
                                    "adaptive re-enabled by viewer → tier {} fps {fps} quality {quality} scale {scale}%",
                                    adaptive.tier());
                                session
                                    .send_msg(&Message::QualityTier(message::QualityTier {
                                        tier: adaptive.tier() as u8,
                                        fps,
                                        jpeg_quality: quality,
                                        scale_percent: scale,
                                        enabled: true,
                                    }))
                                    .await?;
                            } else {
                                // The host config disabled adaptation for this
                                // session: confirm the disabled state so the
                                // viewer UI reverts the preset instead of
                                // waiting for a tier that never comes.
                                session
                                    .send_msg(&Message::QualityTier(message::QualityTier {
                                        tier: 0,
                                        fps,
                                        jpeg_quality: quality,
                                        scale_percent: scale,
                                        enabled: false,
                                    }))
                                    .await?;
                            }
                        } else {
                            // «Авто» off — same contract as a manual QualitySet.
                            adaptive.manual_override();
                            session
                                .send_msg(&Message::QualityTier(message::QualityTier {
                                    tier: 0,
                                    fps,
                                    jpeg_quality: quality,
                                    scale_percent: scale,
                                    enabled: false,
                                }))
                                .await?;
                        }
                    }
                    Message::SelectScreen(sel) => {
                        match capture.select_screen(sel.id) {
                            Ok(true) => {
                                let (w, h) = capture.size().unwrap_or((1280, 720));
                                cur_w = w;
                                cur_h = h;
                                viewer_screen = (w, h);
                                injector.set_viewport(w, h);
                                // Multi-monitor Wayland: re-point the uinput
                                // injector at the newly selected output (no-op
                                // on every other backend).
                                injector.set_output_mapping(capture.output_mapping());
                                // The viewer rescales from frame dims, and the
                                // next frame carries the new resolution; the
                                // H.264 encoder re-initialises itself on size
                                // change, JPEG is per-frame.
                                tracing::info!(target: "opacusr", "switched to screen {}", sel.id);
                            }
                            Ok(false) => {}
                            Err(e) => {
                                let _ = events.send(HostEvent::Notice(format!("screen switch: {e}")));
                            }
                        }
                    }
                    Message::AudioControl(ac) => {
                        #[cfg(feature = "audio")]
                        if cfg.audio {
                            match (ac.enable, audio_stream.is_some()) {
                                (true, false) => {
                                    // Packet pump: number AudioFrames and
                                    // push them onto the outbound queue.
                                    let (pkt_tx, mut pkt_rx) =
                                        mpsc::unbounded_channel::<Vec<u8>>();
                                    let out = out_tx.clone();
                                    tokio::spawn(async move {
                                        let mut seq: u32 = 0;
                                        while let Some(data) = pkt_rx.recv().await {
                                            seq = seq.wrapping_add(1);
                                            if out
                                                .send(Message::AudioFrame(
                                                    message::AudioFrame { seq, data },
                                                ))
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    });
                                    match crate::audio::HostAudioStream::start(
                                        &cfg.audio_device,
                                        pkt_tx,
                                    ) {
                                        Ok(s) => {
                                            let _ = events.send(HostEvent::Notice(
                                                "audio streaming started".into(),
                                            ));
                                            audio_stream = Some(s);
                                        }
                                        Err(e) => {
                                            let _ = events
                                                .send(HostEvent::Notice(format!("audio: {e}")));
                                        }
                                    }
                                }
                                (false, true) => {
                                    if let Some(s) = audio_stream.as_mut() {
                                        s.stop();
                                    }
                                    audio_stream = None;
                                    let _ = events
                                        .send(HostEvent::Notice("audio streaming stopped".into()));
                                }
                                _ => {}
                            }
                        } else if ac.enable {
                            let _ = events.send(HostEvent::Notice(
                                "audio requested but disabled in agent.toml".into(),
                            ));
                        }
                        #[cfg(not(feature = "audio"))]
                        {
                            let _ = ac;
                            let _ = events.send(HostEvent::Notice(
                                "audio requested but this build has no audio feature".into(),
                            ));
                        }
                    }
                    Message::Pause(p) => paused = p,
                    Message::Ping(n) => session.send_msg(&Message::Pong(n)).await?,
                    // Print-channel replies (proto v12): forwarded to the
                    // spool watcher. Allowed in view-only sessions too —
                    // printing pushes TO the viewer.
                    Message::PrintAccept(a) => {
                        if let Some(tx) = &print_replies {
                            let _ = tx.send(crate::print::PrintReply::Accept(a.id));
                        }
                    }
                    Message::PrintResult(r) => {
                        if let Some(tx) = &print_replies {
                            let _ = tx.send(crate::print::PrintReply::Result(r));
                        }
                    }
                    Message::PrintCancel(c) => {
                        if let Some(tx) = &print_replies {
                            let _ = tx.send(crate::print::PrintReply::Cancel(c));
                        }
                    }
                    Message::Bye(_) => { reason = "viewer disconnected".into(); break; }
                    other => {
                        // File transfer + terminal messages.
                        if cfg.view_only {
                            reject_view_only(&other, session).await?;
                            continue;
                        }
                        let (mut replies, ft_events) = ft.on_message(&other, &cfg.download_dir, cfg.auto_accept_files);
                        for ev in ft_events {
                            let _ = events.send(HostEvent::Ft(ev));
                        }
                        for r in replies.drain(..) {
                            session.send_msg(&r).await?;
                        }
                        // Our outgoing pushes advance after every message.
                        for r in ft.pump() {
                            session.send_msg(&r).await?;
                        }
                        // Folder send queue: when the active member
                        // vanished (completed, rejected, cancelled, read
                        // error), start the next queued file.
                        if let Some(id) = send_active {
                            if !ft.has_outgoing(id) {
                                send_active = None;
                            }
                        }
                        if send_active.is_none() {
                            if let Some((path, rel)) = send_queue.pop_front() {
                                match ft.start_push_rel(&path, Some(&rel)) {
                                    Ok(Message::FtOffer(offer)) => {
                                        send_active = Some(offer.id);
                                        session.send_msg(&Message::FtOffer(offer)).await?;
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        let _ = events.send(HostEvent::Notice(format!(
                                            "send file: {e}"
                                        )));
                                    }
                                }
                            }
                        }

                        // Tunnel forwarding (all platforms; tokio TCP is
                        // available everywhere). Runs after the ft engine,
                        // which ignores tunnel messages.
                        match &other {
                            Message::TunnelOpen(t) => {
                                // Hard cap per session: an authenticated
                                // viewer used to be able to open thousands
                                // of tunnels (each = a socket + a pump
                                // task) and exhaust the host. 64 is far
                                // above any legitimate use.
                                if tunnels.len() >= 64 {
                                    session
                                        .send_msg(&Message::TunnelOpened(
                                            message::TunnelOpened {
                                                id: t.id,
                                                ok: false,
                                                error: Some(
                                                    "too many open tunnels (64 limit)".into(),
                                                ),
                                            },
                                        ))
                                        .await?;
                                    continue;
                                }
                                let (reply, conn) = crate::tunnel::TunnelConn::open(
                                    t.id,
                                    &t.host,
                                    t.port,
                                    cfg.tunnel,
                                    out_tx.clone(),
                                )
                                .await;
                                if reply.ok {
                                    let _ = events.send(HostEvent::Notice(format!(
                                        "tunnel #{} opened → {}:{}",
                                        t.id, t.host, t.port
                                    )));
                                    tunnels.insert(t.id, conn.expect("ok reply carries a conn"));
                                } else {
                                    let _ = events.send(HostEvent::Notice(format!(
                                        "tunnel #{} refused: {}",
                                        t.id,
                                        reply.error.as_deref().unwrap_or("?")
                                    )));
                                }
                                session.send_msg(&Message::TunnelOpened(reply)).await?;
                            }
                            Message::TunnelData(t) => {
                                if let Some(c) = tunnels.get(&t.id) {
                                    if !c.send(&t.data) {
                                        // Viewer pumped faster than the target
                                        // consumes: bounded-queue overflow →
                                        // close the tunnel (see TunnelConn).
                                        let id = t.id;
                                        if let Some(c) = tunnels.remove(&id) {
                                            c.abort();
                                        }
                                        session
                                            .send_msg(&Message::TunnelClose(
                                                message::TunnelClose { id },
                                            ))
                                            .await?;
                                    }
                                }
                            }
                            Message::TunnelClose(t) => {
                                if let Some(c) = tunnels.remove(&t.id) {
                                    c.abort();
                                }
                            }
                            _ => {}
                        }

                        // Process/task control (proto v16). Desktop hosts
                        // enumerate and kill — the enumeration takes ~1 s
                        // (two sysinfo refreshes with a CPU delta window),
                        // so it runs on a blocking thread and replies
                        // through the outbound queue; the session loop
                        // never stalls. Mobile hosts have no authority
                        // over other processes: a graceful refusal.
                        match &other {
                            Message::ProcListRequest => {
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                {
                                    let tx = out_tx.clone();
                                    // spawn_blocking: enumeration sleeps
                                    // 600 ms inside the CPU delta window —
                                    // blocking work never rides an async
                                    // worker (see procs.rs).
                                    tokio::task::spawn_blocking(move || {
                                        let (ok, error, entries) =
                                            match crate::procs::list_processes() {
                                                Ok(v) => (true, None, v),
                                                Err(e) => (false, Some(e), Vec::new()),
                                            };
                                        let _ = tx.send(Message::ProcList(
                                            message::ProcList { ok, error, entries },
                                        ));
                                    });
                                }
                                #[cfg(any(target_os = "android", target_os = "ios"))]
                                {
                                    session
                                        .send_msg(&Message::ProcList(message::ProcList {
                                            ok: false,
                                            error: Some("process control is desktop-only".into()),
                                            entries: Vec::new(),
                                        }))
                                        .await?;
                                }
                            }
                            Message::ProcKill(k) => {
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                {
                                    let (ok, error) = match crate::procs::kill_process(k.pid) {
                                        Ok(()) => (true, None),
                                        Err(e) => (false, Some(e)),
                                    };
                                    let _ = events.send(HostEvent::Notice(format!(
                                        "process kill pid {}: {}",
                                        k.pid,
                                        if ok {
                                            "kill requested".to_string()
                                        } else {
                                            error.clone().unwrap_or_else(|| "failed".into())
                                        }
                                    )));
                                    session
                                        .send_msg(&Message::ProcKillResult(
                                            message::ProcKillResult {
                                                pid: k.pid,
                                                ok,
                                                error,
                                            },
                                        ))
                                        .await?;
                                }
                                #[cfg(any(target_os = "android", target_os = "ios"))]
                                {
                                    session
                                        .send_msg(&Message::ProcKillResult(
                                            message::ProcKillResult {
                                                pid: k.pid,
                                                ok: false,
                                                error: Some(
                                                    "process control is desktop-only".into(),
                                                ),
                                            },
                                        ))
                                        .await?;
                                }
                            }
                            // Wake-on-LAN relay (proto v17). Three small
                            // broadcast datagrams with 100 ms pauses —
                            // the send runs on a blocking thread and
                            // replies through the outbound queue; the
                            // session loop never stalls. Mobile hosts
                            // stay out of the relay business: the same
                            // graceful refusal the process channel
                            // gives.
                            Message::WolSend(w) => {
                                let _ = &w;
                                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                                {
                                    let tx = out_tx.clone();
                                    let mac = w.mac.clone();
                                    let port = w.port;
                                    let bcast = w.bcast.clone();
                                    // spawn_blocking: send_wol sleeps
                                    // 100 ms between repeats — blocking
                                    // work never rides an async worker.
                                    tokio::task::spawn_blocking(move || {
                                        let (ok, error) = match crate::wol::send_wol(
                                            &mac,
                                            port,
                                            bcast.as_deref(),
                                        ) {
                                            Ok(()) => (true, None),
                                            Err(e) => (false, Some(e)),
                                        };
                                        let _ = tx.send(Message::WolResult(
                                            message::WolResult { ok, error },
                                        ));
                                    });
                                }
                                #[cfg(any(target_os = "android", target_os = "ios"))]
                                {
                                    session
                                        .send_msg(&Message::WolResult(message::WolResult {
                                            ok: false,
                                            error: Some("wake-on-LAN is desktop-only".into()),
                                        }))
                                        .await?;
                                }
                            }
                            _ => {}
                        }

                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        match other {
                            Message::TermOpen(t) => {
                                let id = next_term_id;
                                next_term_id += 1;
                                let (res, opened, out_rx_term) =
                                    crate::pty::TermSession::spawn(id, t.rows, t.cols, None);
                                match res {
                                    Ok(term) => {
                                        let tx = out_tx.clone();
                                        tokio::spawn(async move {
                                            let mut out_rx_term = out_rx_term;
                                            while let Some(mut data) = out_rx_term.recv().await {
                                                data.id = id;
                                                if tx.send(Message::TermData(data)).is_err() { break; }
                                            }
                                        });
                                        terms.insert(id, term);
                                    }
                                    Err(_) => { /* reply already carries the error */ }
                                }
                                session.send_msg(&Message::TermOpened(opened)).await?;
                            }
                            Message::TermData(t) => {
                                if let Some(term) = terms.get(&t.id) {
                                    if let Err(e) = term.write(&t.data) {
                                        let _ = events.send(HostEvent::Notice(format!("term write: {e}")));
                                    }
                                }
                            }
                            Message::TermResize(t) => {
                                if let Some(term) = terms.get(&t.id) {
                                    let _ = term.resize(t.rows, t.cols);
                                }
                            }
                            Message::TermClose(t) => {
                                if let Some(term) = terms.remove(&t.id) {
                                    term.kill();
                                }
                            }
                            _ => {}
                        }

                    }
                }
            }
            Some(msg) = out_rx.recv() => {
                session.send_msg(&msg).await?;
            }
        }
    }

    // Cleanup terminals and tunnels.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    for (_, t) in terms.drain() {
        t.kill();
    }
    for (_, c) in tunnels.drain() {
        c.abort();
    }
    // The print watcher exits cooperatively when this sender drops (any
    // mid-job claim is released on its Reply::Gone paths).
    drop(print_replies);
    Ok(reason)
}

/// Explicit refusals for control operations in a view-only session.
async fn reject_view_only(
    msg: &Message,
    session: &mut SecureSession,
) -> Result<(), TransportError> {
    match msg {
        Message::FtOffer(o) => {
            session
                .send_msg(&Message::FtReject(message::FtReject {
                    id: o.id,
                    reason: "view-only session: file transfer is disabled".into(),
                }))
                .await
        }
        Message::TermOpen(t) => {
            session
                .send_msg(&Message::TermOpened(message::TermOpened {
                    id: t.id,
                    ok: false,
                    error: Some("view-only session: terminal is disabled".into()),
                    shell: String::new(),
                }))
                .await
        }
        Message::TunnelOpen(t) => {
            session
                .send_msg(&Message::TunnelOpened(message::TunnelOpened {
                    id: t.id,
                    ok: false,
                    error: Some("view-only session: tunneling is disabled".into()),
                }))
                .await
        }
        Message::ProcListRequest => {
            session
                .send_msg(&Message::ProcList(message::ProcList {
                    ok: false,
                    error: Some("view-only session: process control is disabled".into()),
                    entries: Vec::new(),
                }))
                .await
        }
        Message::ProcKill(k) => {
            session
                .send_msg(&Message::ProcKillResult(message::ProcKillResult {
                    pid: k.pid,
                    ok: false,
                    error: Some("view-only session: process control is disabled".into()),
                }))
                .await
        }
        Message::WolSend(_) => {
            session
                .send_msg(&Message::WolResult(message::WolResult {
                    ok: false,
                    error: Some("view-only session: wake-on-LAN is disabled".into()),
                }))
                .await
        }
        _ => Ok(()),
    }
}

/// Map viewer coordinates (reported-resolution space) onto the current
/// physical screen size.
fn rescale(x: u32, y: u32, aw: u32, ah: u32, cw: u32, ch: u32) -> (u32, u32) {
    if aw == 0 || ah == 0 || (aw == cw && ah == ch) {
        return (x, y);
    }
    (
        ((x as u64 * cw as u64) / aw as u64) as u32,
        ((y as u64 * ch as u64) / ah as u64) as u32,
    )
}

/// EWMA of a millisecond timing sample (α = 1/8): smooths the per-frame
/// encode/capture wall time enough to report stable numbers in
/// `HostStats` without reacting to single hiccups. The first sample
/// initializes the average (acc starts at 0, but a genuine 0 ms sample
/// just keeps it there).
fn ewma_ms(acc: f32, sample: f32) -> f32 {
    if acc <= 0.0 {
        sample
    } else {
        acc + (sample - acc) / 8.0
    }
}

fn set_clipboard(text: &str) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        match arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())) {
            Ok(_) => {}
            Err(e) => tracing::debug!(target: "opacusr", "clipboard set failed: {e}"),
        }
    }
}

/// Place a decoded RGBA image on the host clipboard (best effort).
fn set_clipboard_image(width: u32, height: u32, rgba: &[u8]) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        match arboard::Clipboard::new().and_then(|mut c| {
            c.set_image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: std::borrow::Cow::Borrowed(rgba),
            })
        }) {
            Ok(_) => {}
            Err(e) => tracing::debug!(target: "opacusr", "clipboard image set failed: {e}"),
        }
    }
    #[allow(unused_variables)]
    let _ = (width, height, rgba);
}

#[cfg(test)]
mod codec_choice_tests {
    use super::*;

    #[test]
    fn parse_knows_av1() {
        assert_eq!(CodecChoice::parse("av1"), CodecChoice::Av1);
        assert_eq!(CodecChoice::parse(" AV1 "), CodecChoice::Av1);
        assert_eq!(CodecChoice::parse("h264"), CodecChoice::H264);
        assert_eq!(CodecChoice::parse("h.264"), CodecChoice::H264);
        assert_eq!(CodecChoice::parse("jpeg"), CodecChoice::Jpeg);
        assert_eq!(CodecChoice::parse("vp9"), CodecChoice::Auto);
        assert_eq!(CodecChoice::parse(""), CodecChoice::Auto);
    }

    #[test]
    fn resolve_matches_built_features() {
        // the reference build has both h264 and av1 features on
        if opacusr_codec::H264_AVAILABLE {
            assert_eq!(CodecChoice::Auto.resolve(), CodecId::H264);
            assert_eq!(CodecChoice::H264.resolve(), CodecId::H264);
        } else {
            assert_eq!(CodecChoice::Auto.resolve(), CodecId::Jpeg);
        }
        if opacusr_codec::AV1_AVAILABLE {
            assert_eq!(CodecChoice::Av1.resolve(), CodecId::Av1);
        } else {
            // explicit codec missing from the build falls back like auto
            assert_eq!(CodecChoice::Av1.resolve(), CodecChoice::Auto.resolve());
        }
        assert_eq!(CodecChoice::Jpeg.resolve(), CodecId::Jpeg);
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;

    /// Solid frame with one colored rectangle painted over it.
    fn frame_with_rect(
        w: u32,
        h: u32,
        rect: Option<(u32, u32, u32, u32)>,
        color: [u8; 4],
    ) -> Frame {
        let mut rgba = vec![16u8; (w * h * 4) as usize];
        if let Some((rx, ry, rw, rh)) = rect {
            for y in ry..(ry + rh).min(h) {
                for x in rx..(rx + rw).min(w) {
                    let off = ((y * w + x) * 4) as usize;
                    rgba[off..off + 4].copy_from_slice(&color);
                }
            }
        }
        Frame::new(w, h, rgba)
    }

    #[test]
    fn first_frame_is_always_full() {
        let f = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        assert_eq!(
            incremental_plan(None, &f, 0.25, true, false),
            IncrementalPlan::Full
        );
    }

    #[test]
    fn identical_frame_skips_the_tick() {
        let f = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        assert_eq!(
            incremental_plan(Some(&f), &f, 0.25, true, false),
            IncrementalPlan::Skip
        );
    }

    #[test]
    fn small_dirty_area_uses_a_region() {
        let base = frame_with_rect(1280, 720, None, [0, 0, 0, 0]);
        // One 32×32 block of 921600 px ≈ 0.14 % — well under any cap.
        let next = frame_with_rect(1280, 720, Some((600, 400, 8, 8)), [255, 0, 0, 255]);
        match incremental_plan(Some(&base), &next, 0.25, true, false) {
            IncrementalPlan::Region(rect) => {
                assert_eq!((rect.x, rect.y, rect.w, rect.h), (576, 384, 32, 32));
            }
            other => panic!("expected a region patch, got {other:?}"),
        }
    }

    #[test]
    fn big_dirty_area_falls_back_to_full() {
        let base = frame_with_rect(320, 200, None, [0, 0, 0, 0]);
        // Two thirds of the picture — over the 25 % cap.
        let next = frame_with_rect(320, 200, Some((0, 0, 320, 140)), [255, 0, 0, 255]);
        assert_eq!(
            incremental_plan(Some(&base), &next, 0.25, true, false),
            IncrementalPlan::Full
        );
    }

    #[test]
    fn beat_due_forces_full_even_for_tiny_changes() {
        let base = frame_with_rect(1280, 720, None, [0, 0, 0, 0]);
        let next = frame_with_rect(1280, 720, Some((0, 0, 8, 8)), [255, 0, 0, 255]);
        assert_eq!(
            incremental_plan(Some(&base), &next, 0.25, true, true),
            IncrementalPlan::Full
        );
    }

    #[test]
    fn regions_disabled_routes_everything_to_full() {
        let base = frame_with_rect(1280, 720, None, [0, 0, 0, 0]);
        let next = frame_with_rect(1280, 720, Some((0, 0, 8, 8)), [255, 0, 0, 255]);
        // recording active / region_max_percent = 0: still skips identical
        // ticks, but never streams patches.
        assert_eq!(
            incremental_plan(Some(&base), &next, 0.25, false, false),
            IncrementalPlan::Full
        );
        assert_eq!(
            incremental_plan(Some(&base), &base.clone(), 0.25, false, false),
            IncrementalPlan::Skip
        );
    }

    #[test]
    fn zero_cap_disables_regions() {
        let base = frame_with_rect(1280, 720, None, [0, 0, 0, 0]);
        let next = frame_with_rect(1280, 720, Some((0, 0, 8, 8)), [255, 0, 0, 255]);
        assert_eq!(
            incremental_plan(Some(&base), &next, 0.0, true, false),
            IncrementalPlan::Full
        );
    }
}
