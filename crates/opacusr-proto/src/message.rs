//! Session messages exchanged between the viewing client and the host agent
//! (after signaling, over `Channel::Control` / `Channel::Media`).

use serde::{Deserialize, Serialize};

/// Crypto payload wrapper used when the underlying transport does not
/// provide confidentiality (plain TCP / relay). The whole bincode-encoded
/// [`Message`] is sealed into `ciphertext` (which includes the 16-byte
/// Poly1305 tag). `counter` is a strict monotonic per-direction nonce.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CryptoEnvelope {
    pub counter: u64,
    pub ciphertext: Vec<u8>,
}

/// Protocol codec negotiated for the video stream. v0.1 ships JPEG full
/// frames; v0.2 adds H.264 (Cisco OpenH264); v0.19 adds AV1 (rav1e/rav1d).
/// New variants must be appended so bincode discriminants stay stable
/// across versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecId {
    Jpeg,
    /// H.264 via the BSD-licensed Cisco OpenH264 implementation.
    H264,
    /// AV1 via the pure-Rust rav1e encoder / rav1d decoder pair. Pipelined:
    /// the encoder holds a lookahead window, so a stream starts a few frames
    /// behind the capture. Opt-in (`codec = "av1"` in agent.toml).
    Av1,
}

/// Modifier-key bitmask for [`KeyEvent`].
pub mod mods {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;
}

/// A logical key. Printable characters ride in [`OpKey::Char`]; everything
/// else is an explicit variant so both sides map to their native keycodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpKey {
    Char(char),
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Space,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    CapsLock,
    NumLock,
    PrintScreen,
    ContextMenu,
}

/// Mouse button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButtonId {
    Left,
    Right,
    Middle,
}

/// KDF parameters chosen by the host for password derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    /// Argon2 memory cost, KiB.
    pub m_cost_kib: u32,
    /// Argon2 time cost (iterations).
    pub t_cost: u32,
    /// Argon2 parallelism (lanes).
    pub parallelism: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // ~19 MiB, 3 passes, 1 lane: fast enough on phones, strong enough
        // for an interactive remote-desktop password.
        Self {
            m_cost_kib: 19_456,
            t_cost: 3,
            parallelism: 1,
        }
    }
}

/// First message sent by both peers on the control channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub proto_version: u32,
    pub app_version: String,
    pub platform: crate::Platform,
    pub display_name: String,
    /// `true` = host agent, `false` = viewer.
    pub is_agent: bool,
    /// Host → viewer only: the host's assigned 9-digit ID. Lets the
    /// viewer bind a direct-LAN address to an ID (reconnect by ID
    /// without any discovery) and verify it dialed the right machine.
    /// `None` from older hosts and from viewers — the field is new, so
    /// serde defaults keep the wire shape compatible in both directions.
    #[serde(default)]
    pub host_id: Option<crate::PeerId>,
}

/// Host → viewer: prove you know the password.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthChallenge {
    /// Per-session random salt for PSK derivation.
    pub salt: [u8; 16],
    /// Per-session random nonce to be signed.
    pub nonce: [u8; 16],
    pub kdf: KdfParams,
}

/// Viewer → host: HMAC proof over the challenge nonce, plus an optional
/// RFC 6238 TOTP code (second factor). Hosts that require 2FA reject
/// responses without a valid code.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub proof: [u8; 32],
    #[serde(default)]
    pub totp: Option<String>,
    /// Viewer device identity: the Ed25519 public key whose holder signed
    /// `identity_message(nonce, salt)` in `identity_sig` (proto v13).
    /// `None` = the viewer runs an older build or opted out; the host
    /// falls back to the name-based ACL layer only.
    #[serde(default)]
    pub identity_pub: Option<[u8; 32]>,
    /// Ed25519 signature over the auth challenge (`nonce ‖ salt`),
    /// made with the key of `identity_pub`. Present only together with
    /// `identity_pub`; the host verifies it after the password proof.
    /// 64 raw bytes (`Vec` — serde has no array impls past 32).
    #[serde(default)]
    pub identity_sig: Option<Vec<u8>>,
}

/// Host → viewer: authentication verdict + session salt for key derivation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResult {
    pub ok: bool,
    pub error: Option<String>,
    /// Random salt used with the verified PSK to derive the session key.
    pub session_salt: [u8; 16],
}

/// Host → viewer: session capabilities (sent after successful auth).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionAccept {
    pub screen_w: u32,
    pub screen_h: u32,
    pub codec: CodecId,
    pub fps_hint: u8,
    /// `true` = the host granted *viewing* only: input, files and terminal
    /// are ignored by the host regardless of what the viewer sends.
    pub view_only: bool,
    /// Monitors available for streaming (see [`SelectScreen`]).
    pub screens: Vec<ScreenInfo>,
    /// `true` = the host can stream audio on request (`AudioControl`).
    pub audio_available: bool,
    /// `true` = the host records this session to a video file (opt-in
    /// policy). The viewer UI should show a recording indicator.
    #[serde(default)]
    pub recording: bool,
    /// `true` = the host forwards TCP tunnels for this session (tunnel
    /// policy enabled, full-control session). Viewers use [`TunnelOpen`]
    /// only after seeing this.
    #[serde(default)]
    pub tunnel: bool,
}

/// One selectable monitor/screen of the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenInfo {
    /// Stable within one session; used in [`SelectScreen`].
    pub id: u32,
    pub name: String,
    pub w: u32,
    pub h: u32,
    /// `true` for the monitor streamed right now.
    pub active: bool,
}

/// Where the streamed output sits inside the compositor's desktop —
/// host-internal contract, NOT a wire type. The capture backend fills it
/// from the Wayland output layout; the host session hands it to the
/// input injector, whose absolute-pointer device is mapped over the
/// whole desktop by the compositor and therefore needs this translation
/// to land remote clicks on the streamed monitor. Everything else (other
/// backends, other injectors, single-monitor hosts) ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputMapping {
    /// Logical top-left of the streamed output in desktop space.
    pub out_x: i32,
    pub out_y: i32,
    /// Logical size of the streamed output (compositor space).
    pub logical_w: u32,
    pub logical_h: u32,
    /// Logical bounding box of ALL outputs: the [0, 1] space of an
    /// absolute pointer maps over exactly this rect.
    pub bbox_x: i32,
    pub bbox_y: i32,
    pub bbox_w: u32,
    pub bbox_h: u32,
}

/// Host → viewer: session refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReject {
    pub reason: String,
}

/// Viewer → host: change streaming parameters.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct QualitySet {
    pub fps: u8,
    /// JPEG quality 1..=100.
    pub jpeg_quality: u8,
    /// Downscale percentage (100 = native resolution).
    pub scale_percent: u16,
}

/// Viewer → host: periodic link-quality report (measured RTT, the
/// frame rate the viewer actually received and the frame-arrival jitter
/// it measures). The host feeds this into the adaptive-quality
/// controller.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LinkStats {
    pub rtt_ms: u32,
    pub recv_fps: u16,
    /// EWMA of |inter-arrival − smoothed inter-arrival| in ms (RFC 3550
    /// style); 0 = unknown (first report).
    pub jitter_ms: u16,
}

/// Viewer → host: stream a different monitor (id from `SessionAccept.screens`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SelectScreen {
    pub id: u32,
}

/// Viewer → host: enable/disable audio streaming.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AudioControl {
    pub enable: bool,
}

/// Host → viewer: one Opus-encoded audio packet
/// (48 kHz mono, 20 ms, s16le source). Carried on [`crate::Channel::Media`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioFrame {
    pub seq: u32,
    pub data: Vec<u8>,
}

/// A sub-rectangle of the stream picture (pixels, `y` grows downward).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Host → viewer: one compressed video frame.
///
/// `region == None` is the full-frame contract (JPEG and AV1 always, H.264
/// whenever the whole picture is sent). When a region is set (proto v11,
/// H.264 incremental encode), `data` carries ONLY that rectangle and the
/// viewer composites it over the previous picture; `width`/`height` still
/// describe the whole stream and stay authoritative for `self.screen`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub codec: CodecId,
    pub data: Vec<u8>,
    /// Dirty-region patch (H.264 incremental encode); `None` = full frame.
    pub region: Option<FrameRect>,
}

/// Viewer → host: move cursor to absolute remote-screen pixel.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MouseMove {
    pub x: u32,
    pub y: u32,
}

/// Viewer → host: press/release a mouse button at a position.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MouseButton {
    pub x: u32,
    pub y: u32,
    pub button: MouseButtonId,
    pub down: bool,
}

/// Viewer → host: scroll wheel delta (positive = up / right).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MouseWheel {
    pub x: u32,
    pub y: u32,
    pub dx: i32,
    pub dy: i32,
}

/// Viewer → host: key press/release with modifiers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct KeyEvent {
    pub key: OpKey,
    pub mods: u8,
    pub down: bool,
}

/// Viewer → host: inject a text string (mobile keyboards, IME).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextInput {
    pub text: String,
}

/// Either side → other: sync a text clipboard snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardText {
    pub text: String,
}

/// Either side → other: sync an image clipboard snapshot (PNG-encoded
/// RGBA; the receiver decodes and places it on the system clipboard).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardImage {
    pub width: u32,
    pub height: u32,
    /// PNG bytes; senders cap at 6 MiB (transport frame limit is 8 MiB).
    pub png: Vec<u8>,
}

/// Which payload a chunked clipboard transfer carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardKind {
    /// UTF-8 text.
    Text,
    /// PNG-encoded image (see `width`/`height`).
    Image,
}

/// Either side → other: start a chunked clipboard transfer — the escape
/// hatch for payloads that do not fit a single message (text above the
/// 512 KiB text cap, PNG above the 6 MiB single-image cap). The data
/// follows as [`ClipboardChunk`]s on the ordered control channel; the
/// receiver applies the assembled payload exactly like the equivalent
/// single message. A receiver keeps at most one transfer in flight; a
/// new `ClipboardBegin` replaces a stale partial one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardBegin {
    /// Sender-unique within one direction; discriminates re-sends.
    pub transfer_id: u32,
    pub kind: ClipboardKind,
    /// Decoded image dimensions (0 for text; receivers trust the decoded
    /// PNG dimensions, these are informational).
    pub width: u32,
    pub height: u32,
    /// Exact payload length across all chunks.
    pub total_len: u64,
    /// Every chunk carries `chunk_size` bytes except the last.
    pub chunk_size: u32,
}

/// Either side → other: one chunk of a chunked clipboard transfer.
/// `seq` counts chunks from 0; the receiver enforces order and the
/// declared total.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardChunk {
    pub transfer_id: u32,
    pub seq: u32,
    pub data: Vec<u8>,
}

/// Either side → other: one chat bubble.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub text: String,
    pub ts_ms: u64,
}

/// Sender → receiver: offer a file. `sha256` covers the whole file so the
/// receiver can verify integrity on completion. `rel_path` (proto v15)
/// carries the file's position INSIDE a dropped folder — the receiver
/// rebuilds the tree under its incoming directory; plain files send
/// `None` and land flat, exactly like before. Every component is
/// re-sanitized on receive, so a hostile `rel_path` cannot escape the
/// incoming directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtOffer {
    pub id: u32,
    pub name: String,
    pub size: u64,
    pub chunk_size: u32,
    pub sha256: [u8; 32],
    pub rel_path: Option<String>,
}

/// Receiver → sender: accept transfer, possibly resuming from `offset`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FtAccept {
    pub id: u32,
    pub offset: u64,
}

/// Receiver → sender: refuse the transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtReject {
    pub id: u32,
    pub reason: String,
}

/// Sender → receiver: one file chunk. `seq` counts chunks from 0.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtChunk {
    pub id: u32,
    pub seq: u64,
    pub data: Vec<u8>,
}

/// Receiver → sender: cumulative ack — all chunks `seq <= acked_seq` are
/// durably written.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FtAck {
    pub id: u32,
    pub acked_seq: u64,
}

/// Sender → receiver: transfer finished.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FtComplete {
    pub id: u32,
    /// Receiver-side sha256 matched the offer.
    pub verified: bool,
}

/// Either side → other: abort transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtCancel {
    pub id: u32,
    pub reason: String,
}

/// Viewer → host: open a remote terminal of the given size.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TermOpen {
    pub id: u32,
    pub rows: u16,
    pub cols: u16,
}

/// Host → viewer: terminal spawned or failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermOpened {
    pub id: u32,
    pub ok: bool,
    pub error: Option<String>,
    pub shell: String,
}

/// Both directions: raw PTY bytes (output host→viewer, input viewer→host).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TermData {
    pub id: u32,
    pub data: Vec<u8>,
}

/// Viewer → host: terminal resized.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TermResize {
    pub id: u32,
    pub rows: u16,
    pub cols: u16,
}

/// Either side → other: close terminal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TermClose {
    pub id: u32,
}

/// Viewer → host: open a TCP connection from the host to `host:port`
/// (SSH-style local forwarding). The host's tunnel policy decides whether
/// the target is allowed; view-only sessions always refuse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelOpen {
    pub id: u32,
    pub host: String,
    pub port: u16,
}

/// Host → viewer: tunnel connection established or refused/failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelOpened {
    pub id: u32,
    pub ok: bool,
    pub error: Option<String>,
}

/// Both directions: raw tunnel payload bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelData {
    pub id: u32,
    pub data: Vec<u8>,
}

/// Either side → other: close a tunnel connection (aborts it on the peer).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TunnelClose {
    pub id: u32,
}

/// Host → viewer: one cursor bitmap (shape). Sent when the remote pointer
/// changes appearance (arrow → text caret → resize → busy…); the viewer
/// caches shapes by `id` and only needs the latest one per [`CursorPos`].
/// `rgba` is straight-alpha `width * height * 4` bytes; `hotspot_x/y` is
/// the pixel inside the bitmap that sits on the cursor position.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorShape {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub rgba: Vec<u8>,
}

/// Host → viewer: cursor position (hotspot in *streamed-screen* pixel
/// coordinates, so it lines up with `VideoFrame` geometry). Coordinates may
/// be negative / out of range when the pointer sits on a monitor that is
/// not being streamed — the viewer hides the overlay then. `shape_id`
/// refers to a previously sent [`CursorShape`]; when the viewer has not
/// seen it yet the position is applied but nothing is drawn until the
/// shape arrives.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CursorPos {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_id: u64,
}

/// Reason a session ended.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ByeReason {
    Normal,
    Error(String),
}

/// Every application-level message of an established session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Message {
    // --- handshake / auth ---
    Hello(Hello),
    AuthChallenge(AuthChallenge),
    AuthResponse(AuthResponse),
    AuthResult(AuthResult),

    // --- session control ---
    SessionAccept(SessionAccept),
    SessionReject(SessionReject),
    QualitySet(QualitySet),
    /// `true` = pause the stream, `false` = resume.
    Pause(bool),
    /// Transport-level liveness probe (carries a monotonic counter).
    Ping(u64),
    Pong(u64),
    /// Viewer → host: link-quality report for adaptive streaming.
    LinkStats(LinkStats),
    /// Viewer → host: switch the streamed monitor.
    SelectScreen(SelectScreen),
    /// Viewer → host: start/stop the audio stream.
    AudioControl(AudioControl),
    /// Host → viewer: one Opus audio packet.
    AudioFrame(AudioFrame),
    Bye(ByeReason),

    // --- desktop streaming ---
    VideoFrame(VideoFrame),

    // --- input ---
    MouseMove(MouseMove),
    MouseButton(MouseButton),
    MouseWheel(MouseWheel),
    KeyEvent(KeyEvent),
    TextInput(TextInput),

    // --- clipboard ---
    ClipboardText(ClipboardText),
    ClipboardImage(ClipboardImage),

    // --- chat ---
    ChatMessage(ChatMessage),

    // --- file transfer ---
    FtOffer(FtOffer),
    FtAccept(FtAccept),
    FtReject(FtReject),
    FtChunk(FtChunk),
    FtAck(FtAck),
    FtComplete(FtComplete),
    FtCancel(FtCancel),

    // --- terminal ---
    TermOpen(TermOpen),
    TermOpened(TermOpened),
    TermData(TermData),
    TermResize(TermResize),
    TermClose(TermClose),

    // --- TCP tunnel ---
    TunnelOpen(TunnelOpen),
    TunnelOpened(TunnelOpened),
    TunnelData(TunnelData),
    TunnelClose(TunnelClose),

    // --- remote cursor ---
    /// Host → viewer: pointer appearance changed.
    CursorShape(CursorShape),
    /// Host → viewer: pointer moved (hotspot position in screen pixels).
    CursorPos(CursorPos),

    // --- adaptive quality ---
    /// Host → viewer: the adaptive-quality controller's current state
    /// (sent after `SessionAccept`, on every tier change and when manual
    /// settings disable the controller).
    QualityTier(QualityTier),

    // --- chunked clipboard ---
    ClipboardBegin(ClipboardBegin),
    ClipboardChunk(ClipboardChunk),

    // --- session UX (proto v10; appended last so bincode discriminants
    // of every earlier variant stay stable) ---
    /// Host → viewer: host-side pipeline snapshot (encode/capture wall
    /// time, current target fps) for the session stats panel.
    HostStats(HostStats),
    /// Viewer → host: `true` = hand quality control back to the adaptive
    /// controller (the «Авто» preset undoes a previous manual setting);
    /// `false` = disable it again. The host answers with `QualityTier`.
    AdaptiveQuality(bool),

    // --- print channel (proto v12; appended last so bincode discriminants
    // of every earlier variant stay stable) ---
    /// Host → viewer: offer a document for printing on the viewer's local
    /// printer (`PrintFormat`, size, SHA-256). The viewer answers with
    /// [`Message::PrintAccept`] (chunks follow) or
    /// [`Message::PrintResult`] with `ok = false` (refused).
    PrintOffer(PrintOffer),
    /// Viewer → host: accept the print offer — the host streams the
    /// document as [`Message::PrintChunk`]s immediately.
    PrintAccept(PrintAccept),
    /// Host → viewer: one chunk of the offered document.
    PrintChunk(PrintChunk),
    /// Viewer → host: final verdict for one print job — refusal (before
    /// `PrintAccept`), a SHA-256/integrity failure, or the outcome of the
    /// local print dispatch. Exactly one per job.
    PrintResult(PrintResult),
    /// Either side: abort a print job (host timeout while the viewer
    /// decides, viewer refuses mid-stream, session teardown).
    PrintCancel(PrintCancel),

    // --- process/task control (proto v16; appended last so bincode
    // discriminants of every earlier variant stay stable) ---
    /// Viewer → host: request a snapshot of the host's process list.
    /// The host answers with one [`Message::ProcList`] (entries sorted by
    /// CPU usage, capped). Desktop hosts only — mobile hosts answer with
    /// `ok = false`.
    ProcListRequest,
    /// Host → viewer: the process-list snapshot, or a refusal (view-only
    /// session, platform without process enumeration).
    ProcList(ProcList),
    /// Viewer → host: terminate a process by pid. The host answers with
    /// one [`Message::ProcKillResult`]. Desktop hosts only.
    ProcKill(ProcKill),
    /// Host → viewer: the outcome of one kill attempt.
    ProcKillResult(ProcKillResult),

    // --- Wake-on-LAN relay (proto v17; appended last so bincode
    // discriminants of every earlier variant stay stable) ---
    /// Viewer → host: broadcast a Wake-on-LAN magic packet for [`WolSend::mac`]
    /// on the host's network. The host answers with one [`Message::WolResult`].
    /// Desktop hosts only — mobile hosts answer `ok = false`.
    WolSend(WolSend),
    /// Host → viewer: the outcome of one WoL broadcast attempt.
    WolResult(WolResult),
}

/// Document format of a print job ([`PrintOffer`]). Drives the viewer's
/// local dispatch (CUPS `lp` and the Windows print verb both handle these
/// natively); new formats must be appended so bincode discriminants stay
/// stable across versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintFormat {
    /// PDF document (what print-to-PDF queues and virtual printers emit).
    Pdf,
    /// PNG image (screenshot-style documents).
    Png,
}

/// Host → viewer: offer a document to print on the viewer's local
/// printer. `sha256` covers the whole document so the viewer can verify
/// integrity before anything touches paper. `chunk_size` bytes ride in
/// every [`PrintChunk`] except the last.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintOffer {
    /// Sender-unique within one session.
    pub id: u32,
    /// Human-readable document name (spool file name; never a path).
    pub name: String,
    pub format: PrintFormat,
    /// Exact document length across all chunks.
    pub size: u64,
    pub chunk_size: u32,
    pub sha256: [u8; 32],
}

/// Viewer → host: accept a print offer ([`PrintOffer`]). The host streams
/// the document as [`PrintChunk`]s right away; the verdict comes back as
/// [`PrintResult`]. There is no resume: a job that fails is simply
/// re-offered (the spool file stays on the host).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PrintAccept {
    pub id: u32,
}

/// Host → viewer: one chunk of a print document. `seq` counts chunks
/// from 0; the transport is reliable and ordered, so the viewer enforces
/// strict ordering and the declared total.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintChunk {
    pub id: u32,
    pub seq: u64,
    pub data: Vec<u8>,
}

/// Viewer → host: the final verdict for one print job — either the
/// refusal/failure (before or during the transfer) or the outcome of the
/// local print dispatch. Exactly one `PrintResult` per job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintResult {
    pub id: u32,
    /// `true` = the document reached the local print system.
    pub ok: bool,
    /// Local printer that took the job when known (`lp -d`-style name);
    /// `None` = the platform default printer (the usual case).
    pub printer: Option<String>,
    /// Refusal/integrity/dispatch error when `ok = false`.
    pub error: Option<String>,
}

/// Either side → other: abort a print job (the host gives up while the
/// viewer's user is deciding, the viewer refuses mid-stream, or the
/// session is being torn down). The receiving side drops its job state;
/// the spool file on the host stays for the next attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintCancel {
    pub id: u32,
    pub reason: String,
}

/// Host → viewer: the adaptive-quality controller's current state.
/// `tier` is 0..=3 (0 = full quality, 3 = very constrained link);
/// `fps`/`jpeg_quality`/`scale_percent` are the parameters the host
/// streams with right now. `enabled = false` means the viewer set quality
/// manually (or the host disabled adaptation) — the UI should not display
/// a tier then.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct QualityTier {
    pub tier: u8,
    pub fps: u8,
    pub jpeg_quality: u8,
    pub scale_percent: u16,
    pub enabled: bool,
}

/// Host → viewer: periodic snapshot of the HOST-side streaming pipeline
/// (every 5 s). `encode_ms`/`capture_ms` are EWMAs of the wall time one
/// capture → encode round takes — the numbers the session stats panel
/// shows as «Кодирование» — and `target_fps` is the fps the host is
/// actually ticking at (after adaptive tiers and manual presets), which
/// the panel compares against the received fps.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HostStats {
    /// EWMA of one `encoder.encode()` call, milliseconds.
    pub encode_ms: u32,
    /// EWMA of one `capture.capture()` call, milliseconds.
    pub capture_ms: u32,
    /// fps the host's stream ticker runs at right now.
    pub target_fps: u8,
}

// --- process/task control (proto v16) ------------------------------------

/// One row of the host's process list (proto v16, [`ProcList`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcEntry {
    /// OS process id (the kill key, [`ProcKill`]).
    pub pid: u32,
    /// Process name as the OS reports it (not the full command line).
    pub name: String,
    /// CPU usage percent since the host's previous enumeration tick
    /// (a fresh snapshot every request; can exceed 100 on multi-core
    /// saturation by one process).
    pub cpu: f32,
    /// Resident memory in bytes (the OS pages actually held, not virtual).
    pub memory: u64,
}

/// Host → viewer: the process-list snapshot ([`Message::ProcList`]).
/// `ok = false` carries the refusal/error and an empty list — a view-only
/// session, a mobile host (no process enumeration) or an enumeration
/// failure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcList {
    pub ok: bool,
    pub error: Option<String>,
    /// Sorted by CPU usage descending (name ascending as the tie-break),
    /// capped at the host's row limit.
    pub entries: Vec<ProcEntry>,
}

/// Viewer → host: terminate a process by pid ([`Message::ProcKill`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ProcKill {
    pub pid: u32,
}

/// Host → viewer: the outcome of one kill attempt
/// ([`Message::ProcKillResult`]). Exactly one per [`ProcKill`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcKillResult {
    pub pid: u32,
    /// `true` = the OS accepted the kill request (SIGKILL /
    /// TerminateProcess). The process may still take a moment to exit.
    pub ok: bool,
    /// "no such process", "refused by the OS", … when `ok = false`.
    pub error: Option<String>,
}

// --- Wake-on-LAN relay (proto v17) ----------------------------------------

/// Viewer → host: relay a Wake-on-LAN magic packet
/// ([`Message::WolSend`]). The host broadcasts it on ITS network — the
/// packet crosses only the host's LAN, so this wakes a sleeping machine
/// sitting next to an awake host (never "over the internet": routers do
/// not forward layer-2 broadcast).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WolSend {
    /// Target NIC MAC in any accepted spelling (see [`parse_mac`]) —
    /// validated by the host before anything leaves the socket.
    pub mac: String,
    /// UDP destination port. `0` = the host's default (9, «discard»).
    pub port: u16,
    /// Optional directed-broadcast address (e.g. `192.168.1.255`) for
    /// routed LANs where the global `255.255.255.255` does not reach the
    /// target's subnet. `None`/empty = the global broadcast only.
    pub bcast: Option<String>,
}

/// Host → viewer: the outcome of one [`Message::WolSend`] (proto v17).
/// `ok = true` means the datagrams were handed to the OS on at least one
/// target — best-effort by nature: a sent broadcast is not a guarantee
/// the NIC woke the machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WolResult {
    pub ok: bool,
    /// "bad MAC address …", "all sends failed: …" when `ok = false`.
    pub error: Option<String>,
}

/// Parse a MAC address in any of the spellings the WoL panel accepts:
/// `aa:bb:cc:dd:ee:ff`, `aa-bb-cc-dd-ee-ff`, `aabbccddeeff`
/// (case-insensitive). Returns the six bytes or a human-readable
/// reason. Shared by the host-side sender (the packet is built from
/// these bytes) and the viewer's address book (the stored MAC is
/// normalized from whatever the user typed).
pub fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let t = s.trim();
    let fail = || format!("bad MAC address \"{t}\" — expected aa:bb:cc:dd:ee:ff");
    // Bare 12-hex-digit form: inject the colons so one code path
    // parses every spelling.
    let t = if t.len() == 12 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
        t.as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(":")
    } else {
        t.to_string()
    };
    let sep = if t.contains(':') { ':' } else { '-' };
    let parts: Vec<&str> = t.split(sep).collect();
    if parts.len() != 6 {
        return Err(fail());
    }
    let mut bytes = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        if p.len() != 2 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(fail());
        }
        bytes[i] = u8::from_str_radix(p, 16).map_err(|_| fail())?;
    }
    Ok(bytes)
}

impl Message {
    /// `true` for messages that belong on [`Channel::Media`].
    pub fn channel(&self) -> crate::Channel {
        match self {
            Message::VideoFrame(_) | Message::AudioFrame(_) => crate::Channel::Media,
            _ => crate::Channel::Control,
        }
    }
}
