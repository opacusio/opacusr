//! Agent configuration file (TOML) with safe defaults.
//!
//! Location: `<config_dir>/opacusr/agent.toml`
//! (`~/.config/opacusr/agent.toml` on Linux,
//! `%APPDATA%\opacusr\agent.toml` on Windows, `~/Library/Application
//! Support/opacusr/agent.toml` on macOS).
//!
//! The unattended password is stored in this file with mode 0600 — it must
//! be recoverable to verify challenges. OS-keychain storage is a roadmap
//! item (docs/security.md).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Default virtual-display geometry (`privacy_display = "xvfb"` without
/// an explicit `WxH`).
pub const PRIVACY_DISPLAY_DEFAULT_SIZE: (u32, u32) = (1920, 1080);

/// The `auto` value of `privacy_display` (kept as a const so the Default
/// impl and the config printer share one source).
pub const PRIVACY_DISPLAY_AUTO: &str = "auto";

/// Resolved `privacy_display` config value (privacy mode v2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyDisplayPref {
    /// Never spawn a virtual display — privacy mode always blanks the
    /// physical displays (v1).
    Off,
    /// Prefer a dedicated virtual display when the platform can provide
    /// one (Linux/X11: Xvfb with the default geometry); fall back to v1
    /// display blanking. The default.
    Auto,
    /// Prefer a dedicated virtual display with an explicit geometry
    /// (`xvfb:1280x800`).
    Xvfb(u32, u32),
}

impl PrivacyDisplayPref {
    /// Parse the config string. Fail-open: unknown values and malformed
    /// geometries resolve to [`PrivacyDisplayPref::Auto`], mirroring the
    /// other free-form config keys (`capture`, `tunnel`).
    pub fn parse(s: &str) -> Self {
        let s = s.trim().to_ascii_lowercase();
        if s == "off" || s == "blank" {
            return Self::Off;
        }
        if s.is_empty() || s == PRIVACY_DISPLAY_AUTO {
            return Self::Auto;
        }
        if s == "xvfb" {
            return Self::Xvfb(
                PRIVACY_DISPLAY_DEFAULT_SIZE.0,
                PRIVACY_DISPLAY_DEFAULT_SIZE.1,
            );
        }
        if let Some(rest) = s.strip_prefix("xvfb:") {
            if let Some((w, h)) = rest.split_once('x') {
                if let (Ok(w), Ok(h)) = (w.trim().parse::<u32>(), h.trim().parse::<u32>()) {
                    if (1..=16384).contains(&w) && (1..=16384).contains(&h) {
                        return Self::Xvfb(w, h);
                    }
                }
            }
        }
        Self::Auto
    }
}

/// Permission level granted to a viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Permission {
    /// Full control (input, files, terminal).
    Full,
    /// Watch only: the host ignores input, file and terminal messages.
    ViewOnly,
    /// Reject the connection outright.
    Deny,
}

impl Permission {
    /// Parse a config string (`full` | `view-only` | `view` | `deny`).
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "view-only" | "view_only" | "view" | "viewonly" => Self::ViewOnly,
            "deny" | "reject" | "blocked" => Self::Deny,
            _ => Self::Full,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Full => "full",
            Permission::ViewOnly => "view-only",
            Permission::Deny => "deny",
        }
    }
}

/// How many viewers may share one host simultaneously, and what the
/// extras are allowed to do (the `viewers` config key). The counter is
/// enforced on every accept path (signaling, LAN, meeting codes) and
/// checked atomically, so two racing requests cannot both slip through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerPolicy {
    /// One viewer at a time (the default): a second viewer's session is
    /// refused with an explicit «host is busy» reason — the
    /// TeamViewer-style posture. Today's default since v0.19.0: before
    /// the policy existed any number of viewers could connect freely.
    Single,
    /// Observation mode: the FIRST viewer keeps the negotiated
    /// permission; while a controller is active every additional viewer
    /// is FORCED view-only (they watch the same host instead of
    /// fighting over the input). The optional number bounds the TOTAL
    /// concurrent sessions (`observe=5`); plain `observe` is unbounded.
    Observe(Option<usize>),
    /// Up to N simultaneous viewers, each keeping its negotiated
    /// permission (multiple controllers — for trusted setups like pair
    /// programming; every session still injects input, so expect
    /// fighting cursors).
    Multi(usize),
}

/// Valid range for the numeric limits (`observe=N`, `multi=N`): each
/// viewer opens its own capture + encoder, so the policy caps the
/// fleet size at something a host can survive.
const VIEWERS_LIMIT_MAX: usize = 16;

impl ViewerPolicy {
    /// Parse the config string. Fail-closed: unknown values and limits
    /// outside `1..=16` resolve to [`ViewerPolicy::Single`] (the safe
    /// default — an unparseable policy must never WIDEN what viewers
    /// may do).
    pub fn parse(s: &str) -> Self {
        let s = s.trim().to_ascii_lowercase();
        if s.is_empty() || s == "single" || s == "one" {
            return Self::Single;
        }
        // A bare number reads as `multi=N` (`viewers = 3`).
        if let Ok(n) = s.parse::<usize>() {
            return Self::limit_multi(n);
        }
        let (kind, num) = match s.split_once(['=', ':']) {
            Some((k, n)) => (k.trim(), Some(n.trim().parse::<usize>())),
            None => (s.as_str(), None),
        };
        match kind {
            "observe" | "observer" => match num {
                None => Self::Observe(None),
                Some(Ok(n)) if (1..=VIEWERS_LIMIT_MAX).contains(&n) => Self::Observe(Some(n)),
                _ => Self::Single,
            },
            "multi" => match num {
                None => Self::limit_multi(2),
                Some(Ok(n)) => Self::limit_multi(n),
                Some(Err(_)) => Self::Single,
            },
            _ => Self::Single,
        }
    }

    /// `multi=N` with the range check; out-of-range N falls back to
    /// Single (fail-closed).
    fn limit_multi(n: usize) -> Self {
        if (1..=VIEWERS_LIMIT_MAX).contains(&n) {
            Self::Multi(n)
        } else {
            Self::Single
        }
    }

    /// The canonical config string (round-trips through [`parse`]).
    pub fn as_str(self) -> String {
        match self {
            Self::Single => "single".into(),
            Self::Observe(None) => "observe".into(),
            Self::Observe(Some(n)) => format!("observe={n}"),
            Self::Multi(n) => format!("multi={n}"),
        }
    }
}

/// One ACL entry. Two matching modes:
/// * `peer_fingerprint` non-empty — the rule matches a VERIFIED viewer
///   device identity (lowercase hex SHA-256 of the Ed25519 public key,
///   see `opacusr-crypto::identity`). The fingerprint is proven by a
///   per-session challenge signature in the handshake, so these rules do
///   not depend on self-reported names. They are applied AFTER the
///   password handshake and refine the pre-handshake decision.
/// * `peer_fingerprint` empty — legacy rule matching the viewer's
///   self-reported display name (case-insensitive), applied before the
///   handshake exactly as before.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AclRule {
    pub peer: String,
    pub permission: String,
    /// Empty = a legacy name-based rule. Set = match this device
    /// fingerprint (case-insensitive) after its signature verifies.
    #[serde(default)]
    pub peer_fingerprint: String,
}

/// Agent settings.
///
/// NOTE: deliberately NOT `deny_unknown_fields` — a config written by a
/// NEWER build (e.g. after a downgrade via `<exe>.opacusr-old`) must load
/// with its unknown fields ignored, not silently reset to defaults (a
/// reset followed by any save() used to wipe the unattended password).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Signaling server URL, e.g. `ws://relay.example.com:8080/signal`.
    pub server_url: String,
    /// Name shown to viewers.
    pub name: String,
    /// Unattended access password (plaintext fallback; prefer the keychain
    /// via `password_in_keychain`). See `effective_password()`.
    pub password: Option<String>,
    /// `true` = the unattended password lives in the OS keychain and
    /// `password` is empty. Set by `opacusr-agent passwd`.
    pub password_in_keychain: bool,
    /// Streaming frame rate cap.
    pub fps: u8,
    /// JPEG quality 1..=100.
    pub jpeg_quality: u8,
    /// Downscale percent (100 = native).
    pub scale_percent: u16,
    /// Automatically accept incoming file transfers.
    pub auto_accept_files: bool,
    /// Where received files land.
    pub download_dir: PathBuf,
    /// TCP port for direct LAN sessions (`--allow-lan`).
    pub lan_port: u16,
    /// Accept direct TCP LAN sessions (`ip:port`) on `lan_port`: serves
    /// the listener and advertises the direct-LAN `lan` TXT record over
    /// mDNS so viewers on this network can connect without a signaling
    /// server. Sessions are still password-gated (unattended access
    /// rules apply). `--allow-lan` overrides this to `true` for one run.
    pub allow_lan: bool,
    /// STUN/TURN servers (one URL per entry; `user:pass@host` style TURN
    /// URLs are parsed by the app layer).
    pub ice_urls: Vec<String>,
    /// Outbound proxy for the internet-facing paths (signaling WebSocket
    /// and the TCP relay): `socks5://[user:pass@]host:port` (default port
    /// 1080) or `http://[user:pass@]host:port` (explicit port). Empty =
    /// direct. WebRTC ICE/UDP traffic does not go through the proxy —
    /// behind strict firewalls the transport ladder lands on the relay.
    pub proxy: String,
    /// Video codec: `auto` (H.264 when built with it, else JPEG), `jpeg`,
    /// `h264`, or `av1` (falls back like `auto` when the feature is
    /// compiled out; see docs/codecs.md for the AV1 trade-offs).
    pub codec: String,
    /// Synchronize the clipboard with connected viewers (both directions).
    pub clipboard_sync: bool,
    /// Adapt fps/quality/scale to the measured link quality.
    pub adaptive_quality: bool,
    /// H.264 incremental/region encode (proto v11, default on): the host
    /// diffs consecutive captured frames, sends nothing at all while the
    /// screen is pixel-identical (no encoder call, no wire traffic), and
    /// streams small dirty-region patches through a dedicated second H.264
    /// encoder context when only part of the picture changed. Cuts host CPU
    /// on static screens proportionally to the quiet area. Off = the old
    /// behavior: one full-frame encode every capture tick. Applies to H.264
    /// streams only (JPEG is self-contained by design, AV1 pipelines its
    /// window); recording forces full frames (the MP4 muxer needs a uniform
    /// stream). Region coverage cap: `region_max_percent`.
    pub incremental_encode: bool,
    /// Largest share of the picture (percent of its area) a dirty region
    /// may cover before the host falls back to a full-frame encode. 0
    /// disables regions entirely (the skip-identical-ticks part of
    /// `incremental_encode` stays active). Full frames also go out at least
    /// every 10 s regardless of this cap.
    pub region_max_percent: u16,
    /// Permission for unattended connections not matched by `acl_rules`:
    /// `full` | `view-only` | `deny`.
    pub default_permission: String,
    /// Per-viewer overrides (matched by display name, case-insensitive).
    pub acl_rules: Vec<AclRule>,
    /// Offer audio streaming (`AudioControl` from viewers).
    pub audio: bool,
    /// Audio capture device substring (`""` = system default; on Windows
    /// an empty value prefers WASAPI loopback of the default output).
    pub audio_device: String,
    /// Windows capture backend: `auto` (DXGI, GDI fallback) | `gdi` | `dxgi`.
    /// Ignored on other platforms.
    pub capture: String,
    /// Auth lockout: failed password proofs allowed within
    /// `auth_window_secs` before new handshakes are refused for
    /// `auth_lockout_secs` (doubling per consecutive lockout, capped at
    /// 15 minutes). `0` disables the gate (not recommended).
    pub auth_max_attempts: u32,
    /// Sliding window (seconds) over which failed proofs are counted.
    pub auth_window_secs: u64,
    /// Base lockout (seconds) once the failure budget is spent.
    pub auth_lockout_secs: u64,
    /// Fetch time-limited TURN credentials from the signaling server's
    /// `GET /turn` (coturn REST API) for WebRTC sessions. Harmless when
    /// the server does not mint (STUN-only fallback).
    pub turn_api: bool,
    /// Extra signaling endpoints to register on simultaneously (fan-out).
    /// When empty, only `server_url` is used. Every endpoint assigns its
    /// own ID; viewers try their endpoints in order until one connects.
    pub signaling_urls: Vec<String>,
    /// Serve the signaling registry + TCP relay inside this agent
    /// (`signal_listen_port` / +1). Zero-infra mode: expose it behind a
    /// free tunnel (cloudflared / Tailscale Funnel) or a mesh VPN — see
    /// docs/serverless.md. The agent registers on the local endpoint too.
    /// ON by default: a fresh install must show an ID immediately with
    /// zero setup (the old default `false` left a brand-new install
    /// registering on `ws://127.0.0.1:8080/signal` where nothing
    /// listened, so the ID never appeared). Explicitly setting it to
    /// `false` in agent.toml still wins.
    pub signal_listen: bool,
    /// HTTP/WS port for the embedded signaling server; the TCP relay
    /// binds the next port (`+1`).
    pub signal_listen_port: u16,
    /// TeamViewer-style: swallow this machine's physical keyboard/mouse
    /// input while a viewer has full control. Injected remote input still
    /// passes; view-only sessions never lock; Ctrl+Alt+Del stays available
    /// on Windows. Best-effort per platform (docs/platforms.md); fail-open.
    pub lock_input: bool,
    /// Privacy mode v1: blank the physical displays while a session is
    /// active (`privacy_mode`; Windows SC_MONITORPOWER / X11 `xset dpms
    /// force off` / macOS `pmset displaysleepnow`). Capture keeps
    /// running — viewers still see the desktop; a bystander sees a dark
    /// monitor. Best-effort per platform; fail-open with a notice.
    ///
    /// With privacy mode v2 (below) the blanking is only the fallback:
    /// when a virtual display takes the session, the physical screens
    /// stay live and blanking is skipped.
    pub privacy_mode: bool,
    /// Privacy mode v2 backend (used when `privacy_mode` is on):
    /// * `auto` — prefer a dedicated virtual display (Linux/X11: Xvfb,
    ///   `xvfb` binary required) so the viewer sees and controls a
    ///   separate desktop while the physical screens keep showing the
    ///   user's own; fall back to v1 display blanking when Xvfb is
    ///   unavailable;
    /// * `xvfb` or `xvfb:WxH` — the same, with an explicit geometry
    ///   (`xvfb:1280x800`); default `1920x1080`;
    /// * `off` — never spawn a virtual display, always blank (v1).
    ///
    /// Other platforms (macOS, Windows without an installed IddCx
    /// virtual-display driver) always take the v1 blanking path — see
    /// docs/platforms.md.
    pub privacy_display: String,
    /// Advertise the signaling endpoint over mDNS (`_opacusr._tcp.local.`)
    /// so viewers on this network can discover the host without typing a
    /// server URL (Phase 3, docs/serverless.md). Best-effort; turn off
    /// with `--no-mdns`.
    pub mdns_advertise: bool,
    /// Announce the agent over UDP subnet broadcast (the robust sibling
    /// of mDNS — survives multicast-filtering APs and missing mDNS
    /// firewall exceptions). Carries the assigned ID, so «connect by
    /// ID» resolves on plain LAN. Best-effort; turn off with
    /// `--no-beacon`.
    pub beacon_advertise: bool,
    /// Optional RFC 6238 secret for the second factor (base32, no
    /// padding). When set, viewers must present a valid TOTP code in
    /// addition to the unattended password. Generate via the Host tab
    /// (`opacusr-crypto::totp::generate_secret`) or any base32 secret.
    pub totp_secret: Option<String>,
    /// Opt-in session recording: every accepted session is muxed to a
    /// timestamped MP4 under `record_dir` (H.264 codec only). Viewers are
    /// told about active recording during the handshake.
    pub record: bool,
    /// Directory for session recordings (default `~/OpacusR-Recordings`).
    pub record_dir: PathBuf,
    /// Print channel (proto v12): documents dropped into `print_spool_dir`
    /// are offered to the connected viewer and, after its explicit
    /// accept, printed on ITS local printer. The viewer always prompts
    /// first (auto-accept is opt-in there), so the host-side switch only
    /// arms the channel.
    pub print_redirect: bool,
    /// Spool directory the print channel watches (default
    /// `~/OpacusR-Print`). Fed by hand, by a print-to-PDF queue, or by
    /// the per-platform virtual printers (`opacusr-agent printer
    /// install`, see `printer.rs`).
    pub print_spool_dir: PathBuf,
    /// Host-side TCP tunneling for viewers (SSH-style local forwarding):
    /// `off` | `loopback` (targets must resolve to the host's loopback
    /// interface — safe default) | `any` (arbitrary targets). View-only
    /// sessions never get tunnels regardless of this setting.
    pub tunnel: String,
    /// Viewer-count policy for concurrent sessions on one host
    /// (`viewers`, see [`ViewerPolicy`]): `single` (the default — one
    /// viewer at a time, extra viewers are refused with an explicit
    /// «host is busy» after their password proof), `observe` (one
    /// controller, every extra viewer runs view-only; optional total
    /// cap `observe=5`), `multi=N` (up to N simultaneous viewers, each
    /// keeping its negotiated permission). Unknown values fall back to
    /// `single`.
    pub viewers: String,
    /// Last ID the signaling server assigned to this machine. Persisted
    /// so the GUI can display it (dimmed) while the agent is offline —
    /// the ID itself is minted server-side at registration.
    pub last_peer_id: Option<u64>,
    /// Random per-machine secret (32 hex chars, generated on first
    /// use) backing the stable peer ID when the OS provides no machine
    /// identity. Never leaves the machine; only its SHA-256 digest
    /// (16 hex chars) goes on the wire as the registration fingerprint.
    pub machine_key: Option<String>,
    /// TeamViewer model: start the host agent as soon as the GUI opens
    /// (so the machine is reachable without a manual «Запустить»).
    /// On Windows the MSI additionally autostarts the GUI at user login.
    pub start_agent_automatically: bool,
    /// What the window's X does when a tray icon is available. `true`
    /// (default, TeamViewer/AnyDesk model): the window hides to the tray
    /// and the app keeps serving in the background until tray «Выход».
    /// `false`: closing the window quits the whole app (the in-process
    /// agent stops too; an installed OS service keeps the machine
    /// reachable).
    pub close_to_tray: bool,
    /// Decentralized mode (phase 2, experimental): an embedded
    /// rust-libp2p node (Kademlia DHT + AutoNAT + Relay v2 + DCUtR) that
    /// lets partners dial by PeerId without a signaling server. Managed
    /// in the settings UI; full sessions over this channel are the next
    /// step. Desktop-only: the mobile shells build the app without it.
    pub p2p_enabled: bool,
    /// Bootstrap addresses of the decentralized mode: multiaddrs like
    /// `/ip4/host/udp/4001/quic-v1/p2p/<PeerId>`; they double as relays.
    /// Empty: the node is its own seed (kad server + relay) — enough for
    /// two machines on one LAN, where the invite address of the first
    /// machine is pasted into the second one's list.
    pub p2p_bootstrap: Vec<String>,
    /// Saved passwords of the computers THIS device has connected TO as
    /// a viewer, keyed by the exact target (`123456789` or `ip:port`).
    /// Written when a session connects, consumed by the one-tap
    /// «reconnect from history»: a tap on a history row restores the
    /// target plus the password and starts the attempt. Same storage
    /// posture as the host `password` fallback — agent.toml is written
    /// 0600 (or lives in the app-private dir on Android), so the
    /// exposure is the one the unattended password already accepts.
    #[serde(default)]
    pub viewer_passwords: BTreeMap<String, String>,
    /// Schema version of the saved agent.toml. Files written before the
    /// field existed load as version **0** (field-level serde default —
    /// deliberately NOT the struct default, which is the current version)
    /// and get migrated once by [`AgentConfig::load_from`] — e.g. v0.11.9
    /// files pinned `close_to_tray = false` because that was the old
    /// default; 0.11.10 flips the default to hide-to-tray, so the
    /// migration re-applies it to files that never opted out deliberately.
    #[serde(default)]
    pub config_version: u32,
}

/// Current [`AgentConfig`] schema version. Bump when the meaning of a
/// stored field changes and add a migration step in `load_from`.
const CONFIG_VERSION: u32 = 2;

/// Base directory for all OpacusR state (`<base>/opacusr/agent.toml`,
/// `<base>/opacusr/addressbook.toml`): `$OPACUSR_CONFIG_DIR` when set —
/// Android exports the app's internal files dir there because
/// `dirs::config_dir()` is `None` on Android and the `.` fallback
/// landed in an unwritable process root (settings, password and the
/// address book silently failed to persist) — otherwise the platform
/// config dir.
pub fn config_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("OPACUSR_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Base for user-visible data folders (downloads, recordings):
/// `$OPACUSR_CONFIG_DIR` on Android, the home dir elsewhere.
pub fn data_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("OPACUSR_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

impl Default for AgentConfig {
    fn default() -> Self {
        let download_dir = crate::config::data_root().join("OpacusR-Received");
        Self {
            server_url: "ws://127.0.0.1:8080/signal".into(),
            name: whoami_fallback(),
            password: None,
            password_in_keychain: false,
            fps: opacusr_capture::source::CAPTURE_FPS_DEFAULT,
            jpeg_quality: 70,
            scale_percent: 100,
            auto_accept_files: true,
            download_dir,
            lan_port: 54000,
            allow_lan: false,
            ice_urls: vec!["stun:stun.l.google.com:19302".into()],
            proxy: String::new(),
            codec: "auto".into(),
            clipboard_sync: true,
            adaptive_quality: true,
            incremental_encode: true,
            region_max_percent: 25,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            audio: true,
            audio_device: String::new(),
            capture: "auto".into(),
            auth_max_attempts: 5,
            auth_window_secs: 300,
            auth_lockout_secs: 60,
            turn_api: true,
            signaling_urls: Vec::new(),
            signal_listen: true,
            signal_listen_port: 8080,
            lock_input: false,
            privacy_mode: false,
            privacy_display: PRIVACY_DISPLAY_AUTO.to_string(),
            mdns_advertise: true,
            beacon_advertise: true,
            totp_secret: None,
            record: false,
            record_dir: crate::config::data_root().join("OpacusR-Recordings"),
            print_redirect: true,
            print_spool_dir: crate::config::data_root().join("OpacusR-Print"),
            tunnel: "loopback".into(),
            viewers: "single".into(),
            last_peer_id: None,
            machine_key: None,
            start_agent_automatically: true,
            close_to_tray: true,
            p2p_enabled: false,
            p2p_bootstrap: Vec::new(),
            viewer_passwords: BTreeMap::new(),
            config_version: CONFIG_VERSION,
        }
    }
}

impl AgentConfig {
    /// Outbound signaling endpoints in registration order (fan-out):
    /// the explicit `signaling_urls` list when set, otherwise the
    /// single `server_url`. Does not include the embedded listener —
    /// the service layer appends it when `signal_listen` succeeded.
    pub fn signaling_endpoints(&self) -> Vec<String> {
        if self.signaling_urls.is_empty() {
            vec![self.server_url.clone()]
        } else {
            let mut urls = self.signaling_urls.clone();
            // The primary URL (config field / UI text box) always stays
            // first so upgrades of old configs keep their priority.
            if !urls.iter().any(|u| u == &self.server_url) {
                urls.insert(0, self.server_url.clone());
            }
            urls
        }
    }

    /// `ws://127.0.0.1:port/signal` URL of the embedded signaling server.
    pub fn embedded_signal_url(&self) -> String {
        format!("ws://127.0.0.1:{}/signal", self.signal_listen_port)
    }
}

fn whoami_fallback() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "OpacusR host".into())
}

/// First 16 hex chars of SHA-256 (the machine fingerprint).
fn hex16(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(data);
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// OS-provided persistent machine identity, when one exists (see
/// [`AgentConfig::machine_fingerprint`] for the source order).
fn machine_identity_source() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        windows_machine_guid()
    }
    #[cfg(target_os = "linux")]
    {
        let id = std::fs::read_to_string("/etc/machine-id").ok()?;
        let id = id.trim().to_string();
        (!id.is_empty()).then_some(id)
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().find(|l| l.contains("IOPlatformUUID"))?;
        let uuid = line.split('"').nth(3)?.trim().to_string();
        (!uuid.is_empty()).then_some(uuid)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// The OS machine GUID (HKLM\SOFTWARE\Microsoft\Cryptography\MachineGuid)
/// via `reg query`: readable by every local user, so the GUI (user
/// session) and the service (SYSTEM) agree on the machine's stable ID
/// even though their config files differ. Pure std — no registry FFI
/// (invisible to the Linux build and to the mingw cross-check).
#[cfg(target_os = "windows")]
fn windows_machine_guid() -> Option<String> {
    use std::sync::OnceLock;
    static GUID: OnceLock<Option<String>> = OnceLock::new();
    GUID.get_or_init(|| {
        // proc_util::command: the GUI spawns this at agent start — no
        // console window may flash over it.
        let out = opacusr_proto::proc_util::command("reg")
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Cryptography",
                "/v",
                "MachineGuid",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        // reg prints the GUID on the "MachineGuid    REG_SZ    <value>"
        // line; a plain loop sidesteps the double-ended-iterator .last()
        // lint chain (CI clippy is stricter than the sandbox one).
        let mut value: Option<&str> = None;
        for line in text.lines() {
            if !line.contains("MachineGuid") {
                continue;
            }
            if let Some(tok) = line.split_whitespace().next_back() {
                value = Some(tok);
            }
        }
        let value = value?.to_string();
        (!value.is_empty()).then_some(value)
    })
    .clone()
}

impl AgentConfig {
    /// Default config file path.
    pub fn path() -> PathBuf {
        crate::config::config_root()
            .join("opacusr")
            .join("agent.toml")
    }

    /// Load from the default path; missing file → defaults.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &PathBuf) -> Self {
        let mut cfg = match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                // A corrupted agent.toml must not vanish silently: keep
                // the original bytes next to it. The next save() writes
                // defaults over the broken file — recoverable from the
                // .bad copy (the old behavior lost the password for good).
                let bad = path.with_extension("toml.bad");
                if fs::write(&bad, &text).is_ok() {
                    tracing::warn!(target: "opacusr", "config {path:?} invalid ({e}); original saved to {}", bad.display());
                } else {
                    tracing::warn!(target: "opacusr", "config {path:?} invalid ({e}); using defaults");
                }
                Self::default()
            }),
            Err(_) => Self::default(),
        };
        cfg.migrate();
        cfg
    }

    /// One-time migrations for agent.toml files written by older builds.
    /// Runs after every load (idempotent): a migrated file carries the
    /// current [`CONFIG_VERSION`], so the steps below become no-ops.
    fn migrate(&mut self) {
        if self.config_version < 2 {
            // Files saved by <= 0.11.9 wrote `close_to_tray = false` because
            // that was the default — not a deliberate user choice. 0.11.10
            // makes hide-to-tray the default (closing the window must keep
            // the app in the tray), so old files adopt it once; users who
            // prefer a real exit on close can re-uncheck the box in
            // Настройки → Хост, and their choice sticks (the file now
            // carries `config_version = 2`).
            self.close_to_tray = true;
            self.config_version = CONFIG_VERSION;
            tracing::info!(target: "opacusr", "agent.toml migrated to config v{CONFIG_VERSION} (close-to-tray default)");
        }
    }

    /// Persist to the default path (0600 on unix).
    pub fn save(&self) -> std::io::Result<PathBuf> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &PathBuf) -> std::io::Result<PathBuf> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        // Atomic write: the old in-place fs::write could truncate the
        // file (power loss / crash mid-write) — a half-written agent.toml
        // parses to defaults on the next start, and the first save then
        // WIPED the real config (password, ACL, viewer passwords).
        // temp file + rename is atomic per POSIX and best-effort-safe on
        // Windows (rename replaces).
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, &text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(path.clone())
    }

    /// Update ONLY `last_peer_id` on disk, merging with whatever is in
    /// the file right now. The service child used to do load → modify →
    /// save() with its whole start-of-process snapshot, silently rolling
    /// back every setting the user (or the GUI) changed while it ran —
    /// including the unattended password.
    pub fn set_last_peer_id(id: u64) {
        let mut disk = Self::load();
        if disk.last_peer_id != Some(id) {
            disk.last_peer_id = Some(id);
            let _ = disk.save();
        }
    }

    /// The last assigned ID as it is on disk RIGHT NOW (an agent that
    /// reconnects must re-request the id it was re-assigned meanwhile
    /// by its own Welcome — the in-memory snapshot predates it).
    pub fn disk_last_peer_id() -> Option<u64> {
        Self::load().last_peer_id
    }

    /// Stable machine identity for stable peer IDs (the «peer … is
    /// offline» fix: the ID used to be re-minted on EVERY registration,
    /// so a saved contact broke after each agent restart/reconnect).
    /// Source order — the identity must be shared by every OpacusR
    /// process on this machine (the GUI in the user session AND the
    /// service under SYSTEM have DIFFERENT config files):
    /// 1. Windows: the OS machine GUID via `reg query` (pure std — the
    ///    mingw cross-check compiles this file and raw registry FFI is
    ///    invisible to the Linux build);
    /// 2. Linux: /etc/machine-id;
    /// 3. macOS: the IOPlatformUUID;
    /// 4. a random key generated once and persisted in agent.toml
    ///    (`machine_key` — the fallback where the OS provides nothing,
    ///    e.g. Android, where the config dir is the app data dir).
    ///
    /// The fingerprint is the first 16 hex chars of SHA-256: the raw
    /// identity never goes on the wire.
    pub fn machine_fingerprint() -> String {
        // Cached: the identity never changes within a process, and the
        // home card computes it every frame (reg.exe / file I/O would
        // run 60 times a second otherwise).
        static FP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        FP.get_or_init(|| {
            if let Some(source) = machine_identity_source() {
                return hex16(source.as_bytes());
            }
            let mut disk = Self::load();
            match &disk.machine_key {
                Some(k) => hex16(k.as_bytes()),
                None => {
                    let key: String = (0..32)
                        .map(|_| format!("{:02x}", rand::random::<u8>()))
                        .collect();
                    disk.machine_key = Some(key.clone());
                    let _ = disk.save();
                    hex16(key.as_bytes())
                }
            }
        })
        .clone()
    }

    /// The 9-digit ID a machine fingerprint always requests on the
    /// first registration (deterministic; a collision is resolved
    /// server-side by minting a random ID once, which then persists
    /// via `last_peer_id`).
    pub fn stable_id_for(fp: &str) -> u64 {
        let v = u64::from_str_radix(&fp[..8.min(fp.len())], 16).unwrap_or(0);
        opacusr_proto::MIN_PEER_ID
            + v % (opacusr_proto::MAX_PEER_ID - opacusr_proto::MIN_PEER_ID + 1)
    }

    /// The password the unattended mode actually verifies against:
    /// the file field first (legacy), then the OS keychain when
    /// `password_in_keychain` is set. `None` → attended mode.
    pub fn effective_password(&self) -> Option<String> {
        if let Some(p) = &self.password {
            return Some(p.clone());
        }
        if self.password_in_keychain {
            return match crate::keychain::load_password() {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(target: "opacusr", "{e}; unattended access disabled this run");
                    None
                }
            };
        }
        None
    }

    /// Whether unattended access is configured (password exists somewhere).
    pub fn is_unattended(&self) -> bool {
        self.password.is_some() || self.password_in_keychain
    }

    /// Permission for a viewer with the given self-reported display name.
    /// Explicit `acl_rules` win over `default_permission`. Note that names
    /// are self-reported — the real gate is the session password; the ACL
    /// is a convenience policy layer, see docs/security.md. This
    /// pre-handshake layer can only see the name; fingerprint rules
    /// (stronger, verified identities) are applied later via
    /// [`Self::permission_for_identity`].
    pub fn permission_for(&self, peer_name: &str) -> Permission {
        for rule in &self.acl_rules {
            if rule.peer_fingerprint.is_empty()
                && rule.peer.trim().eq_ignore_ascii_case(peer_name.trim())
            {
                return Permission::parse(&rule.permission);
            }
        }
        Permission::parse(&self.default_permission)
    }

    /// Post-handshake permission layer: matches VERIFIED device
    /// fingerprints first (a proven identity — a viewer cannot claim
    /// another device's fingerprint without its private key), then falls
    /// back to the name rules / default exactly like
    /// [`Self::permission_for`]. Called after the handshake succeeded and
    /// the challenge signature verified; `fingerprint = None` means the
    /// viewer offered no identity (older build or opted out) and only the
    /// name layer applies.
    pub fn permission_for_identity(
        &self,
        peer_name: &str,
        fingerprint: Option<&str>,
    ) -> Permission {
        permission_for_identity(
            &self.acl_rules,
            &self.default_permission,
            peer_name,
            fingerprint,
        )
    }
}

/// The identity-aware permission match over an explicit rule set (shared
/// by [`AgentConfig::permission_for_identity`] and the per-session
/// [`crate::session::SessionConfig`] copy of the policy).
pub fn permission_for_identity(
    acl_rules: &[AclRule],
    default_permission: &str,
    peer_name: &str,
    fingerprint: Option<&str>,
) -> Permission {
    if let Some(fp) = fingerprint {
        let want = fp.trim().to_ascii_lowercase();
        for rule in acl_rules {
            if !rule.peer_fingerprint.is_empty()
                && rule.peer_fingerprint.trim().to_ascii_lowercase() == want
            {
                return Permission::parse(&rule.permission);
            }
        }
    }
    for rule in acl_rules {
        if rule.peer_fingerprint.is_empty()
            && rule.peer.trim().eq_ignore_ascii_case(peer_name.trim())
        {
            return Permission::parse(&rule.permission);
        }
    }
    Permission::parse(default_permission)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_via_toml() {
        let cfg = AgentConfig {
            name: "test-box".into(),
            fps: 24,
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.name, "test-box");
        assert_eq!(back.fps, 24);
        assert_eq!(back.jpeg_quality, AgentConfig::default().jpeg_quality);
    }

    #[test]
    fn acl_rules_win_over_default() {
        let cfg = AgentConfig {
            default_permission: "view-only".into(),
            acl_rules: vec![
                AclRule {
                    peer: "alice".into(),
                    permission: "full".into(),
                    peer_fingerprint: String::new(),
                },
                AclRule {
                    peer: "bob".into(),
                    permission: "deny".into(),
                    peer_fingerprint: String::new(),
                },
            ],
            ..Default::default()
        };
        assert_eq!(cfg.permission_for("Alice"), Permission::Full);
        assert_eq!(cfg.permission_for("BOB"), Permission::Deny);
        assert_eq!(cfg.permission_for("stranger"), Permission::ViewOnly);
    }

    #[test]
    fn unknown_permission_falls_back_to_full() {
        assert_eq!(Permission::parse("nonsense"), Permission::Full);
        assert_eq!(Permission::parse("view-only"), Permission::ViewOnly);
    }

    #[test]
    fn identity_rules_match_verified_fingerprints() {
        let fp = "aabbccdd00112233445566778899aabbccddeeff00112233445566778899aabb";
        let cfg = AgentConfig {
            default_permission: "full".into(),
            acl_rules: vec![
                AclRule {
                    peer: String::new(),
                    permission: "deny".into(),
                    peer_fingerprint: fp.into(),
                },
                AclRule {
                    peer: "alice".into(),
                    permission: "view-only".into(),
                    peer_fingerprint: String::new(),
                },
            ],
            ..Default::default()
        };
        // The verified fingerprint hits its rule (case-insensitive).
        assert_eq!(
            cfg.permission_for_identity("any name", Some(&fp.to_uppercase())),
            Permission::Deny
        );
        // Unknown fingerprint → falls through to the name layer.
        assert_eq!(
            cfg.permission_for_identity("alice", Some(&"ff".repeat(32))),
            Permission::ViewOnly
        );
        assert_eq!(
            cfg.permission_for_identity("stranger", Some(&"ff".repeat(32))),
            Permission::Full
        );
        // No identity offered → name layer only, as before.
        assert_eq!(
            cfg.permission_for_identity("alice", None),
            Permission::ViewOnly
        );
        assert_eq!(
            cfg.permission_for_identity("stranger", None),
            Permission::Full
        );
    }

    #[test]
    fn identity_rules_win_over_name_rules() {
        let fp = "ab".repeat(32);
        let cfg = AgentConfig {
            default_permission: "full".into(),
            acl_rules: vec![
                AclRule {
                    peer: "alice".into(),
                    permission: "full".into(),
                    peer_fingerprint: String::new(),
                },
                AclRule {
                    peer: String::new(),
                    permission: "view-only".into(),
                    peer_fingerprint: fp.clone(),
                },
            ],
            ..Default::default()
        };
        // The same name with a verified (restricted) fingerprint is
        // narrowed by the fingerprint rule — identity beats self-report.
        assert_eq!(
            cfg.permission_for_identity("alice", Some(&fp)),
            Permission::ViewOnly
        );
        assert_eq!(cfg.permission_for("alice"), Permission::Full);
    }

    #[test]
    fn acl_rule_fingerprint_defaults_for_old_configs() {
        // A config written by an older build carries no peer_fingerprint
        // field — it must load and keep behaving as a name rule.
        let rule: AclRule = toml::from_str("peer = 'alice'\npermission = 'deny'").unwrap();
        assert!(rule.peer_fingerprint.is_empty());
        let cfg = AgentConfig {
            acl_rules: vec![rule],
            ..Default::default()
        };
        assert_eq!(cfg.permission_for("alice"), Permission::Deny);
        assert_eq!(cfg.permission_for_identity("alice", None), Permission::Deny);
    }

    #[test]
    fn endpoints_fall_back_to_server_url() {
        let cfg = AgentConfig {
            server_url: "ws://a/signal".into(),
            ..Default::default()
        };
        assert_eq!(cfg.signaling_endpoints(), vec!["ws://a/signal".to_string()]);
    }

    #[test]
    fn endpoints_keep_primary_first() {
        let cfg = AgentConfig {
            server_url: "ws://a/signal".into(),
            signaling_urls: vec!["ws://b/signal".into(), "ws://c/signal".into()],
            ..Default::default()
        };
        assert_eq!(
            cfg.signaling_endpoints(),
            vec![
                "ws://a/signal".to_string(),
                "ws://b/signal".to_string(),
                "ws://c/signal".to_string()
            ]
        );
    }

    #[test]
    fn endpoints_do_not_duplicate_primary() {
        let cfg = AgentConfig {
            server_url: "ws://a/signal".into(),
            signaling_urls: vec!["ws://a/signal".into(), "ws://b/signal".into()],
            ..Default::default()
        };
        assert_eq!(
            cfg.signaling_endpoints(),
            vec!["ws://a/signal".to_string(), "ws://b/signal".to_string()]
        );
    }

    #[test]
    fn embedded_url_follows_port() {
        let cfg = AgentConfig {
            signal_listen_port: 9090,
            ..Default::default()
        };
        assert_eq!(cfg.embedded_signal_url(), "ws://127.0.0.1:9090/signal");
    }

    #[test]
    fn tunnel_policy_round_trips_and_defaults_safe() {
        assert_eq!(AgentConfig::default().tunnel, "loopback");
        let cfg = AgentConfig {
            tunnel: "any".into(),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert_eq!(
            crate::tunnel::TunnelPolicy::parse(&back.tunnel),
            crate::tunnel::TunnelPolicy::Any
        );
    }

    #[test]
    fn allow_lan_defaults_off_and_round_trips() {
        assert!(!AgentConfig::default().allow_lan);
        let cfg = AgentConfig {
            allow_lan: true,
            lan_port: 54001,
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert!(back.allow_lan);
        assert_eq!(back.lan_port, 54001);
    }

    #[test]
    fn privacy_mode_defaults_off_and_round_trips() {
        assert!(!AgentConfig::default().privacy_mode);
        let cfg = AgentConfig {
            privacy_mode: true,
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert!(back.privacy_mode);
    }

    #[test]
    fn privacy_display_defaults_to_auto_and_round_trips() {
        assert_eq!(AgentConfig::default().privacy_display, "auto");
        let cfg = AgentConfig {
            privacy_display: "xvfb:1280x800".into(),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.privacy_display, "xvfb:1280x800");
        // Old configs without the key load with the default.
        let back: AgentConfig = toml::from_str("name = \"h\"\n").unwrap();
        assert_eq!(back.privacy_display, "auto");
    }

    #[test]
    fn privacy_display_parse_covers_all_documented_values() {
        use PrivacyDisplayPref as P;
        assert_eq!(P::parse("auto"), P::Auto);
        assert_eq!(P::parse(""), P::Auto);
        assert_eq!(P::parse("  AUTO "), P::Auto);
        assert_eq!(P::parse("off"), P::Off);
        assert_eq!(P::parse("blank"), P::Off);
        assert_eq!(P::parse("xvfb"), P::Xvfb(1920, 1080));
        assert_eq!(P::parse("XVFB:1280x800"), P::Xvfb(1280, 800));
        assert_eq!(P::parse("xvfb: 1280 x 800"), P::Xvfb(1280, 800));
        // Fail-open: garbage geometry and unknown words resolve to auto.
        assert_eq!(P::parse("xvfb:zero"), P::Auto);
        assert_eq!(P::parse("xvfb:0x0"), P::Auto);
        assert_eq!(P::parse("xvfb:99999x10"), P::Auto);
        assert_eq!(P::parse("vnc"), P::Auto);
    }

    #[test]
    fn proxy_defaults_empty_and_round_trips() {
        assert_eq!(AgentConfig::default().proxy, "");
        let cfg = AgentConfig {
            proxy: "socks5://user:pass@proxy.corp:1080".into(),
            ..Default::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: AgentConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.proxy, "socks5://user:pass@proxy.corp:1080");
    }

    #[test]
    fn close_to_tray_defaults_on() {
        // TeamViewer model: the X hides the window, the app stays in the tray.
        assert!(AgentConfig::default().close_to_tray);
    }

    #[test]
    fn v0_11_9_file_migrates_to_close_to_tray() {
        // What v0.11.9 save() wrote: no config_version key, close_to_tray
        // pinned to the then-default `false`. Loading it must flip
        // close-to-tray on exactly once and stamp the schema version,
        // while every other field survives untouched.
        let old = "server_url = \"ws://relay.example.com:8080/signal\"\n\
                   name = \"Офис-ПК\"\n\
                   close_to_tray = false\n";
        let path = std::env::temp_dir().join(format!(
            "opacusr-migrate-test-{}-old.toml",
            std::process::id()
        ));
        std::fs::write(&path, old).unwrap();
        let cfg = AgentConfig::load_from(&path);
        std::fs::remove_file(&path).ok();
        assert!(cfg.close_to_tray, "old file must adopt the new default");
        assert_eq!(cfg.config_version, CONFIG_VERSION);
        assert_eq!(cfg.server_url, "ws://relay.example.com:8080/signal");
        assert_eq!(cfg.name, "Офис-ПК");
    }

    #[test]
    fn explicit_close_to_tray_false_survives_migration() {
        // A file that already carries the current version was written by a
        // build that knows about the box — respect the user's opt-out.
        let modern = "close_to_tray = false\nconfig_version = 2\n";
        let path = std::env::temp_dir().join(format!(
            "opacusr-migrate-test-{}-modern.toml",
            std::process::id()
        ));
        std::fs::write(&path, modern).unwrap();
        let cfg = AgentConfig::load_from(&path);
        std::fs::remove_file(&path).ok();
        assert!(!cfg.close_to_tray, "explicit opt-out must stick");
    }

    #[test]
    fn opacusr_config_dir_routes_every_state_path() {
        // Android exports its internal files dir before the config
        // loads; the helpers must route agent.toml through it (the
        // pre-0.11.15 `.` fallback made the password unwritable).
        let dir = std::env::temp_dir().join(format!("opacusr-cfg-{}", std::process::id()));
        std::env::set_var("OPACUSR_CONFIG_DIR", &dir);
        assert_eq!(config_root(), dir);
        assert_eq!(data_root(), dir);
        assert_eq!(AgentConfig::path(), dir.join("opacusr").join("agent.toml"));
        let default = AgentConfig::default();
        assert_eq!(default.download_dir, dir.join("OpacusR-Received"));
        std::env::remove_var("OPACUSR_CONFIG_DIR");
        assert_ne!(config_root(), dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn viewer_policy_parse() {
        use ViewerPolicy::{Multi, Observe, Single};
        // The default and its aliases.
        assert_eq!(ViewerPolicy::parse(""), Single);
        assert_eq!(ViewerPolicy::parse(" single "), Single);
        assert_eq!(ViewerPolicy::parse("ONE"), Single);
        assert_eq!(
            ViewerPolicy::parse(AgentConfig::default().viewers.as_str()),
            Single
        );
        // Observation: unbounded and capped; separators both ways.
        assert_eq!(ViewerPolicy::parse("observe"), Observe(None));
        assert_eq!(ViewerPolicy::parse(" Observer "), Observe(None));
        assert_eq!(ViewerPolicy::parse("observe=5"), Observe(Some(5)));
        assert_eq!(ViewerPolicy::parse("observe:2"), Observe(Some(2)));
        assert_eq!(ViewerPolicy::parse("observe=1"), Observe(Some(1)));
        // Multi: explicit, separator-free shorthand for `multi`, bare
        // numbers read as `multi=N`.
        assert_eq!(ViewerPolicy::parse("multi"), Multi(2));
        assert_eq!(ViewerPolicy::parse("multi=3"), Multi(3));
        assert_eq!(ViewerPolicy::parse("multi:4"), Multi(4));
        assert_eq!(ViewerPolicy::parse("3"), Multi(3));
        assert_eq!(ViewerPolicy::parse("16"), Multi(16));
        // Fail-closed: garbage and out-of-range limits must never WIDEN
        // what viewers may do — everything lands on Single.
        assert_eq!(ViewerPolicy::parse("nonsense"), Single);
        assert_eq!(ViewerPolicy::parse("observe=0"), Single);
        assert_eq!(ViewerPolicy::parse("observe=17"), Single);
        assert_eq!(ViewerPolicy::parse("observe=x"), Single);
        assert_eq!(ViewerPolicy::parse("multi=0"), Single);
        assert_eq!(ViewerPolicy::parse("multi=99"), Single);
        assert_eq!(ViewerPolicy::parse("17"), Single);
        assert_eq!(ViewerPolicy::parse("multi=x"), Single);
        assert_eq!(ViewerPolicy::parse("single=y"), Single);
        // Round-trip: the canonical string parses back to the same
        // policy (the GUI writes as_str() into the config).
        for p in [Single, Observe(None), Observe(Some(5)), Multi(3)] {
            assert_eq!(ViewerPolicy::parse(&p.as_str()), p);
        }
    }
}
