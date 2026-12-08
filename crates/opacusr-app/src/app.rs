//! Main application state and UI: home screen (host + connect), the live
//! session view, and the settings shared between them.

use egui::{Context, TextureHandle};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use std::sync::OnceLock;

use opacusr_agent::config::AgentConfig;
use opacusr_agent::service::{AgentEvent, AgentService, SessionDecision};
use opacusr_agent::session::HostCommand;
use opacusr_client::addressbook::{now_secs, AddressBook, HistoryEntry, Outcome};
use opacusr_client::session::{
    ClientEvent, Command, SessionClient, SessionSettings, TransportChoice,
};
use opacusr_crypto::IdentityKeypair;
use opacusr_proto::message::CodecId;
use opacusr_proto::PeerId;
use opacusr_transport::TransportError;

use crate::{contacts, home, host_panel, settings, spawn_runtime, theme, view};

/// One cached remote-cursor shape (bitmap + geometry for the overlay).
pub struct RemoteCursor {
    pub texture: TextureHandle,
    /// Hotspot inside the bitmap, in bitmap pixels.
    pub hotspot: (f32, f32),
    pub size: (f32, f32),
}

/// One live viewer session (UI-side handle).
pub struct SessionHandle {
    pub commands: UnboundedSender<Command>,
    pub events: UnboundedReceiver<ClientEvent>,
    /// Pending print offer (proto v12 print channel) awaiting the
    /// user's decision — rendered as a bottom prompt in the session UI.
    pub pending_print: Option<crate::view::PrintPrompt>,
    pub screen: (u32, u32),
    pub texture: Option<TextureHandle>,
    pub rtt: u32,
    pub paused: bool,
    /// Host granted view-only access (no input is sent).
    pub view_only: bool,
    /// Host monitors (for the screen selector).
    pub screens: Vec<opacusr_proto::message::ScreenInfo>,
    pub selected_screen: u32,
    pub audio_available: bool,
    /// Live clipboard sync toggle (mirrors the client-side state).
    pub clipboard_sync: bool,
    /// Audio requested from the host (button state).
    pub audio_on: bool,
    /// Viewer-side audio gain, percent 0..=100 (client-local, no wire
    /// traffic).
    pub audio_volume: u32,
    /// Viewer-side mute (client-local, no wire traffic).
    pub audio_muted: bool,
    pub panel_chat: bool,
    pub panel_files: bool,
    pub panel_term: bool,
    /// Remote process/task-control side panel (proto v16: list + kill).
    pub panel_procs: bool,
    /// Last process-list snapshot (rows CPU-descending from the host).
    pub proc_entries: Vec<opacusr_proto::message::ProcEntry>,
    /// Refusal/error of the last snapshot request (`ok = false` reply or
    /// a stale request) — rendered inside the processes panel.
    pub proc_error: Option<String>,
    /// One-shot outcome line of the last kill attempt («pid 4321
    /// завершён» / the OS refusal).
    pub proc_note: Option<String>,
    /// `true` from a ProcListRequest until the reply arrives (the refresh
    /// button spins/disables).
    pub proc_requested: bool,
    /// Kill confirmation pending: (pid, name) from the row's «Завершить»
    /// button; a modal asks «точно?» before `Command::ProcKill` fires.
    pub proc_pending_kill: Option<(u32, String)>,
    /// Viewer-side filter applied to the snapshot rows (name/pid match,
    /// case-insensitive).
    pub proc_filter: String,
    /// Wake-on-LAN relay side panel (proto v17: magic packet through
    /// the host).
    pub panel_wol: bool,
    /// WoL form fields: target MAC, UDP port (empty = 9) and the
    /// optional directed-broadcast address (empty = the global
    /// 255.255.255.255). Scratch only — the MAC memory lives in the
    /// address book.
    pub wol_mac: String,
    pub wol_port: String,
    pub wol_bcast: String,
    /// `true` from a WolSend until WolResult arrives (the button
    /// disables — the host needs ~300 ms for the three repeats).
    pub wol_requested: bool,
    /// One-shot outcome line of the last attempt (wake or save):
    /// (ok, text) — green/red line inside the panel.
    pub wol_note: Option<(bool, String)>,
    /// Address-book snapshot taken at session start: the quick-pick
    /// («MAC из контактов») and the save-target list. The panel never
    /// touches the live book — contacts added mid-session appear after
    /// reconnect.
    pub wol_contacts: Vec<opacusr_client::addressbook::Contact>,
    /// Save-armed pair (contact id, normalized MAC) the panel set —
    /// applied to the live address book by `App::update` (the panel has
    /// no book access; same flag pattern as `disconnect_requested`).
    pub wol_save_to: Option<(String, String)>,
    /// Contact id selected in the panel's «запомнить» combo.
    pub wol_save_pick: Option<String>,
    /// TCP tunnel side panel (SSH-style local forwarding).
    pub panel_tunnel: bool,
    /// On-screen control-keys strip (Ctrl/Alt/Shift/Win + Esc/arrows/F1
    /// –F12): a phone soft keyboard has none of those.
    pub panel_keys: bool,
    /// Sticky modifiers for the keys strip (bits of `mods`). Consumed
    /// by the next non-modifier key tap.
    pub sticky_mods: u8,
    /// Active tunnel listeners: (bound port, target host, target port).
    pub tunnels: Vec<(u16, String, u16)>,
    pub last_mouse: Option<(u32, u32)>,
    /// Last decoded frame (w, h, rgba) — refreshed at most twice a
    /// second — for the "print current frame" action.
    pub last_frame: Option<(u32, u32, Vec<u8>)>,
    /// Instant of the last `last_frame` refresh (throttle).
    pub last_frame_at: Option<std::time::Instant>,
    pub chat: Vec<String>,
    pub chat_input: String,
    pub term_out: String,
    pub term_open: bool,
    pub term_input: String,
    pub uploads: Vec<(u32, String, u64, u64)>, // id, name, done, total
    /// Remote display name (from the host handshake).
    pub host_name: String,
    /// Wire snapshot from the handshake (`Connected.transport`) — the
    /// ladder rung that won: LAN direct / WebRTC P2P / TURN / TCP relay.
    pub transport: Option<String>,
    /// Video codec negotiated in `SessionAccept`.
    pub codec: Option<CodecId>,
    /// Host's suggested fps (`SessionAccept.fps_hint`).
    pub fps_hint: u8,
    /// `true` = the host records this session (opt-in policy).
    pub recording: bool,
    /// `true` = the host forwards TCP tunnels for this session.
    pub tunnel_available: bool,
    /// New-tunnel form fields (local port, target host, target port).
    pub tun_local_port: String,
    pub tun_target_host: String,
    pub tun_target_port: String,
    /// Actual received frame rate (2 s sliding window).
    pub recv_fps: f32,
    /// Compressed wire bitrate, bytes per second (2 s sliding window).
    pub bitrate_bps: u64,
    /// Resolution of the last received frame.
    pub stream_res: (u32, u32),
    pub panel_stats: bool,
    /// (arrival, wire bytes) samples for the fps/bitrate window.
    pub stats_win: std::collections::VecDeque<(std::time::Instant, u64)>,
    /// Adaptive-quality tier (0..=3) the host currently streams at;
    /// `None` = not reported yet (or adaptation off).
    pub quality_tier: Option<u8>,
    /// Parameters the host streams with (fps, jpeg quality, scale %).
    pub quality_params: Option<(u8, u8, u16)>,
    /// `false` = a manual quality setting disabled the controller.
    pub quality_adaptive: bool,
    /// Which named quality preset is active ([`view::QUALITY_PRESETS`]
    /// index); `None` = the sliders were moved by hand («Своя»). «Авто»
    /// is tracked by [`SessionHandle::quality_adaptive`], not here.
    pub quality_preset: Option<usize>,
    /// EWMA of the host's per-frame encode wall time (ms, from
    /// `HostStats`); `None` = not reported yet (pre-v10 host or the
    /// first 5 s of the session).
    pub encode_ms: Option<u32>,
    /// EWMA of the host's per-frame capture wall time (ms).
    pub capture_ms: Option<u32>,
    /// fps the host's stream ticker runs at right now (live, from
    /// `HostStats`); `None` = not reported — the static `fps_hint`
    /// handshake value is the fallback.
    pub target_fps: Option<u8>,
    /// Cumulative video frames lost in transit (seq gaps), from
    /// `ClientEvent::FramesLost`.
    pub frames_lost: u64,
    /// Remote cursor shapes seen this session (bounded cache).
    pub cursor_shapes: std::collections::HashMap<u64, RemoteCursor>,
    /// Latest cursor position: (x, y, visible, shape id) in native
    /// streamed-screen pixels.
    pub cursor_pos: Option<(i32, i32, bool, u64)>,
    pub status: String,
    /// When the session screen opened — drives the «still no frame?»
    /// diagnostics shown in the viewer while the first frame is pending.
    pub opened_at: std::time::Instant,
    /// Chrome-less viewer («⛶»): toolbar + sidebar hidden; on Android
    /// also sticky-immersive system bars and landscape rotation.
    pub fullscreen: bool,
    /// Soft-keyboard toggle state (Android only; other platforms hide
    /// the button — they have real keyboards).
    pub soft_keyboard_on: bool,
    /// Android touch layer: a touch awaiting classification — quick
    /// release = tap (left click), held release = long-press (right
    /// click), movement = drag (left button stays down).
    pub touch_pending: Option<(egui::TouchId, egui::Pos2, std::time::Instant)>,
    /// Android touch layer: touch id currently dragging (left button
    /// already pressed down).
    pub touch_drag: Option<egui::TouchId>,
    /// Android touch layer: secondary finger drives two-finger scroll
    /// (touch id, last position). Fractional pixel deltas accumulate in
    /// [`SessionHandle::wheel_acc`] — sub-notch remainders used to be
    /// truncated to zero, so slow swipes sent «wheel: 0» forever.
    pub touch_scroll: Option<(egui::TouchId, egui::Pos2)>,
    /// Suppress egui-synthesized pointer clicks while the touch layer
    /// owns the interaction — egui reports the synthesized click in the
    /// frame AFTER the touch ends, so the latch must outlive it.
    pub touch_cooldown_until: Option<std::time::Instant>,
    /// Fractional wheel remainder (raw pixels): scroll deltas are sent
    /// only as whole 8-px notches, the rest stays buffered for the next
    /// event — slow swipes/trackpad scrolls used to round to 0.
    pub wheel_acc: egui::Vec2,
    /// Per-session frame counter for the periodic sticky-immersive
    /// reassert on Android (bars sometimes reappear after focus gain).
    pub(crate) sysui_tick: u32,
    /// Set by the session-toolbar «⏹» — `App::update` polls it after
    /// `session_ui` and tears the session down. The desktop has no
    /// top-bar «⏹ Отключиться» anymore (the egui header row was merged
    /// away: the native title row is the only chrome), so the toolbar
    /// carries the disconnect instead; Ctrl+Shift+D still works.
    pub disconnect_requested: bool,
}

impl SessionHandle {
    /// Crate-visible for the headless render tests in `view.rs`.
    pub(crate) fn new(
        commands: UnboundedSender<Command>,
        events: UnboundedReceiver<ClientEvent>,
    ) -> Self {
        Self {
            commands,
            events,
            pending_print: None,
            screen: (1280, 720),
            texture: None,
            rtt: 0,
            paused: false,
            view_only: false,
            screens: Vec::new(),
            selected_screen: 0,
            audio_available: false,
            clipboard_sync: true,
            audio_on: false,
            audio_volume: 100,
            audio_muted: false,
            panel_chat: false,
            // Was `true` — a 320 px files sidebar ate the phone screen
            // (the «увеличь окно» report); it lives in the call menu now.
            panel_files: false,
            panel_term: false,
            panel_procs: false,
            proc_entries: Vec::new(),
            proc_error: None,
            proc_note: None,
            proc_requested: false,
            proc_pending_kill: None,
            proc_filter: String::new(),
            panel_wol: false,
            wol_mac: String::new(),
            wol_port: String::new(),
            wol_bcast: String::new(),
            wol_requested: false,
            wol_note: None,
            wol_contacts: Vec::new(),
            wol_save_to: None,
            wol_save_pick: None,
            panel_tunnel: false,
            panel_keys: false,
            sticky_mods: 0,
            tunnels: Vec::new(),
            last_mouse: None,
            last_frame: None,
            last_frame_at: None,
            chat: Vec::new(),
            chat_input: String::new(),
            term_out: String::new(),
            term_open: false,
            term_input: String::new(),
            uploads: Vec::new(),
            host_name: String::new(),
            transport: None,
            codec: None,
            fps_hint: 0,
            recording: false,
            tunnel_available: false,
            tun_local_port: String::new(),
            tun_target_host: "127.0.0.1".into(),
            tun_target_port: String::new(),
            recv_fps: 0.0,
            bitrate_bps: 0,
            stream_res: (0, 0),
            panel_stats: false,
            stats_win: std::collections::VecDeque::new(),
            quality_tier: None,
            quality_params: None,
            quality_preset: None,
            encode_ms: None,
            capture_ms: None,
            target_fps: None,
            frames_lost: 0,
            disconnect_requested: false,
            quality_adaptive: false,
            cursor_shapes: std::collections::HashMap::new(),
            cursor_pos: None,
            status: "connecting…".into(),
            opened_at: std::time::Instant::now(),
            fullscreen: false,
            soft_keyboard_on: false,
            touch_pending: None,
            touch_drag: None,
            touch_scroll: None,
            touch_cooldown_until: None,
            wheel_acc: egui::Vec2::ZERO,
            sysui_tick: 0,
        }
    }
}

/// The running host service (UI-side handle).
pub struct HostHandle {
    pub events: UnboundedReceiver<AgentEvent>,
    pub my_id: Option<PeerId>,
    pub notices: Vec<String>,
    pub consent: Option<(PeerId, String, std::sync::mpsc::Sender<SessionDecision>)>,
    /// Command handle for the ACTIVE session (send files, ...).
    pub commands: Option<UnboundedSender<HostCommand>>,
    /// True between SessionStarted and SessionEnded.
    pub session_active: bool,
}

/// Viewer-side meeting-code connect state (zero-infra networking
/// Phase 4, docs/serverless.md §3C): the two paste phases between
/// «create the offer» and «the session is up». `None` = the panel is
/// idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeetingStage {
    /// The offer is being built (peer connection + ICE gathering).
    Generating,
    /// The offer code is on screen; waiting for the host's answer code.
    Answering,
    /// The answer was submitted; the handshake is running.
    Connecting,
}

/// One event from the meeting connect task into the UI thread.
enum MeetingEvent {
    /// The offer code is ready — the answer-code sender rides along so
    /// the panel can feed the host's answer back into the SAME task
    /// (which owns the live peer connection).
    Offer {
        code: String,
        answer_tx: UnboundedSender<String>,
    },
    /// The handshake finished — the session view takes over (boxed:
    /// `SessionHandle` is huge next to the other variants and the
    /// channel moves must stay cheap — clippy's large-variant lint).
    Established(Box<SessionHandle>),
    /// Something failed before the session came up; the message is
    /// user-facing.
    Failed(String),
}

/// The data behind the answering stage of the meeting panel: the offer
/// code on display and the answer input + its sender. Kept separate
/// from the Copy `MeetingStage` so the panel borrows stay flat.
pub(crate) struct MeetingDetail {
    /// The paste code to hand to the host operator (a few KB of
    /// URL-safe base64 carrying the offer SDP + CRC).
    pub offer_code: String,
    /// The host's answer code being typed/pasted back in.
    pub answer_input: String,
    /// Feeds the host's answer into the connect task (which owns the
    /// live peer connection between the two pastes).
    pub answer_tx: UnboundedSender<String>,
}

pub struct App {
    ctx: Context,
    pub(crate) rt: crate::Runtime,

    // shared settings
    pub server_url: String,
    pub peer_id_input: String,
    pub password_input: String,
    pub display_name: String,
    pub transport_choice: TransportChoice,
    pub fps: f32,
    pub quality: f32,
    pub scale: f32,

    session: Option<SessionHandle>,
    /// Meeting-code connect (zero-infra L4): UI-visible stage + the
    /// event stream from the connect task.
    pub(crate) meeting: Option<MeetingStage>,
    pub(crate) meeting_detail: Option<MeetingDetail>,
    meeting_events: Option<UnboundedReceiver<MeetingEvent>>,
    pub(crate) host: Option<HostHandle>,
    host_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    host_consent_rx: Option<
        std::sync::mpsc::Receiver<(PeerId, String, std::sync::mpsc::Sender<SessionDecision>)>,
    >,

    /// Optional TOTP code typed for hosts that require a second factor.
    pub totp_input: String,

    pub config: AgentConfig,
    pub status_message: String,
    /// The current `status_message` is an error («Введите пароль»,
    /// «Подключение не удалось…») — the connect card paints it gold
    /// instead of muted gray so it cannot be missed on a phone, where a
    /// weak small line reads as «ничего не происходит».
    pub(crate) status_is_error: bool,
    /// Focus the partner-password field on the next frame (empty-password
    /// connect attempt — on a phone the keyboard must come up at once).
    pub(crate) focus_password: bool,
    pub host_password_input: String,

    /// Optional signaling endpoint of the CONTACT being dialed (the
    /// «▶» button on a contact row). Tried FIRST in the ladder — the
    /// contact's private tunnel knows the host's registry even when
    /// both peers sit behind symmetric NATs with nothing in common.
    /// One-shot: consumed by the next connect.
    pub contact_endpoint_hint: Option<String>,

    /// Saved contacts + connection history (`addressbook.toml`).
    pub book: AddressBook,
    /// Brand assets (ghost logo + action icons) decoded once at startup.
    pub brand: crate::branding::Brand,
    /// mDNS browser for LAN discovery (Phase 3); refreshed on a
    /// background thread for the whole app lifetime.
    pub discovery: crate::discovery::Discovery,
    // Address-book form state (shared with the contacts window).
    pub(crate) new_label: String,
    pub(crate) new_target: String,
    pub(crate) new_endpoint: String,
    /// «Контакты» drawer open (AnyDesk-style device panel).
    pub(crate) show_contacts: bool,
    /// Settings drawer open (TeamViewer-style «Options»). All settings
    /// live here — the home screen shows none.
    pub(crate) show_settings: bool,
    /// Selected section of the settings drawer.
    pub(crate) settings_nav: settings::SettingsTab,
    /// Contact-search scratch field (contacts window).
    pub(crate) contacts_search: String,
    /// Whether the «add contact» form starts expanded.
    pub(crate) add_contact_open: bool,
    /// Contact id currently being renamed (inline editor in the list).
    pub(crate) renaming_id: Option<String>,
    /// Scratch buffer for the inline rename editor.
    pub(crate) rename_label: String,
    /// Whether the inline rename editor already grabbed keyboard focus.
    pub(crate) rename_focused: bool,
    /// Contact id whose Wake-on-LAN MAC is being edited inline (⚡
    /// editor in the contacts drawer).
    pub(crate) wol_edit_id: Option<String>,
    /// Scratch buffer for the inline MAC editor.
    pub(crate) wol_edit_mac: String,
    /// Unattended password shown in the host card (TeamViewer-style);
    /// cached so the keychain is not queried every frame.
    pub(crate) unattended_display: Option<String>,
    /// Host-card password reveal toggle.
    pub(crate) reveal_password: bool,
    /// History ts of the current connection attempt.
    cur_hist_ts: Option<u64>,
    /// Unix ts when the current attempt actually connected (for duration).
    cur_connected_at: Option<u64>,
    /// System tray (Windows/macOS): icon + menu, TeamViewer-style
    /// background operation. `None` where the tray is unavailable.
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) tray: Option<crate::tray::Tray>,
    /// Actions picked in the tray menu (queued by the event handlers).
    #[cfg(any(windows, target_os = "macos"))]
    tray_action_rx: Option<std::sync::mpsc::Receiver<crate::tray::TrayAction>>,
    /// The main window is currently hidden (app lives in the tray).
    #[cfg(any(windows, target_os = "macos"))]
    window_hidden: bool,
    /// Tray «Выход» pressed — the next close request must really exit.
    #[cfg(any(windows, target_os = "macos"))]
    quit_requested: bool,
    /// `--tray` CLI flag (MSI autostart): hide the window on the first
    /// frame; the app keeps running in the tray.
    #[cfg(any(windows, target_os = "macos"))]
    start_hidden: bool,
    /// The window was revealed after the first dark frame (the reveal
    /// happens exactly once; see `update`).
    revealed: bool,
    /// Cached Windows-service state for the settings row («Служба
    /// Windows») — SCM queries are cheap but not per-frame cheap.
    #[cfg(windows)]
    svc_state: Option<crate::service_ctl::SvcState>,
    #[cfg(windows)]
    svc_state_at: Option<std::time::Instant>,
    /// The OpacusRAgent service is RUNNING: it already supervises the
    /// per-session agent, so the GUI must not start a second in-process
    /// agent (it would register a duplicate ID on the same server).
    /// Always `false` off Windows (`query_state` answers NotInstalled).
    pub(crate) service_hosts: bool,
    /// Last time the ID card re-read `last_peer_id` from the config
    /// file. The service child (and CLI runs) persist the assigned ID
    /// there; the GUI hosts no agent while the service runs, so this
    /// poll is how the card learns the ID (throttled, cheap).
    last_id_refresh_at: Option<std::time::Instant>,

    /// Embedded libp2p node for the experimental decentralized mode
    /// (Настройки → Децентрализованный). Desktop and Android: the
    /// libp2p stack adds no new native build on Android (aws-lc-rs/
    /// ring are already linked via opacusr-transport). iOS: not built.
    #[cfg(not(target_os = "ios"))]
    pub(crate) p2p: Option<crate::p2p::P2pUi>,
    /// Scratch: PeerId to ping in the decentralized tab.
    pub p2p_ping_input: String,
    /// Scratch: bootstrap list editor (decentralized tab), one multiaddr
    /// per line.
    pub p2p_bootstrap_edit: String,
}

/// Tool drawers docked to the right edge («Настройки» / «Контакты»).
/// Mutually exclusive: opening one closes the other — they are menus
/// under the top-bar buttons, not stackable free windows (floating
/// windows overlapped each other and the main screen and could escape
/// the window bounds). The history is NOT a drawer anymore — it is the
/// main window content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ToolDrawer {
    Settings,
    Contacts,
}

impl App {
    /// Open the given drawer, closing the others; clicking the drawer
    /// that is already open closes it (toggle).
    pub(crate) fn toggle_drawer(&mut self, d: ToolDrawer) {
        let was_open = match d {
            ToolDrawer::Settings => self.show_settings,
            ToolDrawer::Contacts => self.show_contacts,
        };
        self.close_drawers();
        match d {
            ToolDrawer::Settings => self.show_settings = !was_open,
            ToolDrawer::Contacts => self.show_contacts = !was_open,
        }
    }

    /// Close every tool drawer.
    pub(crate) fn close_drawers(&mut self) {
        self.show_settings = false;
        self.show_contacts = false;
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        // Brand textures must be decoded BEFORE ctx moves into Self —
        // egui::Context is cheap to clone, but one clone is enough here.
        let brand = crate::branding::Brand::load(&cc.egui_ctx);
        let config = AgentConfig::load();
        // «Имя в сети»: the machine name by default (Rev-3 mockup),
        // editable; a user-customized config name wins.
        let env_user = std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_default();
        let display_name = if config.name.trim().is_empty() || config.name == env_user {
            theme::machine_name()
        } else {
            config.name.clone()
        };
        let bootstrap_edit = config.p2p_bootstrap.join("\n");
        let mut app = Self {
            ctx,
            rt: spawn_runtime(),
            server_url: config.server_url.clone(),
            peer_id_input: String::new(),
            contact_endpoint_hint: None,
            password_input: String::new(),
            display_name,
            transport_choice: TransportChoice::Auto,
            fps: config.fps as f32,
            quality: config.jpeg_quality as f32,
            scale: config.scale_percent as f32,
            session: None,
            meeting: None,
            meeting_detail: None,
            meeting_events: None,
            host: None,
            host_shutdown: None,
            host_consent_rx: None,
            config,
            status_message: "Готово.".into(),
            status_is_error: false,
            focus_password: false,
            host_password_input: String::new(),
            totp_input: String::new(),
            book: AddressBook::load(),
            brand,
            discovery: crate::discovery::Discovery::start(),
            new_label: String::new(),
            new_target: String::new(),
            new_endpoint: String::new(),
            show_contacts: false,
            show_settings: false,
            settings_nav: settings::SettingsTab::General,
            contacts_search: String::new(),
            add_contact_open: false,
            renaming_id: None,
            rename_label: String::new(),
            rename_focused: false,
            wol_edit_id: None,
            wol_edit_mac: String::new(),
            unattended_display: None,
            reveal_password: false,
            cur_hist_ts: None,
            cur_connected_at: None,
            #[cfg(any(windows, target_os = "macos"))]
            tray: None,
            #[cfg(any(windows, target_os = "macos"))]
            tray_action_rx: None,
            #[cfg(any(windows, target_os = "macos"))]
            window_hidden: false,
            #[cfg(any(windows, target_os = "macos"))]
            quit_requested: false,
            #[cfg(any(windows, target_os = "macos"))]
            start_hidden: std::env::args().any(|a| a == "--tray"),
            revealed: false,
            #[cfg(windows)]
            svc_state: None,
            #[cfg(windows)]
            svc_state_at: None,
            service_hosts: false,
            last_id_refresh_at: None,
            #[cfg(not(target_os = "ios"))]
            p2p: None,
            p2p_ping_input: String::new(),
            p2p_bootstrap_edit: bootstrap_edit,
        };
        app.refresh_unattended_display();

        // Windows TeamViewer model: when the agent service is running it
        // already keeps the machine reachable (supervisor + per-session
        // child). Starting the GUI's own agent on top would register a
        // SECOND ID for the same machine — defer to the service.
        #[cfg(windows)]
        {
            app.service_hosts = matches!(
                crate::service_ctl::query_state(),
                crate::service_ctl::SvcState::Running
            );
        }

        // Single-instance (Windows): a second launch of opacusr.exe must
        // reveal THIS window instead of starting a duplicate agent/tray.
        #[cfg(windows)]
        {
            let wake_ctx = cc.egui_ctx.clone();
            crate::single_instance::set_show_callback(std::sync::Arc::new(move || {
                wake_ctx.request_repaint();
            }));
        }

        // TeamViewer-style tray: the icon outlives the window; closing
        // the window keeps the app (and its agent) in the tray.
        #[cfg(any(windows, target_os = "macos"))]
        {
            let (tx, rx) = std::sync::mpsc::channel::<crate::tray::TrayAction>();
            let wake_ctx = cc.egui_ctx.clone();
            let wake: std::sync::Arc<dyn Fn() + Send + Sync + 'static> =
                std::sync::Arc::new(move || wake_ctx.request_repaint());
            app.tray = crate::tray::Tray::create(tx, wake);
            app.tray_action_rx = Some(rx);
        }

        // Seed the beacon self-filter from the persisted ID: until the
        // first `Registered` event arrives, the looped-back own agent
        // would otherwise be listed as a foreign host.
        if let Some(id) = app.config.last_peer_id {
            app.discovery
                .own_id
                .store(id, std::sync::atomic::Ordering::Relaxed);
        }

        // Firewall exceptions for a non-MSI install (zip / portable):
        // without them Windows silently drops inbound mDNS answers and
        // UDP beacons — LAN discovery finds nothing and «connect by
        // ID» degrades to the loopback server. Best-effort in a
        // background thread (netsh needs admin; it just fails quietly).
        #[cfg(windows)]
        std::thread::Builder::new()
            .name("opacusr-fw".into())
            .spawn(crate::service_ctl::ensure_firewall_rules)
            .ok();

        // TeamViewer model: the agent starts with the app unless the
        // user turned the autostart off (Настройки → Хост) — or the
        // Windows service is already hosting (see above).
        if app.config.start_agent_automatically && !app.service_hosts {
            app.host_start_clicked();
        }

        // Experimental decentralized mode: bring the node up with the
        // app when it is enabled (Настройки → Децентрализованный).
        #[cfg(not(target_os = "ios"))]
        if app.config.p2p_enabled {
            crate::p2p::start_node(&mut app);
        }

        app
    }

    /// Tray actions + the close behavior. The window's X hides to the
    /// tray by default (TeamViewer/AnyDesk model, config `close_to_tray`
    /// defaults to `true`; old agent.toml files are migrated once — see
    /// `AgentConfig::migrate`). Real exit is tray «Выход» — with a
    /// watchdog that cannot be swallowed by a hidden-window edge case;
    /// closing for real also happens when the tray icon is unavailable
    /// or the user unticked the box in Настройки → Хост.
    ///
    /// Windows does NOT truly hide (egui #5229, fixed only in egui ≥
    /// 0.36): after a runtime `Visible(false)` the window stops
    /// receiving events entirely — `update()` never runs again, so
    /// every later tray action sits in the queue undrained forever («не
    /// восстанавливается из трея», «Выход не реагирует») and the event
    /// loop burns a CPU core. Windows therefore MINIMIZES into the
    /// tray: an iconic window is still visible to winit, the loop keeps
    /// running, and `Minimized(false)` restores it. macOS delivers
    /// events to hidden windows fine and keeps the real hide.
    #[cfg(any(windows, target_os = "macos"))]
    fn process_tray(&mut self, ctx: &Context) {
        use crate::tray::TrayAction;
        use egui::ViewportCommand;

        if !self.quit_requested && ctx.input(|i| i.viewport().close_requested()) {
            if self.tray.is_some() && self.config.close_to_tray {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                // The #5229 split (see the doc comment): Windows
                // minimizes, macOS hides.
                #[cfg(windows)]
                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                #[cfg(target_os = "macos")]
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.window_hidden = true;
                self.status_message = "Свернуто в трей — OpacusR продолжает работать.".into();
            } else {
                // No tray to return to, or the user disabled close-to-tray:
                // honor the close (agent stops with the process; an
                // installed OS service keeps the machine reachable).
                self.quit_requested = true;
                self.host_stop_clicked();
                // Remove the icon deterministically: a force-exited
                // process cannot run destructors, and a dropped icon
                // can never linger on screen until hover.
                self.tray = None;
                self.tray_action_rx = None;
            }
        }

        let mut picked: Vec<TrayAction> = Vec::new();
        if let Some(rx) = &self.tray_action_rx {
            while let Ok(a) = rx.try_recv() {
                picked.push(a);
            }
        }
        for a in picked {
            match a {
                TrayAction::Show => {
                    // Un-minimize first: on Windows a hidden+minimized
                    // window ignores a bare Visible(true). This arm
                    // restores BOTH tray states — the Windows iconic
                    // window (the #5229 minimize, still "visible" to
                    // winit, so Visible(true) is a harmless no-op there)
                    // and the macOS hidden one.
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    self.window_hidden = false;
                }
                TrayAction::Hide => {
                    // Same #5229 split as the close-to-tray path above:
                    // Windows minimizes, macOS hides.
                    #[cfg(windows)]
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                    #[cfg(target_os = "macos")]
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    self.window_hidden = true;
                }
                TrayAction::StartAgent => {
                    // While the Windows service hosts the machine the
                    // GUI agent would only register a duplicate ID.
                    if self.host.is_none() && !self.service_hosts {
                        self.host_start_clicked();
                    }
                }
                TrayAction::StopAgent => {
                    if self.host.is_some() {
                        self.host_stop_clicked();
                    }
                }
                TrayAction::Quit => {
                    self.quit_requested = true;
                    self.host_stop_clicked();
                    // Drop the tray icon BEFORE the force-exit below:
                    // std::process::exit skips every destructor, and a
                    // skipped TrayIcon drop leaves a dead icon in the
                    // tray until the mouse touches it («висит в трее»
                    // after quitting).
                    self.tray = None;
                    self.tray_action_rx = None;
                    // Not canceled — eframe will exit after this frame.
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    // Watchdog: the command above normally ends the run
                    // loop within one frame. If anything ever swallows
                    // it (hidden window, winit edge case), force-exit so
                    // «Выход» can never leave a zombie in the tray.
                    std::thread::spawn(|| {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        std::process::exit(0);
                    });
                }
            }
        }

        // Keep serving while hidden: slow heartbeat so agent events and
        // consent requests keep being processed without a visible
        // window.
        if self.window_hidden {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    /// Pop the window back up when a host-side consent request arrives
    /// (the user must see and answer it even if the app lives in the
    /// tray). Restores both tray states: the Windows iconic window and
    /// the macOS hidden one.
    #[cfg(any(windows, target_os = "macos"))]
    fn auto_show_for_consent(&mut self, ctx: &Context) {
        if self.window_hidden && self.host.as_ref().is_some_and(|h| h.consent.is_some()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.window_hidden = false;
        }
    }

    /// Reload the cached unattended password for the host card display.
    /// Keychain first (its entry wins), config file as the fallback.
    pub(crate) fn refresh_unattended_display(&mut self) {
        self.unattended_display = if self.config.password_in_keychain {
            opacusr_agent::keychain::load_password()
                .unwrap_or_else(|_| self.config.password.clone())
        } else {
            self.config.password.clone()
        };
    }

    // ------------------------------------------------------------------
    // Viewer
    // ------------------------------------------------------------------

    pub(crate) fn connect_clicked(&mut self, label: Option<String>) {
        let input = self.peer_id_input.replace([' ', '-'], "");
        // Auto-fill: the password that already worked for THIS target.
        // The save existed all along (viewer_passwords on a successful
        // session), but a manually retyped ID still showed an empty
        // field — «не запоминает пароль». The field is filled visibly,
        // so the user sees what will be sent.
        if self.password_input.is_empty() {
            if let Some(pw) = self.config.viewer_passwords.get(&input) {
                self.password_input = pw.clone();
            }
        }
        let password = self.password_input.clone();
        if password.is_empty() {
            // Gold on the card + the keyboard up on the password field:
            // on a phone this must be unmissable.
            self.status_message =
                "Введите пароль компьютера — без него подключение невозможно".into();
            self.status_is_error = true;
            self.focus_password = true;
            return;
        }

        // Base values shared by every connection attempt; settings are
        // built per attempt because each signaling endpoint mints its
        // own TURN credentials. WebRTC ICE: not on iOS — the webrtc
        // stack is not compiled there (nix 0.26 is macOS-only in its
        // socket layer), iOS sessions ride the TCP relay / LAN direct.
        #[cfg(not(target_os = "ios"))]
        let base_ice: Vec<opacusr_transport::webrtc::IceServerConfig> = self
            .config
            .ice_urls
            .iter()
            .map(|u| opacusr_transport::webrtc::IceServerConfig::stun(&[u.as_str()]))
            .collect();
        let display_name = self.display_name.clone();
        let download_dir = self.config.download_dir.clone();
        let clipboard_sync = self.config.clipboard_sync;
        // Outbound proxy for signaling + relay (validated early so the
        // user sees the typo, not a cryptic connect failure).
        let proxy_raw = self.config.proxy.trim().to_string();
        if !proxy_raw.is_empty() {
            if let Err(e) = opacusr_transport::Proxy::parse(&proxy_raw) {
                self.status_message = format!("Некорректный адрес прокси: {e}");
                self.status_is_error = true;
                return;
            }
        }
        let totp = {
            let t = self.totp_input.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        // Device identity for the strong ACL layer (proto v13): signed
        // over the auth challenge, verified by the host after the proof.
        let identity = device_identity();
        let make_settings =
            move |turn: Option<opacusr_transport::turn::TurnCredentials>| -> SessionSettings {
                #[cfg(not(target_os = "ios"))]
                let webrtc = {
                    let mut ice = base_ice.clone();
                    if let Some(t) = turn {
                        let uris: Vec<&str> = t.uris.iter().map(String::as_str).collect();
                        ice.push(opacusr_transport::webrtc::IceServerConfig::turn(
                            &uris,
                            &t.username,
                            &t.password,
                        ));
                    }
                    opacusr_transport::webrtc::WebRtcConfig { ice_servers: ice }
                };
                #[cfg(target_os = "ios")]
                let _ = turn;
                SessionSettings {
                    password: password.clone(),
                    display_name: display_name.clone(),
                    download_dir: download_dir.clone(),
                    auto_accept_files: true,
                    // A print job is a physical side effect (paper): the
                    // desktop viewer always prompts (the bottom panel in
                    // the session view) instead of auto-accepting.
                    auto_accept_print: false,
                    clipboard_sync,
                    totp: totp.clone(),
                    proxy: if proxy_raw.is_empty() {
                        None
                    } else {
                        Some(proxy_raw.clone())
                    },
                    #[cfg(not(target_os = "ios"))]
                    webrtc,
                    print_dispatch: None,
                    // The closure is invoked more than once (the connect
                    // ladder retries per endpoint); the keypair is cheap
                    // to clone (32-byte seed).
                    identity: identity.clone(),
                }
            };

        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ui_events_tx, ui_events_rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = self.ctx.clone();

        if input.contains(':') {
            // LAN mode: ip:port.
            let addr = input.clone();
            self.status_message = format!("Подключение к {addr}…");
            self.status_is_error = false;
            self.rt.spawn(async move {
                match SessionClient::connect_direct(&addr, make_settings(None)).await {
                    Ok((client, mut events)) => {
                        ctx.request_repaint();
                        let run_task = tokio::spawn(client.run(cmd_rx));
                        forward_events(&mut events, &ui_events_tx).await;
                        let _ = run_task.await;
                    }
                    Err(e) => {
                        let _ =
                            ui_events_tx.send(ClientEvent::Closed(format!("connect failed: {e}")));
                    }
                }
            });
        } else {
            let host_id: PeerId = match input.parse() {
                Ok(v) if opacusr_proto::is_valid_peer_id(v) => v,
                _ => {
                    self.status_message =
                        "Введите корректный 9-значный ID или адрес ip:порт".into();
                    self.status_is_error = true;
                    self.focus_password = false;
                    return;
                }
            };
            // Route plan for «connect by ID». In zero-infra mode every
            // peer registers with its OWN signaling server, so the
            // viewer must find THAT server — or better, skip signaling
            // entirely and dial the host's direct-LAN listener. Routes
            // in order:
            //   1. direct `ip:port` targets learned for this exact ID
            //      (remembered sessions, UDP beacons, mDNS `id` TXT);
            //   2. signaling endpoints of hosts discovered on this
            //      network (their registry may know the ID);
            //   3. the configured endpoints + this machine's own server.
            // Each route is time-limited; the first handshake wins. The
            // handshake also VERIFIES direct dials: the address is only
            // accepted when the host reports the dialed ID (or no ID at
            // all — an older build), so a stale history entry pointing
            // at another machine can never start a wrong session.
            let discovered = self.discovery.snapshot();
            let mut direct: Vec<String> = self.book.lan_hosts_for(&host_id.to_string());
            // Discovered hosts (mDNS + UDP beacon) donate their direct-LAN
            // target when they carry the dialed ID: on one Wi-Fi the plain
            // 9-digit ID then works even when BOTH devices keep their
            // loopback defaults, with no signaling at all.
            for host in &discovered {
                if host.peer_id == Some(host_id) {
                    if let Some(target) = &host.lan_target {
                        if !direct.contains(target) {
                            direct.push(target.clone());
                        }
                    }
                }
            }
            // Live LAN signaling endpoints go FIRST — their registry is
            // the likeliest ID holder on this network; then the
            // user-configured ones; this machine's own server goes LAST.
            // v0.13.2-: the order was reversed and a LAN dial began with
            // «peer offline» from its own loopback registry — the one
            // endpoint that can never know a LAN peer that never dialed us.
            let mut urls: Vec<String> = Vec::new();
            // The contact's own endpoint (typed with the contact, e.g. a
            // tunnel to the host's signaling server) outranks everything:
            // the global list can be silent about the host, this one
            // cannot. One-shot: consumed regardless of the outcome.
            // (v0.13.3-: the contact's ▶ used to OVERWRITE the global
            // server_url setting instead — a hidden side effect.)
            if let Some(ep) = self.contact_endpoint_hint.take() {
                if !urls.contains(&ep) {
                    urls.push(ep);
                }
            }
            for host in &discovered {
                if let Some(url) = &host.signal_url {
                    if !urls.contains(url) {
                        urls.push(url.clone());
                    }
                }
            }
            for url in &self.config.signaling_urls {
                if !urls.contains(url) {
                    urls.push(url.clone());
                }
            }
            if !urls.contains(&self.server_url) {
                urls.push(self.server_url.clone());
            }
            urls.dedup();

            enum Route {
                /// Direct-LAN `ip:port` — no signaling, validated against
                /// the host's handshake-reported ID.
                Direct(String),
                /// A signaling endpoint; its registry resolves the ID.
                Signal(String),
            }
            let mut routes: Vec<Route> = direct.into_iter().map(Route::Direct).collect();
            routes.extend(urls.into_iter().map(Route::Signal));
            let total = routes.len();
            let choice = self.transport_choice;
            let turn_api = self.config.turn_api;
            self.status_message = format!("Поиск хоста {host_id}: проверяю {total} путь(ей)…");
            self.status_is_error = false;
            self.rt.spawn(async move {
                let mut cmd_rx = Some(cmd_rx);
                // Keep EVERY route's own failure for the final report:
                // v0.13.1 showed only the last route's error, which on a
                // dual-network phone was its own mobile-data endpoint —
                // the informative LAN timeouts scrolled away unseen.
                let mut errs: Vec<String> = Vec::new();
                for (i, route) in routes.iter().enumerate() {
                    let (target, direct) = match route {
                        Route::Direct(addr) => (addr.clone(), true),
                        Route::Signal(url) => (url.clone(), false),
                    };
                    let _ = ui_events_tx.send(ClientEvent::Notice(format!(
                        "путь {}/{total}: {target}",
                        i + 1
                    )));
                    // Time-limited TURN credentials from THIS endpoint's
                    // `GET /turn` (coturn REST API), when it mints them;
                    // any failure just leaves the STUN-only configuration.
                    // Direct dials never need TURN.
                    let mut turn = None;
                    if turn_api && !direct {
                        if let Some(endpoint) = opacusr_transport::turn::turn_endpoint_of(&target) {
                            let fetched = tokio::task::spawn_blocking(move || {
                                opacusr_transport::turn::fetch_turn_credentials(&endpoint)
                            })
                            .await
                            .ok();
                            if let Some(Ok(creds)) = fetched {
                                turn = Some(creds);
                            }
                        }
                    }
                    let settings = make_settings(turn);
                    type ConnectOk = (
                        SessionClient,
                        tokio::sync::mpsc::UnboundedReceiver<ClientEvent>,
                    );
                    let attempt: std::pin::Pin<
                        Box<
                            dyn std::future::Future<Output = Result<ConnectOk, TransportError>>
                                + Send,
                        >,
                    > = if direct {
                        Box::pin(SessionClient::connect_direct(&target, settings))
                    } else {
                        Box::pin(SessionClient::connect_via_server(
                            &target, host_id, settings, choice,
                        ))
                    };
                    // A direct LAN dial either completes within seconds or
                    // is being silently dropped (client isolation / wrong
                    // network / firewall) — holding a dead target 25 s just
                    // stretches the wait; signaling routes keep the
                    // generous cap because a working one may fall back to
                    // the relay internally before it finishes.
                    let cap = if direct { 12 } else { 25 };
                    match tokio::time::timeout(std::time::Duration::from_secs(cap), attempt).await {
                        Ok(Ok((client, mut events))) => {
                            // Direct dials are validated against the ID
                            // the host reports in its handshake: another
                            // machine may hold the same address today
                            // (DHCP churn, a stale history entry). A
                            // host that reports no ID (older build) is
                            // accepted as-is.
                            if direct {
                                if let Some(hid) = client.host_id {
                                    if hid != host_id {
                                        errs.push(format!("{target}: другой узел (id {hid})"));
                                        let _ = ui_events_tx.send(ClientEvent::Notice(
                                            "по этому адресу другой узел, пробую следующий путь…"
                                                .into(),
                                        ));
                                        continue;
                                    }
                                    let _ = ui_events_tx.send(ClientEvent::SessionRoute {
                                        peer_id: host_id.to_string(),
                                        target: target.clone(),
                                        direct: true,
                                    });
                                }
                            }
                            ctx.request_repaint();
                            if let Some(cmd_rx) = cmd_rx.take() {
                                let run_task = tokio::spawn(client.run(cmd_rx));
                                forward_events(&mut events, &ui_events_tx).await;
                                let _ = run_task.await;
                            }
                            return;
                        }
                        Ok(Err(e)) => {
                            errs.push(format!("{target}: {e}"));
                            let _ = ui_events_tx.send(ClientEvent::Notice(
                                "путь не сработал, пробую следующий…".into(),
                            ));
                        }
                        Err(_) => {
                            errs.push(format!("{target}: timed out"));
                            let _ = ui_events_tx.send(ClientEvent::Notice(
                                "путь не ответил, пробую следующий…".into(),
                            ));
                        }
                    }
                }
                let mut reason = String::from("all signaling endpoints failed");
                if errs.is_empty() {
                    reason.push_str(" (no routes available)");
                } else {
                    reason.push_str(":\n• ");
                    reason.push_str(&errs.join("\n• "));
                }
                let _ = ui_events_tx.send(ClientEvent::Closed(reason));
            });
        }

        // History: remember the attempt; the outcome is filled in by the
        // Connected/Closed event handlers below.
        let ts = now_secs();
        self.book.push_history(HistoryEntry {
            ts,
            label,
            target: input,
            outcome: Outcome::Unknown,
            duration_secs: None,
        });
        let _ = self.book.save();
        self.cur_hist_ts = Some(ts);
        self.cur_connected_at = None;

        self.session = Some(SessionHandle::new(cmd_tx, ui_events_rx));
        // The WoL panel reads an address-book snapshot taken NOW (the
        // panel never touches the live book; the meeting-code path below
        // spawns without `self` access and starts with an empty list —
        // free-form MAC entry still works there).
        if let Some(s) = self.session.as_mut() {
            s.wol_contacts = self.book.sorted_contacts();
        }
        // A desktop screen letterboxed into a portrait phone was the
        // «маленькое окно» complaint: hold sensor-landscape for the
        // whole session (TeamViewer behavior); disconnect restores
        // full-sensor rotation.
        crate::android_sysui::set_landscape(true);
    }

    // ------------------------------------------------------------------
    // Meeting codes (zero-infra Phase 4, docs/serverless.md §3C)
    // ------------------------------------------------------------------

    /// «Создать код подключения»: the meeting-code offer, phase 1. The
    /// panel drives the two paste steps; the connect task owns the live
    /// peer connection between them.
    pub(crate) fn meeting_clicked(&mut self) {
        // Same gate as the CTA: no password — no session (the meeting
        // handshake authenticates with it just like every other path).
        if self.password_input.is_empty() {
            self.status_message =
                "Введите пароль компьютера — без него подключение невозможно".into();
            self.status_is_error = true;
            self.focus_password = true;
            return;
        }
        // iOS: the WebRTC stack is not compiled there (nix 0.26 is
        // macOS-only in its socket layer) — meeting codes cannot work,
        // say so honestly instead of shipping a dead panel.
        #[cfg(target_os = "ios")]
        {
            self.status_message =
                "Коды встречи недоступны на iOS: стек WebRTC не собирается для этой платформы"
                    .into();
            self.status_is_error = true;
            return;
        }
        #[cfg(not(target_os = "ios"))]
        {
            let settings = self.meeting_settings();
            let (meet_tx, meet_rx) = tokio::sync::mpsc::unbounded_channel::<MeetingEvent>();
            let (answer_tx, mut answer_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let (ui_events_tx, ui_events_rx) = tokio::sync::mpsc::unbounded_channel();
            let ctx = self.ctx.clone();
            self.rt.spawn(async move {
                match SessionClient::create_meeting_offer(&settings).await {
                    Ok(offer) => {
                        let _ = meet_tx.send(MeetingEvent::Offer {
                            code: offer.code().to_string(),
                            answer_tx,
                        });
                        // Cancel = the UI dropped its meeting state, the
                        // answer channel closes, this task exits and the
                        // offer's peer connection dies with it.
                        if let Some(answer) = answer_rx.recv().await {
                            match offer.complete(&answer, settings).await {
                                Ok((client, mut events)) => {
                                    ctx.request_repaint();
                                    let run_task = tokio::spawn(client.run(cmd_rx));
                                    // The session handle must exist before
                                    // the first forwarded event arrives.
                                    let _ = meet_tx.send(MeetingEvent::Established(Box::new(
                                        SessionHandle::new(cmd_tx, ui_events_rx),
                                    )));
                                    forward_events(&mut events, &ui_events_tx).await;
                                    let _ = run_task.await;
                                }
                                Err(e) => {
                                    let _ = meet_tx.send(MeetingEvent::Failed(format!(
                                        "Подключение по коду не удалось: {e}"
                                    )));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = meet_tx.send(MeetingEvent::Failed(format!(
                            "Не удалось создать код подключения: {e}"
                        )));
                    }
                }
            });
            self.meeting = Some(MeetingStage::Generating);
            self.meeting_detail = None;
            self.meeting_events = Some(meet_rx);
            self.status_message = "Создаю код подключения…".into();
            self.status_is_error = false;
        }
    }

    /// «Подключить» in the meeting panel: feed the pasted answer code
    /// into the connect task and switch to the connecting stage.
    pub(crate) fn meeting_submit(&mut self) {
        let Some(detail) = self.meeting_detail.as_mut() else {
            return;
        };
        let code = detail.answer_input.trim().to_string();
        if code.is_empty() {
            self.status_message = "Вставьте код ответа хоста".into();
            self.status_is_error = true;
            return;
        }
        let _ = detail.answer_tx.send(code);
        // The sender is consumed by the send: the detail (offer code +
        // input) is no longer needed.
        self.meeting = Some(MeetingStage::Connecting);
        self.meeting_detail = None;
        self.status_message = "Подключаюсь по коду встречи…".into();
        self.status_is_error = false;
    }

    /// «Отмена» in the meeting panel: drop the stage and the detail —
    /// closing the answer channel also ends the connect task.
    pub(crate) fn meeting_cancel(&mut self) {
        self.meeting = None;
        self.meeting_detail = None;
        self.meeting_events = None;
        self.status_message = "Подключение по коду встречи отменено".into();
        self.status_is_error = false;
    }

    /// SessionSettings for the meeting-code connect: everything the CTA
    /// path configures except TURN (no signaling endpoint exists here
    /// to mint credentials) and the proxy (a signaling/relay-only
    /// concern — WebRTC rides ICE directly). iOS never calls this (the
    /// meeting flow is stubbed there) and the `webrtc` field itself is
    /// cfg'd out of the settings struct.
    #[cfg(not(target_os = "ios"))]
    fn meeting_settings(&self) -> SessionSettings {
        let webrtc = opacusr_transport::webrtc::WebRtcConfig {
            ice_servers: self
                .config
                .ice_urls
                .iter()
                .map(|u| opacusr_transport::webrtc::IceServerConfig::stun(&[u.as_str()]))
                .collect(),
        };
        SessionSettings {
            password: self.password_input.clone(),
            display_name: self.display_name.clone(),
            download_dir: self.config.download_dir.clone(),
            auto_accept_files: true,
            // A print job is a physical side effect (paper): the
            // desktop viewer always prompts.
            auto_accept_print: false,
            clipboard_sync: self.config.clipboard_sync,
            totp: {
                let t = self.totp_input.trim();
                (!t.is_empty()).then(|| t.to_string())
            },
            proxy: None,
            webrtc,
            print_dispatch: None,
            identity: device_identity(),
        }
    }

    /// «Reconnect» from the history: a tap on a history row prefills
    /// the connect card with the stored target, restores the password
    /// saved after the last successful session to it (see
    /// `viewer_passwords` in the config) and starts the attempt at
    /// once. Without a stored password the card flow takes over: the
    /// gold «enter the password» line pops up and the password field
    /// gets the keyboard focus.
    pub(crate) fn history_reconnect(&mut self, target: &str, label: Option<String>) {
        let t = target.replace([' ', '-'], "");
        self.peer_id_input = t.clone();
        // The stored password wins over whatever sits in the field: the
        // tap means «connect to THIS host again» — a leftover password
        // typed for another host must not poison the attempt.
        if let Some(pw) = self.config.viewer_passwords.get(&t) {
            self.password_input = pw.clone();
        }
        self.connect_clicked(label);
    }

    fn disconnect_clicked(&mut self) {
        if let Some(s) = self.session.as_mut() {
            let _ = s.commands.send(Command::Disconnect);
        }
        self.finish_attempt();
        self.session = None;
        self.restore_phone_system_ui();
        // A failed attempt keeps its gold explanation on the card;
        // «Отключено.» only for a session that actually worked.
        if !self.status_is_error {
            self.status_message = "Отключено.".into();
        }
    }

    /// Phone system UI back to normal after a session (rotation,
    /// soft keyboard, immersive bars). Desktop: exit native fullscreen
    /// too — the ⛶/F11 mode must not leak into the home screen.
    fn restore_phone_system_ui(&mut self) {
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        crate::android_sysui::set_landscape(false);
        crate::soft_keyboard::set_soft_keyboard(&self.ctx, false);
        crate::android_sysui::set_immersive(false);
        if let Some(s) = &mut self.session {
            s.soft_keyboard_on = false;
            s.fullscreen = false;
        }
    }

    /// Finalize the history entry of the current attempt, if any.
    fn finish_attempt(&mut self) {
        if let Some(ts) = self.cur_hist_ts.take() {
            let (outcome, duration) = match self.cur_connected_at.take() {
                Some(t0) => (Outcome::Connected, Some(now_secs().saturating_sub(t0))),
                None => (Outcome::Failed, None),
            };
            self.book.finish_history(ts, outcome, duration);
            let _ = self.book.save();
        }
    }

    // ------------------------------------------------------------------
    // Host
    // ------------------------------------------------------------------

    pub(crate) fn host_start_clicked(&mut self) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let mut cfg = self.config.clone();
        cfg.server_url = self.server_url.clone();
        cfg.name = self.display_name.clone();
        cfg.fps = self.fps as u8;
        cfg.jpeg_quality = self.quality as u8;
        cfg.scale_percent = self.scale as u16;
        let unattended = cfg.is_unattended();
        let (consent_tx, consent_rx) =
            std::sync::mpsc::channel::<(PeerId, String, std::sync::mpsc::Sender<SessionDecision>)>(
            );

        let service = AgentService {
            cfg: cfg.clone(),
            events: tx,
            demo: false,
            unattended,
            my_id: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            mdns: None,
            census: std::sync::Arc::default(),
        };
        self.rt.spawn(async move {
            let consent = move |id: PeerId, name: &str, _platform| -> SessionDecision {
                let (ans_tx, ans_rx) = std::sync::mpsc::channel();
                if consent_tx.send((id, name.to_string(), ans_tx)).is_err() {
                    return SessionDecision::Reject;
                }
                // 30 s: must stay inside the 45 s server-side peer TTL, or
                // a slow answer leaves the host de-registered forever (the
                // old 60 s did exactly that — «машина пропала с сервера»).
                ans_rx
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap_or(SessionDecision::Reject)
            };
            let _ = service.run(consent, shutdown_rx).await;
        });
        self.host = Some(HostHandle {
            events: rx,
            my_id: None,
            notices: Vec::new(),
            consent: None,
            commands: None,
            session_active: false,
        });
        self.host_consent_rx = Some(consent_rx);
        self.host_shutdown = Some(shutdown_tx);
        self.status_message = if unattended {
            "Агент запущен (режим без присмотра).".into()
        } else {
            "Агент запущен (каждое подключение подтверждается вручную).".into()
        };
    }

    pub(crate) fn host_stop_clicked(&mut self) {
        if let Some(tx) = self.host_shutdown.take() {
            let _ = tx.send(true);
        }
        self.host = None;
        self.host_consent_rx = None;
        self.status_message = "Агент остановлен.".into();
    }

    /// Cached SCM state for the settings row (refreshed at most every
    /// two seconds while the settings window is open).
    #[cfg(windows)]
    pub(crate) fn svc_state_cached(&mut self) -> crate::service_ctl::SvcState {
        let fresh = self
            .svc_state_at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2));
        if !fresh {
            self.svc_state = Some(crate::service_ctl::query_state());
            self.svc_state_at = Some(std::time::Instant::now());
        }
        self.svc_state
            .unwrap_or(crate::service_ctl::SvcState::NotInstalled)
    }

    /// Drop the cached service state (after an install attempt).
    #[cfg(windows)]
    pub(crate) fn svc_state_refresh(&mut self) {
        self.svc_state_at = None;
    }

    pub(crate) fn save_host_password(&mut self) {
        let p = self.host_password_input.trim().to_string();
        if p.len() < 4 {
            self.status_message = "Пароль слишком короткий — минимум 4 символа.".into();
            self.status_is_error = true;
            return;
        }
        // Prefer the OS keychain; fall back to the 0600 config file.
        match opacusr_agent::keychain::store_password(&p) {
            Ok(()) => {
                self.config.password = None;
                self.config.password_in_keychain = true;
                self.status_message = "Пароль сохранён в связке ключей ОС.".into();
            }
            Err(e) => {
                self.config.password = Some(p);
                self.config.password_in_keychain = false;
                self.status_message = format!(
                    "Связка ключей недоступна ({e}) — пароль сохранён в конфиг с правами 0600."
                );
            }
        }
        self.status_is_error = false;
        self.host_password_input.clear();
        match self.config.save() {
            Ok(path) => {
                self.status_message
                    .push_str(&format!(" (файл: {})", path.display()));
            }
            Err(e) => {
                self.status_message = format!("Не сохранить настройки: {e}");
                self.status_is_error = true;
            }
        }
    }
}

/// Forward client events into the UI bridge until the session closes.
async fn forward_events(
    events: &mut UnboundedReceiver<ClientEvent>,
    ui_tx: &UnboundedSender<ClientEvent>,
) {
    while let Some(ev) = events.recv().await {
        let closed = matches!(ev, ClientEvent::Closed(_));
        if ui_tx.send(ev).is_err() || closed {
            break;
        }
    }
}

impl eframe::App for App {
    // eframe 0.35 split the old `App::update` into `logic` (no painting)
    // and `ui` (painting, receives a root Ui instead of the Context).
    // All of OpacusR's per-frame work paints, so everything stays in
    // `ui`; the Context is recovered from the root Ui.
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx();
        // Re-assert the dark Rev-3 visuals every frame: egui's system
        // theme sync would otherwise repaint the UI light on Windows
        // with a light OS theme.
        crate::theme::install_visuals_each_frame(ctx);
        // Android system-bar insets are painted into the shared root Ui
        // below (same frame, same panel stack — see the tail of update).
        // First frame bookkeeping: the window was created hidden
        // (`with_visible(false)` in main.rs) so nothing white can flash
        // before egui paints. Apply the native dark chrome (DWM title
        // bar on Windows), then reveal the window already dark.
        // `--tray` (MSI autostart) keeps it hidden: the tray icon takes
        // over (Windows/macOS — Linux has no tray module).
        apply_native_chrome(frame);
        // A second launch (single-instance guard) asked us to show up.
        #[cfg(windows)]
        if crate::single_instance::take_show_request() {
            self.start_hidden = false;
            self.window_hidden = false;
            self.revealed = true;
            // Un-minimize first (see TrayAction::Show): a hidden or
            // minimized window on Windows may ignore a bare Visible.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        #[cfg(any(windows, target_os = "macos"))]
        if self.start_hidden {
            self.start_hidden = false;
            // `--tray` (MSI autostart) hides the window ONLY when a tray
            // icon exists to bring it back; without one an invisible app
            // could never be exited at all.
            if self.tray.is_some() {
                self.window_hidden = true;
            }
        }
        #[cfg(any(windows, target_os = "macos"))]
        let stay_in_tray = self.window_hidden;
        #[cfg(not(any(windows, target_os = "macos")))]
        let stay_in_tray = false;
        if !self.revealed && !stay_in_tray {
            self.revealed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        crate::update_banner::ensure_started(ctx);

        // The service child (or a CLI `run`) assigns and persists the
        // host ID while this GUI shows the card. Re-read it throttled
        // so «регистрация на сервере…» turns into the real ID within a
        // few seconds. Only when this GUI hosts no agent itself (its
        // registration updates the field in memory directly).
        if self.host.is_none()
            && self
                .last_id_refresh_at
                .is_none_or(|t| t.elapsed().as_secs() >= 3)
        {
            self.last_id_refresh_at = Some(std::time::Instant::now());
            self.config.last_peer_id = AgentConfig::load().last_peer_id;
        }

        // Tray + close-to-tray (TeamViewer model). Runs first so a
        // queued «Выход» short-circuits the frame.
        #[cfg(any(windows, target_os = "macos"))]
        self.process_tray(ctx);
        // Keep repainting while a session streams.
        if self.session.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }

        // ---- poll consent bridge ----
        if let Some(consent_rx) = &self.host_consent_rx {
            while let Ok((id, name, ans)) = consent_rx.try_recv() {
                if let Some(h) = &mut self.host {
                    h.consent = Some((id, name, ans));
                    ctx.request_repaint();
                }
            }
        }

        // ---- poll the embedded libp2p node (decentralized mode) ----
        #[cfg(not(target_os = "ios"))]
        crate::p2p::poll_events(self, ctx);

        // ---- poll host events (into a buffer, then apply) ----
        let mut host_evs = Vec::new();
        if let Some(host) = &mut self.host {
            crate::TryPoll::poll_all(&mut host.events, |ev| host_evs.push(ev));
        }
        for ev in host_evs {
            if let Some(h) = &mut self.host {
                match ev {
                    AgentEvent::Registered { id, .. } => {
                        h.my_id = Some(id);
                        // Publish to discovery: beacons carrying this ID
                        // are the machine's own agent looped back over
                        // broadcast — the listener must skip them.
                        self.discovery
                            .own_id
                            .store(id, std::sync::atomic::Ordering::Relaxed);
                        // Persist the server-assigned ID so the home
                        // card can keep showing it while offline.
                        if self.config.last_peer_id != Some(id) {
                            self.config.last_peer_id = Some(id);
                            let _ = self.config.save();
                        }
                    }
                    AgentEvent::SessionEnded { reason } => {
                        h.commands = None;
                        h.session_active = false;
                        h.notices.push(format!("session ended: {reason}"))
                    }
                    AgentEvent::Notice(text) => {
                        h.notices.push(text);
                        if h.notices.len() > 200 {
                            h.notices.drain(..100);
                        }
                    }
                    AgentEvent::IncomingRequest { .. } => {}
                    AgentEvent::SessionStarted { commands, .. } => {
                        h.commands = Some(commands);
                        h.session_active = true;
                    }
                }
            }
        }

        // ---- poll meeting-code connect events (into a buffer, then apply) ----
        let mut meet_evs = Vec::new();
        if let Some(rx) = self.meeting_events.as_mut() {
            crate::TryPoll::poll_all(rx, |ev| meet_evs.push(ev));
        }
        for ev in meet_evs {
            match ev {
                MeetingEvent::Offer { code, answer_tx } => {
                    self.meeting = Some(MeetingStage::Answering);
                    self.meeting_detail = Some(MeetingDetail {
                        offer_code: code,
                        answer_input: String::new(),
                        answer_tx,
                    });
                    self.status_message = "Код подключения готов — отправьте его хосту".into();
                    self.status_is_error = false;
                }
                MeetingEvent::Established(handle) => {
                    self.meeting = None;
                    self.meeting_detail = None;
                    self.meeting_events = None;
                    // The session view opens; the Connected event (and
                    // the picture) arrive through the handle's channel.
                    self.session = Some(*handle);
                    self.cur_hist_ts = None;
                    self.cur_connected_at = None;
                    // Same rotation hold as every other connect (see
                    // connect_clicked).
                    crate::android_sysui::set_landscape(true);
                }
                MeetingEvent::Failed(msg) => {
                    self.meeting = None;
                    self.meeting_detail = None;
                    self.meeting_events = None;
                    self.status_message = msg;
                    self.status_is_error = true;
                }
            }
        }

        // ---- poll session events (into a buffer, then apply) ----
        let mut sess_evs = Vec::new();
        if let Some(sess) = &mut self.session {
            crate::TryPoll::poll_all(&mut sess.events, |ev| sess_evs.push(ev));
        }
        for ev in sess_evs {
            // Route learning touches only the address book — do it
            // before the session borrow so it survives even if the
            // session is dropped right away.
            if let ClientEvent::SessionRoute {
                peer_id,
                target,
                direct,
            } = &ev
            {
                if *direct {
                    self.book.learn_lan_host(peer_id, target.clone());
                    let _ = self.book.save();
                }
                continue;
            }
            let Some(sess) = &mut self.session else {
                return;
            };
            match ev {
                ClientEvent::Connected {
                    host_name,
                    screen,
                    view_only,
                    screens,
                    audio_available,
                    codec,
                    fps_hint,
                    recording,
                    tunnel,
                    transport,
                    ..
                } => {
                    sess.screen = screen;
                    sess.view_only = view_only;
                    sess.screens = screens;
                    sess.audio_available = audio_available;
                    sess.codec = Some(codec);
                    sess.fps_hint = fps_hint;
                    sess.recording = recording;
                    sess.tunnel_available = tunnel;
                    // Which ladder rung won (tcp( / webrtc(dtls,p2p) /
                    // webrtc(dtls,turn) / relay(...) — the stats panel's
                    // «Соединение» row.
                    sess.transport = Some(transport);
                    sess.selected_screen = 0;
                    sess.clipboard_sync = true;
                    sess.status = format!(
                        "подключено к {host_name}{}",
                        if view_only {
                            " (только просмотр)"
                        } else {
                            ""
                        }
                    );
                    sess.host_name = host_name;
                    self.cur_connected_at = Some(now_secs());
                    if let Some(ts) = self.cur_hist_ts {
                        self.book.mark_outcome(ts, Outcome::Connected);
                    }
                    let typed = self.peer_id_input.replace([' ', '-'], "");
                    // The handshake just proved this password works for
                    // this target — keep it so the next reconnect from
                    // history is one tap. Config is 0600 (0.10.7+).
                    if !self.password_input.is_empty()
                        && self.config.viewer_passwords.get(&typed).map(String::as_str)
                            != Some(self.password_input.as_str())
                    {
                        self.config
                            .viewer_passwords
                            .insert(typed.clone(), self.password_input.clone());
                        let _ = self.config.save();
                    }
                    self.book.touch_by_target(&typed);
                    let _ = self.book.save();
                }
                ClientEvent::Frame { frame, wire_bytes } => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    match &mut sess.texture {
                        Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                        None => {
                            sess.texture =
                                Some(ctx.load_texture("remote", img, egui::TextureOptions::LINEAR));
                        }
                    }
                    // Keep the last frame for "print current frame":
                    // refreshed at most twice a second (a full RGBA copy
                    // per frame would be wasteful at 60 fps).
                    let now = std::time::Instant::now();
                    if sess
                        .last_frame_at
                        .map(|t| now.duration_since(t).as_millis() >= 500)
                        .unwrap_or(true)
                    {
                        sess.last_frame = Some((frame.width, frame.height, frame.rgba.clone()));
                        sess.last_frame_at = Some(now);
                    }
                    // Link statistics: sliding 2 s window of (arrival, wire bytes).
                    sess.stream_res = (frame.width, frame.height);
                    sess.stats_win.push_back((now, wire_bytes as u64));
                    while let Some(&(t, _)) = sess.stats_win.front() {
                        if now.duration_since(t).as_secs_f32() <= 2.0 {
                            break;
                        }
                        sess.stats_win.pop_front();
                    }
                    if sess.stats_win.len() >= 2 {
                        let span = now
                            .duration_since(sess.stats_win.front().unwrap().0)
                            .as_secs_f32();
                        if span > 0.2 {
                            let n = sess.stats_win.len() as f32;
                            let bytes: u64 = sess.stats_win.iter().map(|(_, b)| b).sum();
                            sess.recv_fps = n / span;
                            sess.bitrate_bps = (bytes as f64 / span as f64) as u64;
                        }
                    }
                }
                ClientEvent::Chat { text, .. } => sess.chat.push(format!("[host] {text}")),
                ClientEvent::Rtt(rtt) => sess.rtt = rtt,
                ClientEvent::CursorShape {
                    id,
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba,
                } => {
                    if width == 0 || height == 0 {
                        continue;
                    }
                    // A bare cursor sprite is invisible on matching
                    // backgrounds (black arrow on a dark desktop — the
                    // 0.12.1 report). Give every shape a 1-px contrasting
                    // outline: transparent pixels adjacent to any opaque
                    // pixel turn white (alpha 220). The core pixels stay
                    // untouched, so the pointer remains recognizable.
                    let outlined = outline_rgba(&rgba, width as usize, height as usize);
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &outlined,
                    );
                    let tex =
                        ctx.load_texture(format!("cursor-{id}"), img, egui::TextureOptions::LINEAR);
                    sess.cursor_shapes.insert(
                        id,
                        RemoteCursor {
                            texture: tex,
                            hotspot: (hotspot_x as f32, hotspot_y as f32),
                            size: (width as f32, height as f32),
                        },
                    );
                    // Cursors change shape rarely; a small cache covers
                    // arrow/caret/hand/resign… plus headroom. Bounded so a
                    // pathological host cannot grow it forever.
                    if sess.cursor_shapes.len() > 32 {
                        sess.cursor_shapes.clear();
                    }
                }
                ClientEvent::CursorPos {
                    x,
                    y,
                    visible,
                    shape_id,
                } => {
                    sess.cursor_pos = Some((x, y, visible, shape_id));
                }
                ClientEvent::FtStarted { id, name, total } => {
                    sess.uploads.push((id, name, 0, total));
                }
                ClientEvent::FtProgress { id, done, total } => {
                    if let Some(row) = sess.uploads.iter_mut().find(|(i, ..)| *i == id) {
                        row.2 = done;
                        row.3 = total;
                    }
                }
                ClientEvent::FtSentDone { id, ok } => {
                    sess.chat.push(format!(
                        "отправка файла #{id} {}",
                        if ok { "done ✓" } else { "failed ✗" }
                    ));
                    sess.uploads.retain(|(i, ..)| *i != id);
                }
                ClientEvent::FtReceivedDone { path, verified } => {
                    sess.chat.push(format!(
                        "хост отправил {} ({})",
                        path.display(),
                        if verified {
                            "verified ✓"
                        } else {
                            "hash mismatch ✗"
                        }
                    ));
                }
                ClientEvent::FtFailed { reason, .. } => sess.status = format!("передача: {reason}"),
                ClientEvent::TermOpened { ok, error, .. } => {
                    sess.term_open = ok;
                    if !ok {
                        sess.status = format!("terminal: {}", error.unwrap_or_default());
                    }
                }
                ClientEvent::TermData { data, .. } => {
                    sess.term_out.push_str(&String::from_utf8_lossy(&data));
                    let len = sess.term_out.len();
                    if len > 256 * 1024 {
                        sess.term_out.drain(..len - 128 * 1024);
                    }
                }
                ClientEvent::ProcList { ok, error, entries } => {
                    sess.proc_requested = false;
                    if ok {
                        sess.proc_entries = entries;
                        sess.proc_error = None;
                    } else {
                        sess.proc_entries.clear();
                        sess.proc_error = Some(
                            error.unwrap_or_else(|| "хост не ответил на запрос списка".into()),
                        );
                    }
                }
                ClientEvent::ProcKillResult { pid, ok, error } => {
                    sess.proc_note = Some(if ok {
                        format!("pid {pid}: kill отправлен — процесс завершается")
                    } else {
                        format!("pid {pid}: {}", error.unwrap_or_else(|| "ошибка".into()))
                    });
                }
                ClientEvent::WolResult { ok, error } => {
                    sess.wol_requested = false;
                    sess.wol_note = Some((
                        ok,
                        if ok {
                            "пакет разослан хостом — машине может понадобиться десяток секунд на подъём".into()
                        } else {
                            error.unwrap_or_else(|| "хост не смог разослать пакет".into())
                        },
                    ));
                }
                ClientEvent::TunnelListening {
                    listen_port,
                    target_host,
                    target_port,
                } => {
                    sess.status = format!(
                        "туннель: 127.0.0.1:{listen_port} → {target_host}:{target_port} (через хост)"
                    );
                    sess.tunnels.push((listen_port, target_host, target_port));
                }
                ClientEvent::TunnelOpened { ok, error, .. } => {
                    if !ok {
                        sess.status = format!(
                            "туннель отклонён: {}",
                            error.unwrap_or_else(|| "unknown".into())
                        );
                    }
                }
                ClientEvent::TunnelClosed { .. } => {}
                ClientEvent::PrintIncoming {
                    id,
                    name,
                    size,
                    format,
                } => {
                    sess.pending_print = Some(crate::view::PrintPrompt {
                        id,
                        name,
                        size,
                        format,
                    });
                    sess.status = format!(
                        "хост хочет напечатать «{}» ({}) — подтвердите внизу",
                        sess.pending_print
                            .as_ref()
                            .map(|p| p.name.as_str())
                            .unwrap_or(""),
                        crate::view::print_size_label(
                            sess.pending_print.as_ref().map(|p| p.size).unwrap_or(0),
                        ),
                    );
                }
                ClientEvent::PrintDone {
                    id,
                    ok,
                    printer,
                    error,
                } => {
                    if sess.pending_print.as_ref().is_some_and(|p| p.id == id) {
                        sess.pending_print = None;
                    }
                    if ok {
                        sess.status = match &printer {
                            Some(p) => format!("печать: документ отправлен на «{p}»"),
                            None => "печать: документ отправлен на принтер по умолчанию".into(),
                        };
                    } else {
                        sess.status = format!(
                            "печать не выполнена: {}",
                            error.unwrap_or_else(|| "unknown".into())
                        );
                    }
                }
                ClientEvent::PrintCancelled { id, reason } => {
                    if sess.pending_print.as_ref().is_some_and(|p| p.id == id) {
                        sess.pending_print = None;
                        sess.status = format!("задание печати отменено хостом: {reason}");
                    }
                }
                ClientEvent::QualityTier {
                    tier,
                    fps,
                    jpeg_quality,
                    scale_percent,
                    enabled,
                } => {
                    sess.quality_adaptive = enabled;
                    sess.quality_tier = if enabled { Some(tier) } else { None };
                    sess.quality_params = Some((fps, jpeg_quality, scale_percent));
                }
                ClientEvent::HostStats {
                    encode_ms,
                    capture_ms,
                    target_fps,
                } => {
                    sess.encode_ms = Some(encode_ms);
                    sess.capture_ms = Some(capture_ms);
                    sess.target_fps = Some(target_fps);
                }
                ClientEvent::FramesLost(total) => {
                    sess.frames_lost = total;
                }
                ClientEvent::SessionRoute { .. } => {
                    // Handled before the session borrow (the address
                    // book must survive a dropped session).
                }
                ClientEvent::Notice(t) => sess.status = t,
                ClientEvent::Closed(reason) => {
                    sess.status = format!("closed: {reason}");
                    // The session screen is dying: restore the phone
                    // system UI (portrait rotation, hidden keyboard,
                    // system bars) so the home screen renders normally.
                    self.restore_phone_system_ui();
                    if let Some(ts) = self.cur_hist_ts.take() {
                        let (outcome, duration) = match self.cur_connected_at.take() {
                            Some(t0) => (Outcome::Connected, Some(now_secs().saturating_sub(t0))),
                            None => (Outcome::Failed, None),
                        };
                        self.book.finish_history(ts, outcome, duration);
                        let _ = self.book.save();
                    }
                    // Mirror the outcome onto the connect card: the session
                    // screen dies with the session, the home card is what
                    // the user sees next — it must say WHY it failed (on a
                    // phone a silent return to the home screen reads as
                    // «ничего не происходит»). A clean host-side close is
                    // not an error — neutral gray, no guidance.
                    let low = reason.to_lowercase();
                    let failed = [
                        "failed",
                        "offline",
                        "timed out",
                        "timeout",
                        "rejected",
                        "refused",
                        "error",
                    ]
                    .iter()
                    .any(|k| low.contains(k));
                    if failed {
                        self.status_message = friendly_connect_error(&reason);
                        self.status_is_error = true;
                    } else {
                        self.status_message = "Сессия закрыта.".into();
                        self.status_is_error = false;
                    }
                }
            }
        }

        // ---- session hotkeys (F11 fullscreen, Ctrl+Shift+…) ----
        if self.session.is_some() {
            // Android: some ROMs drop the sticky-immersive flags when the
            // window (re)gains focus or a system dialog closes — reassert
            // them periodically while the chrome-less mode is on.
            if let Some(sess) = &mut self.session {
                sess.sysui_tick = sess.sysui_tick.wrapping_add(1);
                #[cfg(target_os = "android")]
                if sess.fullscreen && sess.sysui_tick % 90 == 0 {
                    crate::android_sysui::set_immersive(true);
                }
            }
            // F11 works even while a text field is focused. One toggle
            // for the whole fullscreen UX (same as the ⛶ buttons):
            // chrome-less viewer mode + real OS fullscreen on desktop,
            // immersive bars on Android.
            if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
                if let Some(sess) = &mut self.session {
                    crate::view::set_chromeless(ctx, sess, !sess.fullscreen);
                }
            }
            // Letter shortcuts are ignored while the user is typing.
            if ctx.memory(|m| m.focused().is_none()) {
                let (d, p, c, f, t, s, o) = ctx.input(|i| {
                    let m = &i.modifiers;
                    let cs = m.ctrl && m.shift;
                    (
                        cs && i.key_pressed(egui::Key::D),
                        cs && i.key_pressed(egui::Key::P),
                        cs && i.key_pressed(egui::Key::C),
                        cs && i.key_pressed(egui::Key::F),
                        cs && i.key_pressed(egui::Key::T),
                        cs && i.key_pressed(egui::Key::S),
                        // O = prOcesses (P is pause — the two sit side by
                        // side on the keyboard and in the hint line).
                        cs && i.key_pressed(egui::Key::O),
                    )
                });
                if let Some(sess) = &mut self.session {
                    if p {
                        sess.paused = !sess.paused;
                        let _ = sess.commands.send(Command::Pause(sess.paused));
                    }
                    if c {
                        sess.panel_chat = !sess.panel_chat;
                    }
                    if f {
                        sess.panel_files = !sess.panel_files;
                    }
                    if t {
                        sess.panel_term = !sess.panel_term;
                    }
                    if s {
                        sess.panel_stats = !sess.panel_stats;
                    }
                    if o {
                        sess.panel_procs = !sess.panel_procs;
                    }
                }
                if d {
                    self.disconnect_clicked();
                }
            }
        }

        // Drag & drop → push files to the host.
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            if let Some(path) = f.path {
                if let Some(sess) = &mut self.session {
                    let _ = sess.commands.send(Command::PushFile(path));
                }
            }
        }

        // ---- ONE shared root Ui for everything docked on the main
        // screen — the session screen does the same in view.rs. The
        // Android system-bar insets, the update banner, the Android
        // app bar, the settings/contacts drawers and the home
        // CentralPanel all stack in it and reserve space from each
        // other, exactly like the pre-0.35 `panel.show(ctx)` path.
        //
        // The bug this fixes: when each of them painted through its
        // OWN root Ui, they all shared one background layer where
        // paint order = z-order, and the home CentralPanel — painted
        // LAST, opaque, full viewport — overdraws everything before
        // it. The drawers rendered UNDER the home screen: invisible
        // AND click-inert («меню настроек не открывается», «задать
        // пароль — ничего не происходит», «Контакты» equally dead);
        // the update banner and, on Android, the app bar and the
        // system-bar insets were buried the same way.
        let mut rui = crate::root_ui(ctx);
        crate::android_insets::show_system_bar_insets(ctx, &mut rui);
        crate::update_banner::paint(ctx, &mut rui);

        // ---- Android app bar. Desktop: the egui top bar is GONE — the
        // native window title row (ghost + «OpacusR» + —/□/✕) is the
        // only header now. The old layout showed the ghost and the
        // tools twice (title row + this egui row — the user read the
        // duplicated logo and its black tile as two separate bugs:
        // «верхние строки дублируются» + «чёрное поле»). The drawer
        // buttons and the version moved into the home actions row
        // (home.rs); the session disconnect moved into the session
        // toolbar (view.rs). Android keeps a real app bar: there is
        // no native title row on a phone.
        #[cfg(target_os = "android")]
        {
            egui::Panel::top("opacusr_top").show(&mut rui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    // Brand: the OpacusR ghost (flat tile) instead of a bare
                    // dot. No "OpacusR" wordmark next to it — the window title
                    // already says it, so the top bar stays clean.
                    crate::branding::icon(ui, &self.brand.logo, 22.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Build marker: lets the user (and support) see which
                        // binary actually runs — e.g. after an MSI upgrade
                        // that left an old shortcut or extracted copy around.
                        ui.label(
                            egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                .weak()
                                .small(),
                        );
                        // Android has no window close button (the system
                        // gesture only backgrounds the activity) — give the
                        // process a real, discoverable exit.
                        #[cfg(target_os = "android")]
                        if ui
                            .small_button("⏻ Закрыть")
                            .on_hover_text("Полностью закрыть приложение")
                            .clicked()
                        {
                            std::process::exit(0);
                        }
                        if self.session.is_some() && ui.button("⏹ Отключиться").clicked()
                        {
                            self.disconnect_clicked();
                        }
                        if self.session.is_none() {
                            if tool_button(ui, "👥 Контакты", self.show_contacts)
                                .on_hover_text("Контакты и устройства в сети (AnyDesk-стиль)")
                                .clicked()
                            {
                                self.toggle_drawer(ToolDrawer::Contacts);
                            }
                            if tool_button(ui, "⚙ Настройки", self.show_settings)
                                .on_hover_text("Настройки — боковая панель")
                                .clicked()
                            {
                                self.toggle_drawer(ToolDrawer::Settings);
                            }
                        }
                    });
                });
                ui.add_space(4.0);
            });
        }

        // Docked drawers: settings (TeamViewer «Options») and contacts
        // (AnyDesk panel) — right-edge panels, one open at a time,
        // shown INTO the shared root Ui BEFORE the home CentralPanel so
        // egui reserves their strip and the home content shrinks (paint
        // order within one Ui is also z-order — home must paint LAST,
        // not first). Main-screen only: a viewer session replaces the
        // whole central area and hides the drawers. The history is
        // always on the main screen (it IS the main screen) — no
        // drawer for it.
        if self.session.is_none() {
            // Esc closes the open drawer — unless an inline editor is
            // active, then Esc first cancels it (MAC editor, rename).
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                if self.wol_edit_id.take().is_some() {
                    // The MAC editor closed first.
                } else if self.renaming_id.is_some() {
                    self.renaming_id = None;
                } else {
                    self.close_drawers();
                }
            }
            settings::settings_panel(ctx, &mut rui, self);
            contacts::contacts_panel(&mut rui, self);
        }

        // Incoming-session consent popup: visible on the home screen and
        // while watching a remote desktop (a host-side request must not
        // get lost behind a viewer session).
        host_panel::consent_window(ctx, self);

        // A hidden (tray-mode) window must pop up for the user to
        // answer an incoming-session request.
        #[cfg(any(windows, target_os = "macos"))]
        self.auto_show_for_consent(ctx);

        if self.session.is_some() {
            let session = self.session.as_mut().expect("checked above");
            view::session_ui(ctx, session, &mut self.config);
            // WoL panel: «запомнить MAC» armed a (contact id, mac) pair
            // — the live address book lives here; the outcome lands back
            // in the panel's note line.
            if let Some((id, mac)) = session.wol_save_to.take() {
                let label = self
                    .book
                    .contacts()
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.label.clone())
                    .unwrap_or_else(|| "контакт".into());
                let ok = self.book.set_wol_mac(&id, Some(&mac));
                let _ = self.book.save();
                session.wol_note = Some(if ok {
                    (true, format!("MAC {mac} сохранён в «{label}»"))
                } else {
                    (false, format!("не удалось сохранить MAC в «{label}»"))
                });
            }
            let disconnect = std::mem::take(&mut session.disconnect_requested);
            if disconnect {
                self.disconnect_clicked();
            }
            return;
        }

        self.home_ui(&mut rui);
    }
}

impl App {
    /// The main window: the history list as the primary content, the
    /// compact connect card beside it («сразу окно с историей»). The
    /// old TeamViewer-style home card is gone — host options live in
    /// the settings drawer.
    fn home_ui(&mut self, rui: &mut egui::Ui) {
        home::home_ui(rui, self);
    }
}

/// Top-bar drawer button: the label turns violet while its drawer is
/// open, mirroring the panel state on the button itself. Also used by
/// the home actions row (home.rs) after the desktop top bar merged
/// away.
pub(crate) fn tool_button(ui: &mut egui::Ui, label: &str, open: bool) -> egui::Response {
    let text = if open {
        egui::RichText::new(label).color(theme::ACCENT)
    } else {
        egui::RichText::new(label)
    };
    ui.button(text)
}

/// The viewer device identity (proto v13, strong ACL): a persistent
/// Ed25519 keypair in `<config_root>/opacusr/viewer_identity.key` (raw
/// 32-byte seed, `0600` on unix) — the same directory `agent.toml` lives
/// in, so it follows `OPACUSR_CONFIG_DIR` on Android/embedded setups.
/// Created on first use, cached for the process. The host binds
/// fingerprint ACL rules to it; losing the file means a NEW identity —
/// name rules keep applying, fingerprint rules must be re-added with the
/// new fingerprint (it is logged on the host for every session).
fn load_or_create_device_identity() -> Option<IdentityKeypair> {
    let path = opacusr_agent::config::config_root()
        .join("opacusr")
        .join("viewer_identity.key");
    let seed: [u8; 32] = match std::fs::read(&path) {
        Ok(bytes) if bytes.len() == 32 => {
            let mut s = [0u8; 32];
            s.copy_from_slice(&bytes);
            s
        }
        Ok(bytes) => {
            tracing::warn!(target: "opacusr",
                "{}: expected 32 bytes, got {} — creating a new identity",
                path.display(), bytes.len());
            IdentityKeypair::generate().to_seed()
        }
        Err(_) => IdentityKeypair::generate().to_seed(),
    };
    let kp = IdentityKeypair::from_seed(&seed);
    let write = || -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, kp.to_seed())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    };
    if let Err(e) = write() {
        tracing::warn!(target: "opacusr",
            "viewer identity key not persisted ({}): {e}", path.display());
    }
    tracing::info!(target: "opacusr", "viewer identity fingerprint: {}", kp.fingerprint());
    Some(kp)
}

fn device_identity() -> Option<IdentityKeypair> {
    static CACHED: OnceLock<Option<IdentityKeypair>> = OnceLock::new();
    CACHED.get_or_init(load_or_create_device_identity).clone()
}

/// Human-facing text for a failed viewer attempt, shown on the connect
/// card in gold. The raw `reason` stays on the session screen and in
/// Настройки → Диагностика; here it is followed by the guidance the
/// user actually needs (TeamViewer's «why can't I connect» answer).
/// Since v0.13.2 the reason lists EVERY route it tried — classification
/// keys off what the routes actually SAW: silent timeouts mean the
/// packets never got through (client isolation / firewall / different
/// networks), «offline» means a server WAS reached but the host is not
/// registered there.
fn friendly_connect_error(reason: &str) -> String {
    let mut msg = format!("Подключение не удалось: {reason}");
    let low = reason.to_lowercase();
    if low.contains("timed out") {
        msg.push_str(
            "\n\nПуть(и) не ответили вовремя — пакеты между устройствами не проходят. \
             Если оба устройства в одной Wi-Fi сети, почти наверняка на роутере включена \
             «изоляция клиентов» (AP/Client isolation — типична для гостевых и Mesh-сетей) \
             или брандмауэр Windows молча отбрасывает входящие. Что делать: \
             1) в настройках роутера отключите изоляцию клиентов («доступ между \
             беспроводными клиентами»); 2) разрешите OpacusR в брандмауэре Windows \
             для частных сетей; 3) убедитесь, что оба устройства в ОДНОЙ сети \
             (телефон — по Wi-Fi, а не по мобильному интернету); 4) обходной путь — \
             раздайте точку доступа Wi-Fi с одного устройства и подключите второе \
             к ней: в такой сети изоляции не бывает; 5) через интернет нужен ОДИН \
             общий сигнальный сервер — адрес из карточки «Этот компьютер» впишите \
             в Настройки → Подключение на втором устройстве.",
        );
    } else if low.contains("is offline") || low.contains("all signaling endpoints failed") {
        msg.push_str(
            "\n\nУстройство с таким ID не найдено на сигнальном сервере (при этом сервер \
             ОТВЕТИЛ). Проверьте ID (в поле ID он вводится без пробелов) и убедитесь, \
             что на хосте OpacusR ОТКРЫТ и доступ включён: на компьютере — «Запустить \
             доступ» (или служба агента), на телефоне — карточка «Этот компьютер» \
             на главном экране. Если ID вводился давно (контакт, история) — сверьте \
             его с карточкой «Этот компьютер» на машине-хосте: до 0.14.0 ID менялся \
             при каждом перезапуске агента, теперь он закреплён за устройством \
             навсегда. Если хост точно включён — подождите 5–10 секунд и \
             повторите: beacon-обнаружение обновляет адреса каждые 3 секунды, и \
             подключение по ID пойдёт напрямую, без сервера. Если хост — телефон: \
             он должен быть разблокирован, OpacusR открыт и в одной Wi-Fi сети с ПК. \
             В одной Wi-Fi сети подключайтесь и по адресу компьютера — он показан \
             на машине-хосте в карточке «Этот компьютер» (пример: 192.168.1.5:54000). \
             Через интернет нужен ОДИН общий сигнальный сервер на обоих устройствах: \
             адрес сервера компьютера тоже показан в карточке «Этот компьютер» — \
             впишите его в Настройки → Подключение на втором устройстве.",
        );
    } else if low.contains("screen streaming unavailable") {
        msg.push_str(
            "\n\nХост принял сессию, но не смог начать трансляцию экрана. На телефоне \
             проверьте, что диалог OpacusR (согласие на запись экрана) подтверждён \
             и у приложения не выключено разрешение. На компьютере проверьте, что \
             экран разблокирован и агент работает.",
        );
    } else if low.contains("connect failed") || low.contains("refused") {
        msg.push_str(
            "\n\nКомпьютер не отвечает по адресу ip:порт. Проверьте IP и порт \
             (показаны в карточке «Этот компьютер» на машине-хосте), включите на \
             нём «Прямые LAN-подключения» (Настройки → Хост, затем перезапустите \
             агента) и убедитесь, что оба устройства в одной сети, а порт не \
             закрыт брандмауэром.",
        );
    } else if low.contains("rejected") || low.contains("password") || low.contains("auth") {
        msg.push_str(
            "\n\nПроверьте пароль компьютера (он задаётся на хосте: Настройки → \
             Безопасность) и код 2FA, если хост его требует. После нескольких \
             неудачных попыток хост временно блокирует подключения.",
        );
    } else if low.contains("timeout") || low.contains("timed") {
        msg.push_str(
            "\n\nСервер не ответил вовремя. Проверьте интернет на обоих устройствах \
             и адрес сигнального сервера (Настройки → Подключение).",
        );
    }
    msg
}

/// Add a 1-px contrasting outline around a cursor sprite: transparent
/// pixels adjacent (8-neighborhood) to any opaque pixel turn white with
/// alpha 220. Black pointers stay visible on dark backgrounds, white
/// ones on light ones (the core keeps its own color).
fn outline_rgba(rgba: &[u8], w: usize, h: usize) -> Vec<u8> {
    let opaque = |x: usize, y: usize| x < w && y < h && rgba[(y * w + x) * 4 + 3] > 64;
    let mut out = rgba.to_vec();
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            if rgba[i + 3] > 64 {
                continue; // core pixel: untouched
            }
            let near = opaque(x.wrapping_sub(1), y)
                || opaque(x + 1, y)
                || opaque(x, y.wrapping_sub(1))
                || opaque(x, y + 1)
                || opaque(x.wrapping_sub(1), y.wrapping_sub(1))
                || opaque(x + 1, y.wrapping_sub(1))
                || opaque(x.wrapping_sub(1), y + 1)
                || opaque(x + 1, y + 1);
            if near {
                out[i..i + 4].copy_from_slice(&[255, 255, 255, 220]);
            }
        }
    }
    out
}

/// Dark native window chrome. egui paints only the client area — on
/// Windows the title bar, border and caption text come from DWM and
/// stay light on a stock light-theme system, which read as «белый
/// фон» around the dark UI. Best-effort: the color attributes need
/// Windows 11 (older builds ignore them), the immersive-dark-mode
/// flag covers Windows 10 1809+, and errors are intentionally
/// dropped — a light title bar is better than a crash.
#[cfg(windows)]
fn apply_native_chrome(frame: &eframe::Frame) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = frame.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return;
    };
    // windows-sys 0.61: HWND is *mut c_void; raw-window-handle 0.6
    // still carries it as NonZeroIsize, so a cast is required.
    let hwnd = win.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let colorref = |c: egui::Color32| c.r() as u32 | ((c.g() as u32) << 8) | ((c.b() as u32) << 16);
    let caption = colorref(crate::theme::BG);
    let border = colorref(crate::theme::CARD_STROKE);
    let text = colorref(crate::theme::TEXT);
    let dark: i32 = 1;
    unsafe {
        use windows_sys::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
        };
        // windows-sys 0.61 exports DWMWA_USE_IMMERSIVE_DARK_MODE (the
        // 0.52-era code passed the raw documented value 20 by hand).
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as *const std::ffi::c_void,
            4,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR as u32,
            &caption as *const _ as *const std::ffi::c_void,
            4,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &border as *const _ as *const std::ffi::c_void,
            4,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR as u32,
            &text as *const _ as *const std::ffi::c_void,
            4,
        );
    }
}

/// No native chrome to darken off Windows (macOS colors its title bar
/// from the content background automatically).
#[cfg(not(windows))]
fn apply_native_chrome(_frame: &eframe::Frame) {}

#[cfg(test)]
mod tests {
    use super::outline_rgba;

    #[test]
    fn cursor_outline_wraps_opaque_core_and_keeps_it() {
        let at = |w: usize, x: usize, y: usize| (y * w + x) * 4;
        let put = |rgba: &mut [u8], i: usize, c: [u8; 4]| rgba[i..i + 4].copy_from_slice(&c);

        // 3x3: only the center pixel is opaque (black arrow tip).
        let mut rgba = vec![0u8; 9 * 4];
        put(&mut rgba, at(3, 1, 1), [10, 10, 10, 255]);
        let out = outline_rgba(&rgba, 3, 3);
        // Core untouched.
        assert_eq!(&out[at(3, 1, 1)..at(3, 1, 1) + 4], &[10, 10, 10, 255]);
        // Direct neighbors: white outline, semi-transparent.
        for (x, y) in [(0usize, 1usize), (1, 0), (1, 2), (2, 1)] {
            assert_eq!(&out[at(3, x, y)..at(3, x, y) + 4], &[255, 255, 255, 220]);
        }
        // Diagonal-only-adjacent… corner (0,0) is adjacent to opaque
        // (1,1) diagonally → outlined too.
        assert_eq!(&out[at(3, 0, 0)..at(3, 0, 0) + 4], &[255, 255, 255, 220]);

        // A pixel with NO opaque neighbors stays untouched: paint the
        // core at (0,0) of a 4x4 — (3,3) is far from it.
        let mut rgba = vec![0u8; 16 * 4];
        put(&mut rgba, at(4, 0, 0), [255, 0, 0, 255]);
        let out = outline_rgba(&rgba, 4, 4);
        assert_eq!(&out[at(4, 3, 3)..at(4, 3, 3) + 4], &[0, 0, 0, 0]);
    }
}
