//! The viewer session: establishes the connection (signaling → WebRTC with
//! TCP-relay fallback, or direct LAN TCP), performs the password handshake
//! and runs the message pump. Control happens through [`Command`]s, output
//! through [`ClientEvent`]s — a shape designed for GUI event loops.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use opacusr_capture::Frame;
use opacusr_codec::{make_decoder, make_pair, CodecError, VideoDecoder};
use opacusr_crypto::IdentityKeypair;
use opacusr_input::clipboard::{
    hash_clip, ChunkAssembler, ChunkKind, ChunkPayload, ClipContent, ClipboardHandle,
    CLIPBOARD_CHUNK_SIZE, CLIPBOARD_IMAGE_MAX_PNG_BYTES,
};
use opacusr_proto::message::{self, ByeReason, CodecId};
use opacusr_proto::signal::*;
use opacusr_proto::{Message, PeerId, Platform};
use opacusr_transport::auth::viewer_handshake;
use opacusr_transport::ft::{FtEngine, FtEvent};
use opacusr_transport::relay::{RelayRole, RelayTransport};
use opacusr_transport::secure::SecureSession;
use opacusr_transport::signaling::SignalingClient;
use opacusr_transport::tcp::TcpTransport;
// WebRTC transport: not compiled for iOS (the webrtc → webrtc-util →
// nix 0.26 chain references `libc::sockaddr_ctl`, absent there — see
// opacusr-transport/Cargo.toml). iOS sessions ride the TCP relay
// (`TransportChoice::Auto` degrades) or LAN-direct TCP.
#[cfg(not(target_os = "ios"))]
use opacusr_transport::webrtc::{
    accept_answer, create_channels, make_offer, new_peer_connection, RTCDataChannel,
    RTCPeerConnection, WebRtcConfig, WebRtcTransport,
};
use opacusr_transport::TransportError;

/// Which wire to try for a server-mediated session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportChoice {
    /// Try WebRTC first, fall back to the TCP relay.
    Auto,
    WebRtcOnly,
    RelayOnly,
}

/// Commands the UI sends into the running session.
#[derive(Debug)]
pub enum Command {
    MouseMove {
        x: u32,
        y: u32,
    },
    MouseButton {
        x: u32,
        y: u32,
        button: message::MouseButtonId,
        down: bool,
    },
    MouseWheel {
        x: u32,
        y: u32,
        dx: i32,
        dy: i32,
    },
    KeyEvent {
        key: message::OpKey,
        mods: u8,
        down: bool,
    },
    TextInput {
        text: String,
    },
    Chat(String),
    SendClipboard(String),
    /// Switch the streamed host monitor (id from `Connected.screens`).
    SelectScreen(u32),
    /// Enable/disable live clipboard synchronization (both directions).
    ClipboardSync(bool),
    /// Request the host to start/stop audio streaming.
    Audio(bool),
    /// Viewer-local audio gain 0.0..=1.0 — applied in the playback
    /// callback client-side, no wire traffic. Accepted (and no-oped) on
    /// builds without the audio feature.
    AudioVolume(f32),
    /// Viewer-local mute — applied in the playback callback client-side,
    /// no wire traffic. Accepted (and no-oped) on builds without the
    /// audio feature.
    AudioMute(bool),
    Quality {
        fps: u8,
        jpeg_quality: u8,
        scale_percent: u16,
    },
    /// Hand streaming quality back to the host's adaptive controller
    /// (`true`, the «Авто» preset undoes a previous manual setting) or
    /// disable it again (`false`). No parameters — the controller keeps
    /// its own tier state; the host answers with `QualityTier`.
    Adaptive(bool),
    Pause(bool),
    Ping,
    PushFile(PathBuf),
    CancelTransfer(u32),
    /// Accept the pending print offer (proto v12): the host streams the
    /// document right away and the viewer prints it locally. Id is the
    /// one from `ClientEvent::PrintIncoming`.
    PrintAccept(u32),
    /// Refuse the pending print offer (answers with
    /// `PrintResult { ok = false }`).
    PrintRefuse(u32),
    TermOpen {
        rows: u16,
        cols: u16,
    },
    TermData {
        id: u32,
        data: Vec<u8>,
    },
    TermResize {
        id: u32,
        rows: u16,
        cols: u16,
    },
    TermClose {
        id: u32,
    },
    /// Start forwarding a local TCP port through the session: connections
    /// to `127.0.0.1:listen_port` are relayed to `target_host:target_port`
    /// as seen from the host (SSH-style local forwarding). The host's
    /// tunnel policy gates every target; `listen_port = 0` binds an
    /// ephemeral port (the real one arrives via `ClientEvent::TunnelListening`).
    TunnelListen {
        listen_port: u16,
        target_host: String,
        target_port: u16,
    },
    /// Close a tunnel listener and all its live connections.
    TunnelStop {
        listen_port: u16,
    },
    /// Remote process/task control (proto v16): request a fresh snapshot
    /// of the host's process list. The host answers with one
    /// `ClientEvent::ProcList` (desktop hosts; mobile/view-only answer
    /// `ok = false`).
    ProcListRequest,
    /// Terminate a host process by pid (SIGKILL / TerminateProcess).
    /// The host answers with one `ClientEvent::ProcKillResult`.
    ProcKill(u32),
    /// Relay a Wake-on-LAN magic packet through the host (proto v17):
    /// the host broadcasts it on ITS LAN — the way to wake a sleeping
    /// machine sitting next to an awake one. The host answers with one
    /// `ClientEvent::WolResult` (desktop hosts; mobile/view-only answer
    /// `ok = false`).
    WolSend {
        mac: String,
        port: u16,
        bcast: Option<String>,
    },
    Disconnect,
}

/// Events the session emits to the UI.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    Connected {
        host_name: String,
        platform: Platform,
        screen: (u32, u32),
        /// `true` = host granted view-only access; the UI should not send
        /// input (the host ignores it anyway).
        view_only: bool,
        /// Host monitors available for [`Command::SelectScreen`].
        screens: Vec<message::ScreenInfo>,
        /// Host can stream audio on request.
        audio_available: bool,
        /// Video codec negotiated in `SessionAccept`.
        codec: CodecId,
        /// Host's suggested frame rate (`SessionAccept.fps_hint`).
        fps_hint: u8,
        /// `true` = the host records this session (opt-in policy).
        recording: bool,
        /// `true` = the host forwards TCP tunnels for this session
        /// (tunnel policy enabled, full-control session).
        tunnel: bool,
        /// One-shot snapshot of the wire the session rides, straight
        /// from [`Transport::describe`]: `tcp(<addr>)` (LAN direct),
        /// `webrtc(dtls,p2p)` / `webrtc(dtls,turn)` (ICE's nominated
        /// pair) or `relay(<server>)` — the ladder's winning rung, shown
        /// in the session stats panel («Соединение»).
        transport: String,
    },
    /// One decoded video frame. `wire_bytes` is the compressed size on
    /// the wire (for the bitrate meter).
    Frame {
        frame: Frame,
        wire_bytes: u32,
    },
    Chat {
        text: String,
        ts_ms: u64,
    },
    Rtt(u32),
    FtProgress {
        id: u32,
        done: u64,
        total: u64,
    },
    FtStarted {
        id: u32,
        name: String,
        total: u64,
    },
    FtReceivedDone {
        path: PathBuf,
        verified: bool,
    },
    FtSentDone {
        id: u32,
        ok: bool,
    },
    FtFailed {
        id: u32,
        reason: String,
    },
    /// Host → viewer (proto v12 print channel): the host offers a
    /// document for printing on this machine. The UI should prompt;
    /// `Command::PrintAccept` / `Command::PrintRefuse` answer it.
    /// Skipped entirely when `SessionSettings.auto_accept_print` is on.
    PrintIncoming {
        id: u32,
        name: String,
        size: u64,
        format: message::PrintFormat,
    },
    /// A print job finished: `ok` = the document reached the local print
    /// system, `printer` = the queue when known, `error` = refusal/
    /// integrity/dispatch failure.
    PrintDone {
        id: u32,
        ok: bool,
        printer: Option<String>,
        error: Option<String>,
    },
    /// The host aborted a pending/in-flight print job (timeout while the
    /// user was deciding, or session teardown).
    PrintCancelled {
        id: u32,
        reason: String,
    },
    TermOpened {
        id: u32,
        ok: bool,
        error: Option<String>,
        shell: String,
    },
    TermData {
        id: u32,
        data: Vec<u8>,
    },
    /// A local tunnel listener is bound; `listen_port` is the real port
    /// when the requested one was 0.
    TunnelListening {
        listen_port: u16,
        target_host: String,
        target_port: u16,
    },
    /// Host answered a tunnel open request.
    TunnelOpened {
        id: u32,
        ok: bool,
        error: Option<String>,
    },
    /// Host closed a tunnel connection (socket EOF on the host side).
    TunnelClosed {
        id: u32,
    },
    /// Host → viewer: the remote pointer changed appearance. Cache the
    /// bitmap by `id` until the next shape with the same id arrives.
    CursorShape {
        id: u64,
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        rgba: Vec<u8>,
    },
    /// Host → viewer: the remote pointer moved. `(x, y)` is the hotspot in
    /// native streamed-screen pixels; the overlay is hidden when the
    /// position is outside the frame or `visible` is false.
    CursorPos {
        x: i32,
        y: i32,
        visible: bool,
        shape_id: u64,
    },
    /// Host → viewer: the adaptive-quality controller's state. `tier` is
    /// 0..=3 (0 = full quality); `enabled = false` means the viewer took
    /// manual control (or the host disabled adaptation) — no tier UI.
    QualityTier {
        tier: u8,
        fps: u8,
        jpeg_quality: u8,
        scale_percent: u16,
        enabled: bool,
    },
    /// Host → viewer: host-side pipeline snapshot (EWMA of encode and
    /// capture wall time, the fps the host streams at right now) — the
    /// session stats panel's «Кодирование» rows and the live target for
    /// the received-fps comparison.
    HostStats {
        encode_ms: u32,
        capture_ms: u32,
        target_fps: u8,
    },
    /// Host → viewer: the cumulative count of video frames that went
    /// missing in transit (gaps in `VideoFrame.seq`). Reliable transports
    /// never reorder or drop, so today it stays 0 — the counter lights up
    /// the moment any lossy path appears (and catches a peer bug too).
    FramesLost(u64),
    Notice(String),
    /// The connection ladder locked onto one route: `peer_id` is the
    /// host's handshake-reported ID, `target` the address it was
    /// reached at. `direct == true` targets are remembered by the UI as
    /// `ID → ip:port` so the next «connect by ID» can bypass every
    /// signaling server (see `AddressBook::learn_lan_host`).
    SessionRoute {
        peer_id: String,
        target: String,
        direct: bool,
    },
    /// Host → viewer (proto v16): the process-list snapshot the
    /// `Command::ProcListRequest` asked for — rows sorted CPU-descending,
    /// capped; `ok = false` carries the refusal (view-only session,
    /// mobile host, enumeration failure) instead of rows.
    ProcList {
        ok: bool,
        error: Option<String>,
        entries: Vec<message::ProcEntry>,
    },
    /// Host → viewer (proto v16): the outcome of a `Command::ProcKill`.
    ProcKillResult {
        pid: u32,
        ok: bool,
        error: Option<String>,
    },
    /// Host → viewer (proto v17): the outcome of a `Command::WolSend`.
    /// `ok` = the datagrams were handed to the OS on at least one target
    /// (best-effort: a sent broadcast is not a wake).
    WolResult {
        ok: bool,
        error: Option<String>,
    },
    Closed(String),
}

/// Client-side settings for one session.
#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub password: String,
    pub display_name: String,
    pub download_dir: PathBuf,
    pub auto_accept_files: bool,
    /// Accept incoming print jobs ([`Command::PrintAccept`] without a
    /// UI prompt). Default `false` — the UI prompts, because a print job
    /// is a physical side effect (paper) on the viewer's machine.
    pub auto_accept_print: bool,
    /// Two-way clipboard synchronization.
    pub clipboard_sync: bool,
    /// RFC 6238 code typed by the user (hosts with 2FA verify it in
    /// addition to the password; ignored when the host has no secret).
    pub totp: Option<String>,
    /// Outbound proxy URL for the internet-facing paths (signaling +
    /// relay): `socks5://[user:pass@]host:port` or
    /// `http://[user:pass@]host:port`. `None`/empty = direct. LAN/direct
    /// connections bypass it, as does WebRTC ICE/UDP.
    pub proxy: Option<String>,
    /// ICE/STUN/TURN configuration. Absent on iOS, where the WebRTC
    /// stack is not compiled and `Auto` always rides the TCP relay.
    #[cfg(not(target_os = "ios"))]
    pub webrtc: WebRtcConfig,
    /// Override for the local print dispatch (the protocol print channel,
    /// proto v12). `None` (production) uses the real platform hand-off —
    /// CUPS `lp` / the Windows print verb (see [`crate::print`]); tests
    /// inject a recorder instead of touching paper.
    pub print_dispatch: Option<crate::print::PrintDispatch>,
    /// Viewer device identity (proto v13, strong ACL): the persistent
    /// Ed25519 keypair this device signs the auth challenge with. The
    /// host derives an ACL fingerprint from it — rules that match a
    /// verified device instead of the self-reported name. `None` = no
    /// identity offered (only the name-based ACL layer applies).
    /// Desktop app loads/creates one in its settings dir (`viewer_identity.key`);
    /// mobile embeds may pass a key from their own storage.
    pub identity: Option<IdentityKeypair>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            password: String::new(),
            display_name: "OpacusR viewer".into(),
            download_dir: std::env::var_os("OPACUSR_CONFIG_DIR")
                .map(PathBuf::from)
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("OpacusR-Received"),
            auto_accept_files: true,
            auto_accept_print: false,
            clipboard_sync: true,
            totp: None,
            proxy: None,
            #[cfg(not(target_os = "ios"))]
            webrtc: WebRtcConfig {
                ice_servers: vec![opacusr_transport::webrtc::IceServerConfig::stun(&[
                    "stun:stun.l.google.com:19302",
                ])],
            },
            print_dispatch: None,
            identity: None,
        }
    }
}

/// Print channel (proto v12): one job this viewer is tracking — an offer
/// awaiting the user's decision (`assembler: None`) or an in-flight
/// document transfer. Print jobs are strictly serial per session.
struct PendingPrint {
    offer: message::PrintOffer,
    assembler: Option<opacusr_transport::print::PrintAssembler>,
}

/// Internal message from a local tunnel socket (or its accept loop) into
/// the session pump.
#[derive(Debug)]
enum TunLocal {
    /// Local side connected; request the host to open the target.
    Accepted {
        id: u32,
        target_host: String,
        target_port: u16,
        /// Bytes from the host are written into the local socket via this.
        writer: mpsc::UnboundedSender<Vec<u8>>,
        listen_port: u16,
    },
    /// Bytes from the local app heading to the host.
    Data { id: u32, data: Vec<u8> },
    /// Local socket closed — tell the host.
    Closed { id: u32 },
}

/// A live tunnel listener (per `Command::TunnelListen`).
#[derive(Debug)]
struct TunListener {
    /// Any message stops the accept loop.
    stop: mpsc::UnboundedSender<()>,
}

/// One live forwarded connection.
#[derive(Debug)]
struct TunnelEntry {
    writer: mpsc::UnboundedSender<Vec<u8>>,
    listen_port: u16,
}

/// Spawn the local-socket half of a tunnel: reads from the app, forwards
/// to the session pump; writes whatever the host sends. An empty `Vec` in
/// the writer channel is the close marker (host side or session abort).
fn spawn_local_bridge(
    id: u32,
    sock: tokio::net::TcpStream,
    local_tx: mpsc::UnboundedSender<TunLocal>,
) -> mpsc::UnboundedSender<Vec<u8>> {
    let (w_tx, mut w_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut r, mut w) = sock.into_split();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            tokio::select! {
                // App → session. Stays active after the host half-closes so
                // the local app sees a clean EOF handshake.
                read = r.read(&mut buf) => {
                    match read {
                        Ok(0) | Err(_) => {
                            let _ = local_tx.send(TunLocal::Closed { id });
                            break;
                        }
                        Ok(n) => {
                            let _ = local_tx.send(TunLocal::Data {
                                id,
                                data: buf[..n].to_vec(),
                            });
                        }
                    }
                }
                chunk = w_rx.recv() => {
                    match chunk {
                        // Session dropped us (stop/disconnect).
                        None => break,
                        // Host closed: half-close the local socket, keep
                        // draining until the app closes too.
                        Some(m) if m.is_empty() => {
                            let _ = w.shutdown().await;
                        }
                        Some(m) => {
                            if w.write_all(&m).await.is_err() {
                                let _ = local_tx.send(TunLocal::Closed { id });
                                break;
                            }
                        }
                    }
                }
            }
        }
        let _ = w.shutdown().await;
    });
    w_tx
}

/// Accept loop for one tunnel listener: assign ids, bridge each local
/// connection, request opens through the pump.
async fn tunnel_accept_loop(
    listener: tokio::net::TcpListener,
    target_host: String,
    target_port: u16,
    listen_port: u16,
    next_tun_id: Arc<AtomicU32>,
    local_tx: mpsc::UnboundedSender<TunLocal>,
    mut stop_rx: mpsc::UnboundedReceiver<()>,
) {
    loop {
        tokio::select! {
            _ = stop_rx.recv() => break,
            acc = listener.accept() => {
                let Ok((sock, _)) = acc else { break };
                let id = next_tun_id.fetch_add(1, Ordering::Relaxed);
                let writer = spawn_local_bridge(id, sock, local_tx.clone());
                let _ = local_tx.send(TunLocal::Accepted {
                    id,
                    target_host: target_host.clone(),
                    target_port,
                    writer,
                    listen_port,
                });
            }
        }
    }
}

/// A connected viewer session.
pub struct SessionClient {
    session: SecureSession,
    /// The host's handshake-reported ID (`Hello.host_id`); `None` from
    /// older hosts. Lets the ladder validate direct-LAN dials (another
    /// machine may hold the address from a stale history entry) and
    /// feeds `ClientEvent::SessionRoute`.
    pub host_id: Option<opacusr_proto::PeerId>,
    decoder: Box<dyn VideoDecoder>,
    /// Codec negotiated for this stream — region patches (proto v11) decode
    /// through a second context of the same codec, created lazily.
    codec: CodecId,
    /// Region-patch decoder context: kept SEPARATE from the full-frame
    /// decoder because full frames and patches alternate resolutions on the
    /// wire — one shared context would reinitialize on every switch and
    /// break the full-frame reference chain.
    region_decoder: Option<Box<dyn VideoDecoder>>,
    /// The composited picture: full frames replace it, region patches are
    /// blitted into it. Every event still carries the full picture, so the
    /// renderer stays a plain full-frame surface (mobile shells untouched).
    composite: Option<Frame>,
    settings: SessionSettings,
    events: mpsc::UnboundedSender<ClientEvent>,
    ft: FtEngine,
    /// Folder drops queue their members here (path, rel path inside the
    /// dropped folder): one file transfers at a time, each pump-completion
    /// starts the next offer. Cancel flushes the whole queue.
    push_queue: std::collections::VecDeque<(PathBuf, String)>,
    /// The id of the currently-pushing folder member (`None` between
    /// members and for plain single-file pushes).
    folder_active: Option<u32>,
    next_chat_id: u64,
    next_ping: u64,
    ping_times: HashMap<u64, Instant>,
    next_term_id: u32,
    /// Monotonic tunnel connection ids (shared with accept-loop tasks).
    next_tun_id: Arc<AtomicU32>,
    /// Live forwarded connections by tunnel id.
    tunnels: HashMap<u32, TunnelEntry>,
    /// Active tunnel listeners by real (bound) port.
    tun_listeners: HashMap<u16, TunListener>,
    /// From local tunnel sockets into the pump.
    tun_local_tx: mpsc::UnboundedSender<TunLocal>,
    tun_local_rx: mpsc::UnboundedReceiver<TunLocal>,
    screen: (u32, u32),
    /// Host-side permission (from `SessionAccept`).
    view_only: bool,
    /// Host forwards tunnels (from `SessionAccept`).
    tunnel_available: bool,
    /// Host monitors (from `SessionAccept`).
    screens: Vec<message::ScreenInfo>,
    audio_available: bool,
    /// Clipboard sync worker + echo-suppression state. Markers are
    /// content hashes so text and images share one mechanism.
    clipboard: Option<ClipboardHandle>,
    clip_sent: Option<u64>,
    clip_applied: Option<u64>,
    /// Sender-unique ids for chunked clipboard transfers (proto v8).
    next_clip_xfer: u32,
    /// Reassembly of inbound chunked clipboard transfers.
    clip_chunks: ChunkAssembler,
    /// Print channel (proto v12): the one job this viewer is tracking —
    /// an offer awaiting the user's decision (assembler `None`) or an
    /// in-flight document transfer. Print jobs are strictly serial.
    pending_print: Option<PendingPrint>,
    /// Audio playback (created lazily on the first `AudioFrame`).
    #[cfg(feature = "audio")]
    player: Option<crate::audio::AudioPlayer>,
    /// Pending viewer-side audio gain/mute — kept even before the player
    /// exists, so the first frames start at the chosen level. Plain data
    /// (no audio-module types) so android/ios builds without the audio
    /// feature keep the command round-trip intact.
    audio_volume: f32,
    audio_muted: bool,
    /// Frames received since the last `LinkStats` report (for recv_fps).
    frames_since_stats: u32,
    stats_started: Instant,
    /// Last received `VideoFrame.seq` — gaps in the monotonic sequence
    /// count frames lost in transit (see [`ClientEvent::FramesLost`]).
    last_video_seq: Option<u64>,
    /// Cumulative lost frames this session.
    frames_lost: u64,
    /// Frame-arrival jitter (RFC 3550-style EWMA of |Δ − Δ̄|, ms) for the
    /// `LinkStats` report; drives the host's adaptive-quality tiers.
    last_frame_arrival: Option<Instant>,
    smoothed_delta_ms: f32,
    jitter_ms: f32,
}

impl SessionClient {
    // ------------------------------------------------------------------
    // Establishment
    // ------------------------------------------------------------------

    /// Full server-mediated connection: request the session from `host_id`,
    /// negotiate WebRTC (with relay fallback) and authenticate.
    /// Returns the client plus the event receiver for the UI.
    pub async fn connect_via_server(
        server_url: &str,
        host_id: PeerId,
        settings: SessionSettings,
        choice: TransportChoice,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ClientEvent>), TransportError> {
        let mut proxy: Option<opacusr_transport::proxy::Proxy> = None;
        if let Some(raw) = settings.proxy.as_deref() {
            let raw = raw.trim();
            if !raw.is_empty() {
                proxy = Some(opacusr_transport::proxy::Proxy::parse(raw).map_err(|e| {
                    TransportError::Signaling(format!("bad proxy url {raw:?}: {e}"))
                })?);
            }
        }
        let mut sig = SignalingClient::connect_via(server_url, proxy.as_ref()).await?;
        sig.send(&SignalMessage::Register(Register {
            platform: Platform::current(),
            display_name: settings.display_name.clone(),
            is_agent: false,
            unattended: false,
            // The viewer's own id is ephemeral — nobody dials it. Only
            // the agent (is_agent: true) requests a stable id.
            requested_id: None,
            key_fp: None,
        }))
        .await?;
        // Time-bounded registration: a server that accepts the TCP/WS
        // connection but then goes silent used to hang the UI forever.
        let _my_id = tokio::time::timeout(std::time::Duration::from_secs(20), sig.recv())
            .await
            .map_err(|_| TransportError::Timeout)?
            .map(|m| match m {
                SignalMessage::Welcome(w) => Ok(w.id),
                SignalMessage::Error { message } => Err(TransportError::Signaling(message)),
                other => Err(TransportError::Signaling(format!("unexpected: {other:?}"))),
            })?;

        sig.send(&SignalMessage::RequestSession(RequestSession {
            peer: host_id,
            display_name: settings.display_name.clone(),
        }))
        .await?;

        // Await the host decision. Same deal: bounded, so a dead host
        // produces «host unavailable» instead of an eternal spinner.
        let payload = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match sig.recv().await? {
                    SignalMessage::PeerRecv(p) if p.from == host_id => break Ok(p.payload),
                    SignalMessage::SessionFailed(f) => {
                        break Err(TransportError::Signaling(format!(
                            "host unavailable: {}",
                            f.reason
                        )));
                    }
                    SignalMessage::Error { message } => {
                        break Err(TransportError::Signaling(message))
                    }
                    SignalMessage::PeerGone(_) => {
                        break Err(TransportError::Signaling("host went offline".into()));
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| TransportError::Timeout)??;
        match payload {
            PeerPayload::Reject { reason } => {
                return Err(TransportError::Signaling(format!(
                    "host declined: {reason}"
                )));
            }
            PeerPayload::Accept => {}
            _ => return Err(TransportError::Signaling("unexpected peer payload".into())),
        }

        // Negotiate the wire.
        let transport: Box<dyn opacusr_transport::Transport> = match choice {
            #[cfg(not(target_os = "ios"))]
            TransportChoice::WebRtcOnly | TransportChoice::Auto => {
                match Self::webrtc_via(&mut sig, host_id, &settings).await {
                    Ok(t) => Box::new(t),
                    Err(e) if choice == TransportChoice::Auto => {
                        tracing::warn!(target: "opacusr", "webrtc failed ({e}); falling back to the TCP relay");
                        Box::new(
                            Self::relay_via(&mut sig, host_id, server_url, proxy.as_ref()).await?,
                        )
                    }
                    Err(e) => return Err(e),
                }
            }
            // iOS ships without the WebRTC stack (nix 0.26 is macOS-only
            // in its socket layer). `Auto` degrades to the TCP relay —
            // same wire the desktop ladder falls back to — while an
            // explicit `WebRtcOnly` fails closed instead of silently
            // downgrading.
            #[cfg(target_os = "ios")]
            TransportChoice::WebRtcOnly => {
                return Err(TransportError::Signaling(
                    "WebRTC transport is not built for iOS; use the TCP relay or LAN direct".into(),
                ));
            }
            #[cfg(target_os = "ios")]
            TransportChoice::Auto => {
                tracing::warn!(target: "opacusr", "webrtc is not built for iOS; connecting via the TCP relay");
                Box::new(Self::relay_via(&mut sig, host_id, server_url, proxy.as_ref()).await?)
            }
            TransportChoice::RelayOnly => {
                Box::new(Self::relay_via(&mut sig, host_id, server_url, proxy.as_ref()).await?)
            }
        };

        let _ = sig.close().await;
        Self::finish_handshake(SecureSession::new(transport, None), settings).await
    }

    /// WebRTC negotiation over the signaling channel (offer → answer →
    /// data channels). Not built for iOS — callers on iOS never reach
    /// this (the `TransportChoice` match degrades to the relay first).
    #[cfg(not(target_os = "ios"))]
    async fn webrtc_via(
        sig: &mut SignalingClient,
        host_id: PeerId,
        settings: &SessionSettings,
    ) -> Result<WebRtcTransport, TransportError> {
        let pc = new_peer_connection(&settings.webrtc).await?;
        let (control, media) = create_channels(&pc).await?;
        let offer = make_offer(&pc).await?;
        sig.send(&SignalMessage::PeerSend(PeerSend {
            to: host_id,
            payload: PeerPayload::SdpOffer { sdp: offer },
        }))
        .await?;
        // Wait for the answer.
        let answer = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                match sig.recv().await? {
                    SignalMessage::PeerRecv(p) if p.from == host_id => match p.payload {
                        PeerPayload::SdpAnswer { sdp } => return Ok(sdp),
                        PeerPayload::Reject { reason } => {
                            return Err(TransportError::Signaling(format!(
                                "host declined: {reason}"
                            )));
                        }
                        other => {
                            return Err(TransportError::Signaling(format!(
                                "unexpected payload {other:?}"
                            )));
                        }
                    },
                    SignalMessage::Error { message } => {
                        return Err(TransportError::Signaling(message))
                    }
                    _ => continue,
                }
            }
        })
        .await
        .map_err(|_| TransportError::Timeout)??;
        accept_answer(&pc, &answer).await?;
        WebRtcTransport::from_offerer(pc, control, media).await
    }

    async fn relay_via(
        sig: &mut SignalingClient,
        host_id: PeerId,
        server_url: &str,
        proxy: Option<&opacusr_transport::proxy::Proxy>,
    ) -> Result<RelayTransport, TransportError> {
        // Ask the host to allocate a relay ticket (proto v14: the zero
        // ticket IS the «please allocate» request; the host answers with
        // the minted ticket — whose address is authoritative, since in a
        // multi-node deployment the ticket only exists on the host's
        // home node).
        sig.send(&SignalMessage::PeerSend(PeerSend {
            to: host_id,
            payload: PeerPayload::RelayUse {
                ticket: [0u8; 16],
                port: 0,
                host: String::new(),
            },
        }))
        .await?;
        let (ticket, port, host) =
            tokio::time::timeout(std::time::Duration::from_secs(20), async {
                loop {
                    match sig.recv().await? {
                        SignalMessage::PeerRecv(p) if p.from == host_id => match p.payload {
                            PeerPayload::RelayUse { ticket, port, host } => {
                                return Ok((ticket, port, host))
                            }
                            other => {
                                return Err(TransportError::Signaling(format!(
                                    "unexpected payload {other:?}"
                                )));
                            }
                        },
                        SignalMessage::Error { message } => {
                            return Err(TransportError::Signaling(message))
                        }
                        _ => continue,
                    }
                }
            })
            .await
            .map_err(|_| TransportError::Timeout)??;

        // Dial the relay the ticket belongs to: the advertised host when
        // the node provides one, else the signaling endpoint's host
        // (single-node legacy).
        let host = if host.is_empty() {
            relay_host(server_url)?
        } else {
            host
        };
        RelayTransport::connect_via(&format!("{host}:{port}"), ticket, RelayRole::Viewer, proxy)
            .await
    }

    /// Direct TCP connection to a LAN agent (`ip:port`).
    pub async fn connect_direct(
        addr: &str,
        settings: SessionSettings,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ClientEvent>), TransportError> {
        let transport = TcpTransport::connect(addr).await?;
        Self::finish_handshake(SecureSession::new(Box::new(transport), None), settings).await
    }

    async fn finish_handshake(
        mut session: SecureSession,
        settings: SessionSettings,
    ) -> Result<(Self, mpsc::UnboundedReceiver<ClientEvent>), TransportError> {
        let handshake = viewer_handshake(
            &mut session,
            &settings.password,
            &settings.display_name,
            settings.totp.as_deref(),
            settings.identity.as_ref(),
        )
        .await?;
        let accept = match session.recv_msg().await? {
            Message::SessionAccept(a) => a,
            Message::SessionReject(r) => {
                // AuthResult already said ok — a post-auth policy layer
                // (device-identity ACL) terminated the session; show the
                // host's reason instead of a bare enum dump.
                return Err(TransportError::Other(format!(
                    "host rejected the session: {}",
                    r.reason
                )));
            }
            other => {
                return Err(TransportError::Other(format!(
                    "expected SessionAccept, got {other:?}"
                )))
            }
        };
        let screen = (accept.screen_w, accept.screen_h);
        let screens = accept.screens.clone();
        let view_only = accept.view_only;
        let audio_available = accept.audio_available;
        let codec = accept.codec;
        let fps_hint = accept.fps_hint;
        let recording = accept.recording;
        let tunnel = accept.tunnel;
        let (events, rx) = mpsc::unbounded_channel::<ClientEvent>();
        let _ = events.send(ClientEvent::Connected {
            host_name: handshake.host_hello.display_name.clone(),
            platform: handshake.host_hello.platform,
            screen,
            view_only,
            screens: screens.clone(),
            audio_available,
            codec,
            fps_hint,
            recording,
            tunnel,
            transport: session.describe(),
        });
        let (_encoder, decoder) = make_pair(accept.codec);
        let clipboard = if settings.clipboard_sync {
            ClipboardHandle::spawn()
        } else {
            None
        };
        let (tun_local_tx, tun_local_rx) = mpsc::unbounded_channel::<TunLocal>();
        let client = Self {
            session,
            host_id: handshake.host_hello.host_id,
            decoder,
            codec,
            region_decoder: None,
            composite: None,
            settings,
            events,
            ft: FtEngine::new(),
            push_queue: Default::default(),
            folder_active: None,
            next_chat_id: 1,
            next_ping: 1,
            ping_times: HashMap::new(),
            next_term_id: 1,
            next_tun_id: Arc::new(AtomicU32::new(1)),
            tunnels: HashMap::new(),
            tun_listeners: HashMap::new(),
            tun_local_tx,
            tun_local_rx,
            screen,
            view_only,
            tunnel_available: tunnel,
            screens,
            audio_available,
            clipboard,
            clip_sent: None,
            clip_applied: None,
            next_clip_xfer: 1,
            clip_chunks: ChunkAssembler::default(),
            pending_print: None,
            #[cfg(feature = "audio")]
            player: None,
            audio_volume: 1.0,
            audio_muted: false,
            frames_since_stats: 0,
            stats_started: Instant::now(),
            last_video_seq: None,
            frames_lost: 0,
            last_frame_arrival: None,
            smoothed_delta_ms: 0.0,
            jitter_ms: 0.0,
        };
        Ok((client, rx))
    }

    // ------------------------------------------------------------------
    // Pump
    // ------------------------------------------------------------------

    /// Run the session loop: consume commands + wire messages, emit events.
    /// Returns the closing event.
    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) -> ClientEvent {
        let mut ping_ticker = tokio::time::interval(std::time::Duration::from_secs(5));
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut clip_ticker = tokio::time::interval(std::time::Duration::from_millis(1200));
        clip_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let closed: ClientEvent = loop {
            tokio::select! {
                _ = ping_ticker.tick() => {
                    // Half-open TCP watchdog (NAT timeout, cable pull, sleep):
                    // `send` keeps "succeeding" into the OS buffer and `recv`
                    // never wakes, so without this the UI shows a frozen
                    // screen forever. An unanswered ping older than 6
                    // intervals ends the session with an explicit Closed.
                    if let Some(oldest) = self.ping_times.values().min() {
                        if oldest.elapsed() > std::time::Duration::from_secs(30) {
                            break ClientEvent::Closed(
                                "нет ответа от хоста (соединение умерло)".into(),
                            );
                        }
                    }
                    let n = self.next_ping;
                    self.next_ping += 1;
                    self.ping_times.insert(n, Instant::now());
                    if self.session.send_msg(&Message::Ping(n)).await.is_err() {
                        break ClientEvent::Closed("connection lost".into());
                    }
                }
                _ = clip_ticker.tick() => {
                    // Local → host clipboard push with echo suppression.
                    if let Some(clip) = &mut self.clipboard {
                        clip.request_get();
                        while let Some(content) = clip.poll() {
                            let hash = hash_clip(&content);
                            if Some(hash) == self.clip_sent
                                || Some(hash) == self.clip_applied
                            {
                                continue;
                            }
                            match content {
                                ClipContent::Text(text) => {
                                    if text.len()
                                        > opacusr_input::clipboard::CLIPBOARD_CHUNKED_MAX_BYTES
                                    {
                                        tracing::debug!(target: "opacusr",
                                            "clipboard text too large, dropped");
                                        continue;
                                    }
                                    self.clip_sent = Some(hash);
                                    if text.len()
                                        <= opacusr_input::clipboard::CLIPBOARD_MAX_BYTES
                                    {
                                        let msg = Message::ClipboardText(
                                            message::ClipboardText { text },
                                        );
                                        if self.session.send_msg(&msg).await.is_err() {
                                            break;
                                        }
                                    } else {
                                        // Oversized text rides the chunked
                                        // path (proto v8) instead of being
                                        // dropped.
                                        let id = self.next_clip_xfer;
                                        self.next_clip_xfer = self.next_clip_xfer.wrapping_add(1);
                                        if send_clipboard_chunked(
                                            &mut self.session,
                                            id,
                                            message::ClipboardKind::Text,
                                            0,
                                            0,
                                            text.as_bytes(),
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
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
                                    if png.len()
                                        > opacusr_input::clipboard::CLIPBOARD_CHUNKED_MAX_BYTES
                                    {
                                        tracing::debug!(target: "opacusr",
                                            "clipboard image too large after encode, dropped");
                                        continue;
                                    }
                                    self.clip_sent = Some(hash);
                                    if png.len() <= CLIPBOARD_IMAGE_MAX_PNG_BYTES {
                                        let msg = Message::ClipboardImage(
                                            message::ClipboardImage { width, height, png },
                                        );
                                        if self.session.send_msg(&msg).await.is_err() {
                                            break;
                                        }
                                    } else {
                                        // Big screenshots ride the chunked
                                        // path (proto v8) instead of being
                                        // dropped.
                                        let id = self.next_clip_xfer;
                                        self.next_clip_xfer = self.next_clip_xfer.wrapping_add(1);
                                        if send_clipboard_chunked(
                                            &mut self.session,
                                            id,
                                            message::ClipboardKind::Image,
                                            width,
                                            height,
                                            &png,
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else { break ClientEvent::Closed("ui closed".into()) };
                    match self.handle_command(cmd).await {
                        Ok(true) => {}
                        Ok(false) => break ClientEvent::Closed("disconnected by user".into()),
                        Err(e) => break ClientEvent::Closed(format!("{e}")),
                    }
                }
                local = self.tun_local_rx.recv() => {
                    match local {
                        Some(TunLocal::Accepted { id, target_host, target_port, writer, listen_port }) => {
                            let entry = TunnelEntry { writer, listen_port };
                            let msg = Message::TunnelOpen(message::TunnelOpen {
                                id,
                                host: target_host,
                                port: target_port,
                            });
                            if self.session.send_msg(&msg).await.is_err() {
                                break ClientEvent::Closed("connection lost".into());
                            }
                            self.tunnels.insert(id, entry);
                        }
                        Some(TunLocal::Data { id, data }) => {
                            let msg = Message::TunnelData(message::TunnelData { id, data });
                            if self.session.send_msg(&msg).await.is_err() {
                                break ClientEvent::Closed("connection lost".into());
                            }
                        }
                        Some(TunLocal::Closed { id }) => {
                            self.tunnels.remove(&id);
                            let msg = Message::TunnelClose(message::TunnelClose { id });
                            if self.session.send_msg(&msg).await.is_err() {
                                break ClientEvent::Closed("connection lost".into());
                            }
                        }
                        None => {
                            // The internal channel cannot outlive the client;
                            // ignore (it is a self-send arc).
                        }
                    }
                }
                msg = self.session.recv_msg() => {
                    match msg {
                        Ok(msg) => {
                            if let Some(end) = self.handle_message(msg).await {
                                break end;
                            }
                        }
                        Err(e) => break ClientEvent::Closed(format!("{e}")),
                    }
                }
            }
        };
        let _ = self.events.send(closed.clone());
        let _ = self
            .session
            .send_msg(&Message::Bye(ByeReason::Normal))
            .await;
        self.session.close().await;
        closed
    }

    async fn handle_command(&mut self, cmd: Command) -> Result<bool, TransportError> {
        let msg = match cmd {
            Command::MouseMove { x, y } => Message::MouseMove(message::MouseMove { x, y }),
            Command::MouseButton { x, y, button, down } => {
                Message::MouseButton(message::MouseButton { x, y, button, down })
            }
            Command::MouseWheel { x, y, dx, dy } => {
                Message::MouseWheel(message::MouseWheel { x, y, dx, dy })
            }
            Command::KeyEvent { key, mods, down } => {
                Message::KeyEvent(message::KeyEvent { key, mods, down })
            }
            Command::TextInput { text } => Message::TextInput(message::TextInput { text }),
            Command::Chat(text) => {
                let id = self.next_chat_id;
                self.next_chat_id += 1;
                Message::ChatMessage(message::ChatMessage {
                    id,
                    text,
                    ts_ms: now_ms(),
                })
            }
            Command::SendClipboard(text) => {
                // Manual push (viewer sidebar button): record the marker so
                // the next poll does not echo it straight back. Oversized
                // payloads go out chunked (proto v8).
                let hash = hash_clip(&ClipContent::Text(text.clone()));
                self.clip_sent = Some(hash);
                if text.len() <= opacusr_input::clipboard::CLIPBOARD_MAX_BYTES {
                    Message::ClipboardText(message::ClipboardText { text })
                } else {
                    let id = self.next_clip_xfer;
                    self.next_clip_xfer = self.next_clip_xfer.wrapping_add(1);
                    send_clipboard_chunked(
                        &mut self.session,
                        id,
                        message::ClipboardKind::Text,
                        0,
                        0,
                        text.as_bytes(),
                    )
                    .await?;
                    // The chunked path already went out; nothing more to send.
                    self.pump_outgoing().await?;
                    return Ok(true);
                }
            }
            Command::SelectScreen(id) => Message::SelectScreen(message::SelectScreen { id }),
            Command::ClipboardSync(on) => {
                self.clipboard = if on { ClipboardHandle::spawn() } else { None };
                return Ok(true); // no wire message — pure client-side state
            }
            Command::Audio(on) => Message::AudioControl(message::AudioControl { enable: on }),
            Command::AudioVolume(v) => {
                // No wire message — viewer-local gain, applied client-side.
                self.audio_volume = v.clamp(0.0, 1.0);
                #[cfg(feature = "audio")]
                if let Some(p) = &self.player {
                    p.set_volume(self.audio_volume);
                }
                #[cfg(not(feature = "audio"))]
                {
                    let _ = self.audio_volume;
                }
                return Ok(true);
            }
            Command::AudioMute(m) => {
                // No wire message — viewer-local mute, applied client-side.
                self.audio_muted = m;
                #[cfg(feature = "audio")]
                if let Some(p) = &self.player {
                    p.set_muted(m);
                }
                #[cfg(not(feature = "audio"))]
                {
                    let _ = self.audio_muted;
                }
                return Ok(true);
            }
            Command::Quality {
                fps,
                jpeg_quality,
                scale_percent,
            } => Message::QualitySet(message::QualitySet {
                fps,
                jpeg_quality,
                scale_percent,
            }),
            Command::Adaptive(on) => Message::AdaptiveQuality(on),
            Command::Pause(p) => Message::Pause(p),
            Command::Ping => {
                let n = self.next_ping;
                self.next_ping += 1;
                self.ping_times.insert(n, Instant::now());
                Message::Ping(n)
            }
            Command::PushFile(path) => {
                if path.is_dir() {
                    // Folder drop (proto v15): walk the tree, queue every
                    // file with its position inside the folder, start the
                    // first one — each pump-completion pulls the next.
                    match opacusr_transport::ft::walk_folder(&path) {
                        Ok(files) if !files.is_empty() => {
                            let mut it = files.into_iter();
                            let (first_path, first_rel) = it.next().expect("non-empty");
                            self.push_queue.extend(it);
                            match self.ft.start_push_rel(&first_path, Some(&first_rel)) {
                                Ok(Message::FtOffer(offer)) => {
                                    self.folder_active = Some(offer.id);
                                    let _ = self.events.send(ClientEvent::FtStarted {
                                        id: offer.id,
                                        name: offer
                                            .rel_path
                                            .clone()
                                            .unwrap_or_else(|| offer.name.clone()),
                                        total: offer.size,
                                    });
                                    Message::FtOffer(offer)
                                }
                                Ok(other) => other,
                                Err(e) => {
                                    self.push_queue.clear();
                                    let _ = self.events.send(ClientEvent::FtFailed {
                                        id: u32::MAX,
                                        reason: e,
                                    });
                                    return Ok(true);
                                }
                            }
                        }
                        Ok(_) => {
                            let _ = self.events.send(ClientEvent::FtFailed {
                                id: u32::MAX,
                                reason: format!("{}: в папке нет файлов", path.display()),
                            });
                            return Ok(true);
                        }
                        Err(e) => {
                            let _ = self.events.send(ClientEvent::FtFailed {
                                id: u32::MAX,
                                reason: e,
                            });
                            return Ok(true);
                        }
                    }
                } else {
                    match self.ft.start_push(&path) {
                        Ok(Message::FtOffer(offer)) => {
                            let _ = self.events.send(ClientEvent::FtStarted {
                                id: offer.id,
                                name: offer.name.clone(),
                                total: offer.size,
                            });
                            Message::FtOffer(offer)
                        }
                        Ok(other) => other,
                        Err(e) => {
                            let _ = self.events.send(ClientEvent::FtFailed {
                                id: u32::MAX,
                                reason: e,
                            });
                            return Ok(true);
                        }
                    }
                }
            }
            Command::CancelTransfer(id) => {
                // Local side too: without this the engine keeps reading
                // chunks nobody will ack, and a folder queue would keep
                // pushing the rest of the tree.
                self.ft.cancel_local(id);
                if self.folder_active == Some(id) {
                    self.folder_active = None;
                    self.push_queue.clear();
                }
                Message::FtCancel(message::FtCancel {
                    id,
                    reason: "cancelled by user".into(),
                })
            }
            Command::PrintAccept(id) => {
                // Turn the pending offer into an assembler and tell the
                // host to stream. No pending offer / stale id → ignore.
                match self.pending_print.as_mut() {
                    Some(p) if p.offer.id == id && p.assembler.is_none() => {
                        match opacusr_transport::print::PrintAssembler::new(
                            id,
                            &p.offer.name,
                            p.offer.size,
                            p.offer.sha256,
                        ) {
                            Ok(a) => {
                                p.assembler = Some(a);
                                Message::PrintAccept(message::PrintAccept { id })
                            }
                            Err(e) => {
                                let _ = self.events.send(ClientEvent::PrintDone {
                                    id,
                                    ok: false,
                                    printer: None,
                                    error: Some(e.clone()),
                                });
                                self.pending_print = None;
                                Message::PrintResult(message::PrintResult {
                                    id,
                                    ok: false,
                                    printer: None,
                                    error: Some(e),
                                })
                            }
                        }
                    }
                    _ => return Ok(true),
                }
            }
            Command::PrintRefuse(id) => {
                let matched = self
                    .pending_print
                    .as_ref()
                    .is_some_and(|p| p.offer.id == id);
                if !matched {
                    return Ok(true);
                }
                let pending = self.pending_print.take().expect("checked above");
                if let Some(mut a) = pending.assembler {
                    a.cancel();
                }
                // Closure for the UI prompt: without this event the
                // bottom panel would stay on screen forever after a
                // refusal (it is cleared only on PrintDone/PrintCancelled).
                let _ = self.events.send(ClientEvent::PrintDone {
                    id,
                    ok: false,
                    printer: None,
                    error: Some("refused by user".into()),
                });
                Message::PrintResult(message::PrintResult {
                    id,
                    ok: false,
                    printer: None,
                    error: Some("refused by user".into()),
                })
            }
            Command::TermOpen { rows, cols } => {
                let id = self.next_term_id;
                self.next_term_id += 1;
                Message::TermOpen(message::TermOpen { id, rows, cols })
            }
            Command::TermData { id, data } => Message::TermData(message::TermData { id, data }),
            Command::TermResize { id, rows, cols } => {
                Message::TermResize(message::TermResize { id, rows, cols })
            }
            Command::TermClose { id } => Message::TermClose(message::TermClose { id }),
            Command::ProcListRequest => Message::ProcListRequest,
            Command::ProcKill(pid) => Message::ProcKill(message::ProcKill { pid }),
            Command::WolSend { mac, port, bcast } => {
                Message::WolSend(message::WolSend { mac, port, bcast })
            }
            Command::TunnelListen {
                listen_port,
                target_host,
                target_port,
            } => {
                if !self.tunnel_available {
                    let _ = self.events.send(ClientEvent::Notice(
                        "host does not allow TCP tunneling".into(),
                    ));
                    return Ok(true);
                }
                if target_host.trim().is_empty() || target_port == 0 {
                    let _ = self
                        .events
                        .send(ClientEvent::Notice("invalid tunnel target".into()));
                    return Ok(true);
                }
                return match tokio::net::TcpListener::bind(("127.0.0.1", listen_port)).await {
                    Ok(l) => {
                        let real = l.local_addr().map(|a| a.port()).unwrap_or(listen_port);
                        let (stop_tx, stop_rx) = mpsc::unbounded_channel();
                        self.tun_listeners
                            .insert(real, TunListener { stop: stop_tx });
                        tokio::spawn(tunnel_accept_loop(
                            l,
                            target_host.clone(),
                            target_port,
                            real,
                            self.next_tun_id.clone(),
                            self.tun_local_tx.clone(),
                            stop_rx,
                        ));
                        let _ = self.events.send(ClientEvent::TunnelListening {
                            listen_port: real,
                            target_host,
                            target_port,
                        });
                        Ok(true)
                    }
                    Err(e) => {
                        let _ = self
                            .events
                            .send(ClientEvent::Notice(format!("tunnel bind: {e}")));
                        Ok(true)
                    }
                };
            }
            Command::TunnelStop { listen_port } => {
                if let Some(l) = self.tun_listeners.remove(&listen_port) {
                    let _ = l.stop.send(());
                }
                // Close the connections opened through this listener.
                let dead: Vec<u32> = self
                    .tunnels
                    .iter()
                    .filter(|(_, e)| e.listen_port == listen_port)
                    .map(|(id, _)| *id)
                    .collect();
                for id in dead {
                    if let Some(e) = self.tunnels.remove(&id) {
                        let _ = e.writer.send(Vec::new());
                        let _ = self
                            .session
                            .send_msg(&Message::TunnelClose(message::TunnelClose { id }))
                            .await;
                    }
                }
                return Ok(true);
            }
            Command::Disconnect => return Ok(false),
        };
        self.session.send_msg(&msg).await?;
        self.pump_outgoing().await?;
        Ok(true)
    }

    async fn pump_outgoing(&mut self) -> Result<(), TransportError> {
        let msgs = self.ft.pump();
        for m in msgs {
            if let Message::FtComplete(c) = &m {
                // The push landed (all chunks acked): tell the UI — it
                // clears the per-file progress row.
                let _ = self
                    .events
                    .send(ClientEvent::FtSentDone { id: c.id, ok: true });
                if self.folder_active == Some(c.id) {
                    self.folder_active = None;
                }
            }
            self.session.send_msg(&m).await?;
        }
        // Folder queue: if the active member vanished (completed,
        // rejected, cancelled, read error), start the next one.
        if let Some(id) = self.folder_active {
            if !self.ft.has_outgoing(id) {
                self.folder_active = None;
            }
        }
        if self.folder_active.is_none() {
            self.start_next_queued().await?;
        }
        Ok(())
    }

    /// Start the next queued folder-member push, if any. One unreadable
    /// file must not kill the rest of the folder: broken members are
    /// reported and skipped.
    async fn start_next_queued(&mut self) -> Result<(), TransportError> {
        loop {
            let Some((path, rel)) = self.push_queue.pop_front() else {
                return Ok(());
            };
            match self.ft.start_push_rel(&path, Some(&rel)) {
                Ok(Message::FtOffer(offer)) => {
                    self.folder_active = Some(offer.id);
                    let _ = self.events.send(ClientEvent::FtStarted {
                        id: offer.id,
                        name: offer.rel_path.clone().unwrap_or_else(|| offer.name.clone()),
                        total: offer.size,
                    });
                    self.session.send_msg(&Message::FtOffer(offer)).await?;
                    return Ok(());
                }
                Ok(other) => {
                    self.session.send_msg(&other).await?;
                    return Ok(());
                }
                Err(e) => {
                    let _ = self.events.send(ClientEvent::FtFailed {
                        id: u32::MAX,
                        reason: e,
                    });
                }
            }
        }
    }

    /// Decode a region patch (proto v11) and composite it over the current
    /// picture. Returns `Ok(None)` when the patch cannot be applied — no
    /// full frame has arrived yet, or the picture geometry moved on; the
    /// next full frame re-baselines the composite, so dropping is safe.
    fn decode_region(
        &mut self,
        data: &[u8],
        rect: message::FrameRect,
        stream: (u32, u32),
    ) -> Result<Option<Frame>, CodecError> {
        let codec = self.codec;
        let decoder = self
            .region_decoder
            .get_or_insert_with(|| make_decoder(codec));
        let patch = decoder.decode(data, rect.w, rect.h)?;
        let Some(picture) = self.composite.as_mut() else {
            return Ok(None);
        };
        if (picture.width, picture.height) != stream
            || picture.width < rect.x + rect.w
            || picture.height < rect.y + rect.h
        {
            return Ok(None);
        }
        composite_patch(picture, rect, &patch);
        Ok(self.composite.clone())
    }

    /// Start an accepted print job: build the assembler from the verified
    /// offer and tell the host to stream the document.
    async fn begin_print(&mut self, offer: message::PrintOffer) {
        let id = offer.id;
        match opacusr_transport::print::PrintAssembler::new(
            id,
            &offer.name,
            offer.size,
            offer.sha256,
        ) {
            Ok(a) => {
                self.pending_print = Some(PendingPrint {
                    assembler: Some(a),
                    offer,
                });
                let _ = self
                    .session
                    .send_msg(&Message::PrintAccept(message::PrintAccept { id }))
                    .await;
            }
            Err(e) => {
                let _ = self
                    .session
                    .send_msg(&Message::PrintResult(message::PrintResult {
                        id,
                        ok: false,
                        printer: None,
                        error: Some(e.clone()),
                    }))
                    .await;
                let _ = self.events.send(ClientEvent::PrintDone {
                    id,
                    ok: false,
                    printer: None,
                    error: Some(e),
                });
            }
        }
    }

    /// The document is fully assembled and digest-verified: dispatch it to
    /// the local print system (blocking subprocess — moved off the async
    /// worker) and answer the host with the final `PrintResult`.
    async fn finish_print(&mut self) {
        let Some(pending) = self.pending_print.as_mut() else {
            return;
        };
        let id = pending.offer.id;
        let Some(assembler) = pending.assembler.take() else {
            return;
        };
        match assembler.finish() {
            Ok(path) => {
                let dispatch = self.settings.print_dispatch.clone();
                let outcome = match dispatch {
                    Some(d) => tokio::task::spawn_blocking(move || (d.0)(&path))
                        .await
                        .unwrap_or_else(|e| Err(format!("dispatch task: {e}"))),
                    None => tokio::task::spawn_blocking(move || crate::print::dispatch_file(&path))
                        .await
                        .unwrap_or_else(|e| Err(format!("dispatch task: {e}"))),
                };
                let (ok, printer, error) = match &outcome {
                    Ok(pr) => (true, pr.clone(), None),
                    Err(e) => (false, None, Some(e.clone())),
                };
                let _ = self
                    .session
                    .send_msg(&Message::PrintResult(message::PrintResult {
                        id,
                        ok,
                        printer: printer.clone(),
                        error: error.clone(),
                    }))
                    .await;
                let _ = self.events.send(ClientEvent::PrintDone {
                    id,
                    ok,
                    printer,
                    error,
                });
                self.pending_print = None;
            }
            Err(e) => {
                self.pending_print = None;
                let _ = self
                    .session
                    .send_msg(&Message::PrintResult(message::PrintResult {
                        id,
                        ok: false,
                        printer: None,
                        error: Some(e.clone()),
                    }))
                    .await;
                let _ = self.events.send(ClientEvent::PrintDone {
                    id,
                    ok: false,
                    printer: None,
                    error: Some(e),
                });
            }
        }
    }

    /// Inbound message → event: returns `Some(closed)` when the session
    /// must end (host `Bye`, transport error…).
    async fn handle_message(&mut self, msg: Message) -> Option<ClientEvent> {
        match msg {
            Message::VideoFrame(frame) => {
                self.screen = (frame.width, frame.height);
                self.frames_since_stats = self.frames_since_stats.saturating_add(1);
                // Transit-loss accounting: the seq is strictly monotonic
                // per session; every skipped number is a frame the host
                // sent (or the transport promised) that never arrived.
                // Reliable channels keep this at zero; a future lossy
                // path (or a buggy peer skipping seqs) lights it up.
                if let Some(last) = self.last_video_seq {
                    let lost = video_seq_gap(last, frame.seq);
                    if lost > 0 {
                        self.frames_lost = self.frames_lost.saturating_add(lost);
                        let _ = self.events.send(ClientEvent::FramesLost(self.frames_lost));
                    }
                }
                self.last_video_seq = Some(frame.seq);
                // Arrival jitter (RFC 3550-ish): smooth the inter-arrival
                // time, then EWMA the deviation from that smooth estimate.
                let now = Instant::now();
                if let Some(prev) = self.last_frame_arrival {
                    let delta = now.duration_since(prev).as_secs_f32() * 1000.0;
                    self.smoothed_delta_ms = if self.smoothed_delta_ms == 0.0 {
                        delta
                    } else {
                        self.smoothed_delta_ms + (delta - self.smoothed_delta_ms) / 16.0
                    };
                    let sample = (delta - self.smoothed_delta_ms).abs();
                    self.jitter_ms = if self.jitter_ms == 0.0 {
                        sample
                    } else {
                        self.jitter_ms + (sample - self.jitter_ms) / 16.0
                    };
                }
                self.last_frame_arrival = Some(now);
                let wire_bytes = frame.data.len() as u32;
                // proto v11: `region: None` = full frame (replaces the
                // composited picture); `Some(rect)` = a dirty patch decoded
                // through its own context and blitted over the picture.
                let decoded = match frame.region {
                    None => self
                        .decoder
                        .decode(&frame.data, frame.width, frame.height)
                        .map(|f| {
                            self.composite = Some(f.clone());
                            Some(f)
                        }),
                    Some(rect) => {
                        self.decode_region(&frame.data, rect, (frame.width, frame.height))
                    }
                };
                match decoded {
                    Ok(Some(f)) => {
                        let _ = self.events.send(ClientEvent::Frame {
                            frame: f,
                            wire_bytes,
                        });
                    }
                    Ok(None) => {
                        // A patch the picture cannot accept yet (no full
                        // frame / geometry moved on): dropping is safe — the
                        // next full frame re-baselines the composite.
                        tracing::debug!(target: "opacusr", "region patch dropped (stale picture)");
                    }
                    Err(e) => {
                        let _ = self
                            .events
                            .send(ClientEvent::Notice(format!("decode: {e}")));
                    }
                }
            }
            Message::ChatMessage(c) => {
                let _ = self.events.send(ClientEvent::Chat {
                    text: c.text,
                    ts_ms: c.ts_ms,
                });
            }
            Message::ClipboardText(c) => {
                if self.settings.clipboard_sync {
                    if c.text.len() > opacusr_input::clipboard::CLIPBOARD_MAX_BYTES {
                        tracing::debug!(target: "opacusr", "remote clipboard too large, dropped");
                    } else {
                        let content = ClipContent::Text(c.text.clone());
                        set_local_clipboard(&c.text);
                        let hash = hash_clip(&content);
                        self.clip_applied = Some(hash);
                        self.clip_sent = Some(hash);
                    }
                }
            }
            Message::ClipboardImage(c) => {
                if self.settings.clipboard_sync {
                    if c.png.len() > CLIPBOARD_IMAGE_MAX_PNG_BYTES {
                        tracing::debug!(target: "opacusr", "remote clipboard image too large, dropped");
                    } else {
                        match opacusr_input::clipboard::decode_png(&c.png) {
                            Some((width, height, rgba)) => {
                                let content = ClipContent::Image {
                                    width,
                                    height,
                                    rgba: rgba.clone(),
                                };
                                set_local_clipboard_image(width, height, &rgba);
                                let hash = hash_clip(&content);
                                self.clip_applied = Some(hash);
                                self.clip_sent = Some(hash);
                            }
                            None => {
                                tracing::debug!(target: "opacusr",
                                    "malformed remote clipboard image, dropped");
                            }
                        }
                    }
                }
            }
            Message::ClipboardBegin(b) => {
                if self.settings.clipboard_sync {
                    let kind = match b.kind {
                        message::ClipboardKind::Text => ChunkKind::Text,
                        message::ClipboardKind::Image => ChunkKind::Image,
                    };
                    if let Err(e) =
                        self.clip_chunks
                            .begin(kind, b.width, b.height, b.total_len, b.chunk_size)
                    {
                        tracing::debug!(target: "opacusr",
                            "remote clipboard transfer rejected: {e}");
                    }
                }
            }
            Message::ClipboardChunk(c) => {
                if self.settings.clipboard_sync {
                    match self.clip_chunks.chunk(c.seq, &c.data) {
                        Ok(Some(payload)) => {
                            apply_clipboard_payload(
                                &mut self.clip_applied,
                                &mut self.clip_sent,
                                payload,
                            );
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!(target: "opacusr",
                                "remote clipboard chunk dropped: {e}");
                        }
                    }
                }
            }
            Message::Pong(n) => {
                if let Some(start) = self.ping_times.remove(&n) {
                    let rtt = start.elapsed().as_millis() as u32;
                    let _ = self.events.send(ClientEvent::Rtt(rtt));
                    // Feed the host's adaptive-quality controller.
                    let elapsed = self.stats_started.elapsed().as_secs_f32();
                    let recv_fps = if elapsed >= 1.0 {
                        (self.frames_since_stats as f32 / elapsed).round() as u16
                    } else {
                        0
                    };
                    self.frames_since_stats = 0;
                    self.stats_started = Instant::now();
                    let _ = self
                        .session
                        .send_msg(&Message::LinkStats(message::LinkStats {
                            rtt_ms: rtt,
                            recv_fps,
                            jitter_ms: self.jitter_ms.round().clamp(0.0, 65535.0) as u16,
                        }))
                        .await;
                }
            }
            Message::AudioFrame(frame) => {
                #[cfg(feature = "audio")]
                {
                    if self.player.is_none() {
                        match crate::audio::AudioPlayer::start() {
                            Ok(p) => {
                                p.set_volume(self.audio_volume);
                                p.set_muted(self.audio_muted);
                                self.player = Some(p);
                            }
                            Err(e) => {
                                let _ =
                                    self.events.send(ClientEvent::Notice(format!("audio: {e}")));
                            }
                        }
                    }
                    if let Some(p) = &self.player {
                        p.push(frame.data);
                    }
                }
                #[cfg(not(feature = "audio"))]
                {
                    let _ = frame;
                }
            }
            Message::Bye(reason) => {
                return Some(ClientEvent::Closed(format!("host closed: {reason:?}")));
            }
            Message::CursorShape(c) => {
                let _ = self.events.send(ClientEvent::CursorShape {
                    id: c.id,
                    width: c.width,
                    height: c.height,
                    hotspot_x: c.hotspot_x,
                    hotspot_y: c.hotspot_y,
                    rgba: c.rgba,
                });
            }
            Message::CursorPos(p) => {
                let _ = self.events.send(ClientEvent::CursorPos {
                    x: p.x,
                    y: p.y,
                    visible: p.visible,
                    shape_id: p.shape_id,
                });
            }
            Message::QualityTier(t) => {
                let _ = self.events.send(ClientEvent::QualityTier {
                    tier: t.tier,
                    fps: t.fps,
                    jpeg_quality: t.jpeg_quality,
                    scale_percent: t.scale_percent,
                    enabled: t.enabled,
                });
            }
            Message::HostStats(h) => {
                let _ = self.events.send(ClientEvent::HostStats {
                    encode_ms: h.encode_ms,
                    capture_ms: h.capture_ms,
                    target_fps: h.target_fps,
                });
            }
            Message::PrintOffer(o) => {
                // One job at a time; oversized offers are refused
                // outright (the host enforces the same cap, this is the
                // viewer-side belt against a hostile peer).
                if let Some(p) = &self.pending_print {
                    let _ = self
                        .session
                        .send_msg(&Message::PrintResult(message::PrintResult {
                            id: o.id,
                            ok: false,
                            printer: None,
                            error: Some(format!(
                                "busy: a print job is already in progress (id {})",
                                p.offer.id
                            )),
                        }))
                        .await;
                } else if o.size > opacusr_transport::print::MAX_DOC_BYTES {
                    let _ = self
                        .session
                        .send_msg(&Message::PrintResult(message::PrintResult {
                            id: o.id,
                            ok: false,
                            printer: None,
                            error: Some(format!(
                                "document too large: {} bytes (limit {})",
                                o.size,
                                opacusr_transport::print::MAX_DOC_BYTES
                            )),
                        }))
                        .await;
                } else if self.settings.auto_accept_print {
                    self.begin_print(o).await;
                } else {
                    let _ = self.events.send(ClientEvent::PrintIncoming {
                        id: o.id,
                        name: o.name.clone(),
                        size: o.size,
                        format: o.format,
                    });
                    self.pending_print = Some(PendingPrint {
                        offer: o,
                        assembler: None,
                    });
                }
            }
            Message::PrintChunk(c) => {
                let Some(pending) = self.pending_print.as_mut() else {
                    // Stray chunks with no job → tell the host the job is
                    // gone (it may have cancelled while we were mid-job).
                    let _ = self
                        .session
                        .send_msg(&Message::PrintCancel(message::PrintCancel {
                            id: c.id,
                            reason: "no print job in progress".into(),
                        }))
                        .await;
                    return None;
                };
                if pending.offer.id != c.id {
                    return None; // stale chunk of an already-finished job
                }
                let Some(assembler) = pending.assembler.as_mut() else {
                    return None; // job completing/finishing, ignore tail
                };
                match assembler.push(c.seq, &c.data) {
                    Ok(false) => {}
                    Ok(true) => self.finish_print().await,
                    Err(e) => {
                        let id = pending.offer.id;
                        if let Some(a) = pending.assembler.as_mut() {
                            a.cancel();
                        }
                        self.pending_print = None;
                        let _ = self
                            .session
                            .send_msg(&Message::PrintResult(message::PrintResult {
                                id,
                                ok: false,
                                printer: None,
                                error: Some(e.clone()),
                            }))
                            .await;
                        let _ = self.events.send(ClientEvent::PrintDone {
                            id,
                            ok: false,
                            printer: None,
                            error: Some(e),
                        });
                    }
                }
            }
            Message::PrintCancel(c) => {
                let matched = self
                    .pending_print
                    .as_ref()
                    .is_some_and(|p| p.offer.id == c.id);
                if matched {
                    let pending = self.pending_print.take().expect("checked above");
                    if let Some(mut a) = pending.assembler {
                        a.cancel();
                    }
                    let _ = self.events.send(ClientEvent::PrintCancelled {
                        id: c.id,
                        reason: c.reason.clone(),
                    });
                }
            }
            other => {
                // File-transfer machinery (replies go straight to the wire).
                let (replies, events) = self.ft.on_message(
                    &other,
                    &self.settings.download_dir,
                    self.settings.auto_accept_files,
                );
                for r in replies {
                    let _ = self.session.send_msg(&r).await;
                }
                for ev in events {
                    let _ = self.events.send(map_ft_event(ev));
                }
                match other {
                    Message::TermOpened(t) => {
                        let _ = self.events.send(ClientEvent::TermOpened {
                            id: t.id,
                            ok: t.ok,
                            error: t.error,
                            shell: t.shell,
                        });
                    }
                    Message::TermData(t) => {
                        let _ = self.events.send(ClientEvent::TermData {
                            id: t.id,
                            data: t.data,
                        });
                    }
                    Message::TunnelOpened(t) => {
                        if !t.ok {
                            // Drop the local half: the app sees an immediate
                            // connection reset.
                            if let Some(e) = self.tunnels.remove(&t.id) {
                                let _ = e.writer.send(Vec::new());
                            }
                        }
                        let _ = self.events.send(ClientEvent::TunnelOpened {
                            id: t.id,
                            ok: t.ok,
                            error: t.error,
                        });
                    }
                    Message::TunnelData(t) => {
                        if let Some(e) = self.tunnels.get(&t.id) {
                            let _ = e.writer.send(t.data);
                        }
                    }
                    Message::TunnelClose(t) => {
                        if let Some(e) = self.tunnels.remove(&t.id) {
                            let _ = e.writer.send(Vec::new());
                            let _ = self.events.send(ClientEvent::TunnelClosed { id: t.id });
                        }
                    }
                    Message::ProcList(p) => {
                        let _ = self.events.send(ClientEvent::ProcList {
                            ok: p.ok,
                            error: p.error,
                            entries: p.entries,
                        });
                    }
                    Message::ProcKillResult(r) => {
                        let _ = self.events.send(ClientEvent::ProcKillResult {
                            pid: r.pid,
                            ok: r.ok,
                            error: r.error,
                        });
                    }
                    Message::WolResult(r) => {
                        let _ = self.events.send(ClientEvent::WolResult {
                            ok: r.ok,
                            error: r.error,
                        });
                    }
                    _ => {}
                }
                // Incoming acks advance our outgoing transfers.
                let _ = self.pump_outgoing().await;
            }
        }
        None
    }

    pub fn screen_size(&self) -> (u32, u32) {
        self.screen
    }

    /// Whether the host granted view-only access.
    pub fn view_only(&self) -> bool {
        self.view_only
    }

    /// Host monitors (ids for [`Command::SelectScreen`]).
    pub fn screens(&self) -> &[message::ScreenInfo] {
        &self.screens
    }

    /// Whether the host offered audio streaming.
    pub fn audio_available(&self) -> bool {
        self.audio_available
    }

    /// Whether the host forwards TCP tunnels for this session.
    pub fn tunnel_available(&self) -> bool {
        self.tunnel_available
    }
}

/// Forward a payload to the host as a chunked clipboard transfer (proto
/// v8): `ClipboardBegin` + fixed-size `ClipboardChunk`s.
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
/// equivalent (write the local clipboard, refresh the echo markers).
fn apply_clipboard_payload(
    clip_applied: &mut Option<u64>,
    clip_sent: &mut Option<u64>,
    payload: ChunkPayload,
) {
    match payload {
        ChunkPayload::Text(text) => {
            set_local_clipboard(&text);
            let hash = hash_clip(&ClipContent::Text(text));
            *clip_applied = Some(hash);
            *clip_sent = Some(hash);
        }
        ChunkPayload::Image(_, _, png) => match opacusr_input::clipboard::decode_png(&png) {
            Some((width, height, rgba)) => {
                set_local_clipboard_image(width, height, &rgba);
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
                        "malformed remote chunked clipboard image, dropped");
            }
        },
    }
}

fn map_ft_event(ev: FtEvent) -> ClientEvent {
    match ev {
        FtEvent::ReceivedDone(_, path, verified) => ClientEvent::FtReceivedDone { path, verified },
        FtEvent::SentDone(id, ok) => ClientEvent::FtSentDone { id, ok },
        FtEvent::Progress(id, done, total) => ClientEvent::FtProgress { id, done, total },
        FtEvent::Failed(id, reason) => ClientEvent::FtFailed { id, reason },
    }
}

fn set_local_clipboard(text: &str) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_text(text.to_string());
        }
    }
    #[allow(unused_variables)]
    let _ = text;
}

/// Place a decoded RGBA image on the viewer clipboard (best effort).
fn set_local_clipboard_image(width: u32, height: u32, rgba: &[u8]) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            let _ = cb.set_image(arboard::ImageData {
                width: width as usize,
                height: height as usize,
                bytes: std::borrow::Cow::Borrowed(rgba),
            });
        }
    }
    #[allow(unused_variables)]
    let _ = (width, height, rgba);
}

/// `ws://host[:port]/path` → `host`.
fn relay_host(server_url: &str) -> Result<String, TransportError> {
    let rest = server_url
        .strip_prefix("ws://")
        .or_else(|| server_url.strip_prefix("wss://"))
        .ok_or_else(|| TransportError::Signaling(format!("bad url {server_url}")))?;
    let host_port = rest.split('/').next().unwrap_or(rest);
    Ok(host_port.split(':').next().unwrap_or(host_port).to_string())
}

// ---------------------------------------------------------------------------
// Meeting codes (zero-infra networking Phase 4, docs/serverless.md §3C)
// ---------------------------------------------------------------------------

/// The viewer's half-finished meeting-code connection: the offer-side
/// peer connection + data channels stay alive between the two paste
/// steps — the offer code is created first and shown, the host's
/// answer code arrives later, carried by hand. Drop the value to abort
/// (the peer connection closes with it). iOS has no WebRTC stack — the
/// type and both phase functions are not compiled there.
#[cfg(not(target_os = "ios"))]
pub struct MeetingOffer {
    pc: Arc<RTCPeerConnection>,
    control: Arc<RTCDataChannel>,
    media: Arc<RTCDataChannel>,
    code: String,
}

#[cfg(not(target_os = "ios"))]
impl SessionClient {
    /// Meeting codes, phase 1. The viewer is the offerer — the same
    /// role every other path gives it (`webrtc_via` builds this exact
    /// sequence through the signaling server; here the offer leaves as
    /// a paste code instead): build the peer connection, open the two
    /// data channels, gather ICE and render the code to hand to the
    /// host operator, who feeds it to `opacusr-agent meet`.
    pub async fn create_meeting_offer(
        settings: &SessionSettings,
    ) -> Result<MeetingOffer, TransportError> {
        let pc = new_peer_connection(&settings.webrtc).await?;
        let (control, media) = create_channels(&pc).await?;
        let offer = make_offer(&pc).await?;
        let code = opacusr_transport::meeting::encode_meeting_code(
            opacusr_transport::meeting::MeetingKind::Offer,
            &offer,
        );
        Ok(MeetingOffer {
            pc,
            control,
            media,
            code,
        })
    }
}

#[cfg(not(target_os = "ios"))]
impl MeetingOffer {
    /// The paste code to carry to the host (a few KB of URL-safe
    /// base64; messengers may wrap it — decode tolerates whitespace).
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Meeting codes, phase 2: apply the host's answer code and run the
    /// standard password handshake over the resulting WebRTC transport.
    /// Being called is the moment the answer arrived, so the transport
    /// ICE deadline starts HERE — both sides already hold each other's
    /// candidates (they rode inside the two codes), the checks finish
    /// in seconds even across NATs.
    pub async fn complete(
        self,
        answer_code: &str,
        settings: SessionSettings,
    ) -> Result<(SessionClient, mpsc::UnboundedReceiver<ClientEvent>), TransportError> {
        let answer = opacusr_transport::meeting::decode_meeting_code(
            answer_code,
            opacusr_transport::meeting::MeetingKind::Answer,
        )?;
        accept_answer(&self.pc, &answer).await?;
        let transport = WebRtcTransport::from_offerer(self.pc, self.control, self.media).await?;
        SessionClient::finish_handshake(SecureSession::new(Box::new(transport), None), settings)
            .await
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Blit a `rect.w × rect.h` RGBA patch into `picture` at the rect
/// position (the caller guarantees the geometry fits — the patch path
/// guards it before calling).
fn composite_patch(picture: &mut Frame, rect: message::FrameRect, patch: &Frame) {
    let bpp = 4usize;
    let stride = picture.width as usize * bpp;
    let row = rect.w as usize * bpp;
    for r in 0..rect.h as usize {
        let dst = (rect.y as usize + r) * stride + rect.x as usize * bpp;
        let src = r * row;
        picture.rgba[dst..dst + row].copy_from_slice(&patch.rgba[src..src + row]);
    }
}

/// Frames that went missing between two `VideoFrame` sequence numbers.
/// The host's seq is strictly monotonic and the session channels are
/// reliable-ordered, so a healthy pair always yields 0; a positive gap
/// means the frames with `last + 1 .. seq` never arrived (a lossy
/// transport path, or a peer bug — both worth showing in the stats).
/// A seq that goes BACKWARD or repeats is ignored (nothing to count,
/// never resynchronize backwards).
fn video_seq_gap(last: u64, seq: u64) -> u64 {
    seq.saturating_sub(last).saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seq_gap_counts_missing_frames() {
        assert_eq!(video_seq_gap(0, 1), 0); // consecutive — nothing lost
        assert_eq!(video_seq_gap(9, 10), 0);
        assert_eq!(video_seq_gap(9, 13), 3); // 10, 11, 12 vanished
        assert_eq!(video_seq_gap(0, 7), 6);
    }

    fn solid(w: u32, h: u32, c: [u8; 4]) -> Frame {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            rgba.extend_from_slice(&c);
        }
        Frame::new(w, h, rgba)
    }

    #[test]
    fn composite_patch_blits_the_rectangle() {
        let mut picture = solid(100, 80, [1, 2, 3, 255]);
        let patch = solid(8, 4, [200, 0, 0, 255]);
        composite_patch(
            &mut picture,
            message::FrameRect {
                x: 40,
                y: 20,
                w: 8,
                h: 4,
            },
            &patch,
        );
        let px = |x: u32, y: u32| {
            let off = ((y * 100 + x) * 4) as usize;
            [
                picture.rgba[off],
                picture.rgba[off + 1],
                picture.rgba[off + 2],
            ]
        };
        assert_eq!(px(40, 20), [200, 0, 0]); // inside the patch
        assert_eq!(px(47, 23), [200, 0, 0]); // last patch pixel
        assert_eq!(px(48, 20), [1, 2, 3]); // right of the patch — untouched
        assert_eq!(px(40, 24), [1, 2, 3]); // below the patch — untouched
        assert_eq!(px(39, 20), [1, 2, 3]); // left of the patch — untouched
    }

    #[test]
    fn seq_gap_ignores_replays_and_reordering() {
        // A repeated or backward seq must never inflate the counter.
        assert_eq!(video_seq_gap(13, 13), 0);
        assert_eq!(video_seq_gap(13, 5), 0);
        assert_eq!(video_seq_gap(13, 0), 0);
    }

    #[test]
    fn seq_gap_saturates_instead_of_overflowing() {
        assert_eq!(video_seq_gap(0, u64::MAX), u64::MAX.saturating_sub(1));
    }
}
