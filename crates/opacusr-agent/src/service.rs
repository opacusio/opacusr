//! The agent service: registers on the signaling server, handles session
//! requests and consent, negotiates WebRTC/relay, and spawns
//! [`SessionHost`]s. Optionally also listens for direct LAN sessions.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use opacusr_capture::ScreenCapture;
use opacusr_input::InputInjector;
use opacusr_proto::message::{self, ByeReason, Message};
use opacusr_proto::signal::PeerPayload;
use opacusr_proto::signal::*;
use opacusr_proto::Platform;
use opacusr_transport::auth::host_handshake;
use opacusr_transport::lockout::{AuthGate, AuthGateConfig};
use opacusr_transport::secure::SecureSession;
use opacusr_transport::signaling::SignalingClient;
use opacusr_transport::tcp::TcpTransport;
use opacusr_transport::turn::TurnCredentialCache;
// WebRTC host transport: not compiled for iOS — the webrtc → webrtc-util
// → nix 0.26 chain references `libc::sockaddr_ctl`, which does not exist
// there (see opacusr-transport/Cargo.toml). iOS hosts answer offers with
// an explicit Reject instead of stalling the viewer.
#[cfg(not(target_os = "ios"))]
use opacusr_transport::turn::TurnCredentials;
#[cfg(not(target_os = "ios"))]
use opacusr_transport::webrtc::{
    new_peer_connection, AnswerPending, IceServerConfig, WebRtcConfig,
};

use crate::config::{AgentConfig, ViewerPolicy};
use crate::session::{CodecChoice, HostEvent, SessionConfig, SessionHost};

/// How long the meeting-code host (`run_meeting`) keeps waiting for the
/// viewer to paste the answer code: the code may travel through a
/// messenger, a voice call or a photo — minutes, not the 15 s an ICE
/// handshake gets once both sides already exchanged descriptions. The
/// poll also aborts early when the peer connection dies.
#[cfg(not(target_os = "ios"))]
const MEETING_CONNECT_WAIT: Duration = Duration::from_secs(10 * 60);

/// Decision about an incoming session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDecision {
    /// Full control (input, files, terminal).
    Full,
    /// Watch only — the host ignores control traffic.
    ViewOnly,
    /// Refuse the connection.
    Reject,
}

/// Consent callback, shareable across all signaling endpoint tasks
/// (fan-out registration calls it from whichever endpoint got the
/// request first).
pub type ConsentFn = dyn Fn(opacusr_proto::PeerId, &str, Platform) -> SessionDecision + Send + Sync;

impl From<crate::config::Permission> for SessionDecision {
    fn from(p: crate::config::Permission) -> Self {
        match p {
            crate::config::Permission::Full => SessionDecision::Full,
            crate::config::Permission::ViewOnly => SessionDecision::ViewOnly,
            crate::config::Permission::Deny => SessionDecision::Reject,
        }
    }
}

/// Policy verdict for a would-be viewer (the `viewers` config key —
/// see [`crate::config::ViewerPolicy`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Admit with the negotiated permission.
    Admit,
    /// Admit but FORCED view-only: the observation policy already has
    /// an active controller, the extra viewer watches.
    ForceViewOnly,
    /// Refuse — the policy limit is exhausted; the string is the
    /// viewer-facing reason (rides `PeerPayload::Reject` on the
    /// signaling path and `SessionReject` after authentication).
    Busy(String),
}

/// Live-session census backing the viewer-count policy. Slots are
/// taken atomically at session spawn (`try_admit`) and released when
/// the session task ends (`CensusSlot` drop guard), so two racing
/// accept paths — fan-out signaling endpoints, LAN, a second request
/// in flight — cannot both squeeze through a limit.
#[derive(Default)]
pub struct SessionCensus {
    counts: std::sync::Mutex<CensusCounts>,
}

#[derive(Default)]
struct CensusCounts {
    total: usize,
    /// Sessions currently holding full control (the observation policy
    /// admits exactly one of them).
    controllers: usize,
}

impl SessionCensus {
    /// The verdict for a new viewer under `policy` against the CURRENT
    /// counts, WITHOUT taking a slot — the early advisory check at
    /// `SessionIncoming` that refuses busy hosts before any transport
    /// negotiation.
    pub fn classify(&self, policy: ViewerPolicy, wants_control: bool) -> Admission {
        let counts = self.counts.lock().unwrap();
        verdict_of(policy, counts.total, counts.controllers, wants_control)
    }

    /// The verdict + slot take, atomically. A non-`Busy` verdict bumps
    /// the counters; the caller must hold the returned slot in the
    /// session task (`CensusSlot`) so the release matches.
    fn try_admit(&self, policy: ViewerPolicy, wants_control: bool) -> Admission {
        let mut counts = self.counts.lock().unwrap();
        let verdict = verdict_of(policy, counts.total, counts.controllers, wants_control);
        match verdict {
            Admission::Busy(_) => {}
            Admission::ForceViewOnly => counts.total += 1,
            Admission::Admit => {
                counts.total += 1;
                if wants_control {
                    counts.controllers += 1;
                }
            }
        }
        verdict
    }

    /// Release a slot taken by [`try_admit`] (the guard's `Drop`).
    /// Saturating — a double-release can never panic a session task.
    fn release(&self, was_control: bool) {
        let mut counts = self.counts.lock().unwrap();
        counts.total = counts.total.saturating_sub(1);
        if was_control {
            counts.controllers = counts.controllers.saturating_sub(1);
        }
    }

    /// `(total, controllers)` — diagnostics and tests.
    pub fn snapshot(&self) -> (usize, usize) {
        let counts = self.counts.lock().unwrap();
        (counts.total, counts.controllers)
    }
}

/// The pure policy verdict — shared by `classify` (snapshot read) and
/// `try_admit` (atomic take) so the two passes cannot drift.
fn verdict_of(
    policy: ViewerPolicy,
    total: usize,
    controllers: usize,
    wants_control: bool,
) -> Admission {
    match policy {
        ViewerPolicy::Single => {
            if total >= 1 {
                Admission::Busy("host is busy — one viewer at a time".into())
            } else {
                Admission::Admit
            }
        }
        ViewerPolicy::Observe(cap) => {
            // The total cap wins over the observer narrowing: a full
            // house refuses everyone, controller or not.
            if let Some(cap) = cap {
                if total >= cap {
                    return Admission::Busy(format!("viewer limit reached ({cap})"));
                }
            }
            if wants_control && controllers >= 1 {
                Admission::ForceViewOnly
            } else {
                Admission::Admit
            }
        }
        ViewerPolicy::Multi(n) => {
            if total >= n {
                Admission::Busy(format!("viewer limit reached ({n})"))
            } else {
                Admission::Admit
            }
        }
    }
}

/// Drop guard holding one census slot for the lifetime of a session
/// task — every exit path (capture failure, transport error, clean
/// bye) releases the slot when the task ends.
struct CensusSlot {
    census: Arc<SessionCensus>,
    was_control: bool,
}

impl Drop for CensusSlot {
    fn drop(&mut self) {
        self.census.release(self.was_control);
    }
}

/// Events surfaced to the UI / CLI.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    Registered {
        id: opacusr_proto::PeerId,
        server: String,
    },
    IncomingRequest {
        from: opacusr_proto::PeerId,
        name: String,
        platform: Platform,
    },
    SessionStarted {
        peer: opacusr_proto::PeerId,
        /// Push host-side commands (file sends) into the live session.
        commands: mpsc::UnboundedSender<crate::session::HostCommand>,
    },
    SessionEnded {
        reason: String,
    },
    Notice(String),
}

pub struct AgentService {
    pub cfg: AgentConfig,
    pub events: mpsc::UnboundedSender<AgentEvent>,
    /// Use the deterministic test source instead of a real screen
    /// (`--demo`, CI).
    pub demo: bool,
    /// Auto-accept incoming sessions (unattended mode). When `false`, a
    /// consent callback is used.
    pub unattended: bool,
    /// This agent's assigned ID, stored by the PRIMARY endpoint loop as
    /// soon as its `Welcome` arrives. Read by the beacon task (the UDP
    /// announcement carries it) and by `spawn_host` (the handshake
    /// `Hello.host_id` tells the viewer whom it reached). `0` = not
    /// registered yet.
    pub my_id: Arc<AtomicU64>,
    /// The live mDNS advertisement, when multicast worked at startup.
    /// The primary endpoint loop calls `set_id` once its ID is known so
    /// viewers can resolve «connect by ID» straight onto this host.
    pub mdns: Option<Arc<crate::discovery::AdvertiseGuard>>,
    /// Live-session census for the viewer-count policy (`viewers`).
    /// Processes that serve ONE host over several services (the CLI's
    /// signaling + LAN pair) share one census Arc, so the policy counts
    /// sessions across both paths.
    pub census: Arc<SessionCensus>,
}

impl AgentService {
    /// Consent callback for attended mode (GUI dialog / CLI prompt).
    /// Returning [`SessionDecision::Reject`] refuses the session.
    ///
    /// Registers on **every** configured signaling endpoint
    /// (`signaling_endpoints()` + the embedded listener when
    /// `signal_listen` is on) simultaneously — one supervised task per
    /// endpoint, reconnecting independently with backoff. Each endpoint
    /// assigns its own ID; the loss of one endpoint never takes the
    /// others down.
    pub async fn run(
        self,
        consent: impl Fn(opacusr_proto::PeerId, &str, Platform) -> SessionDecision
            + Send
            + Sync
            + 'static,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        if let Some(warning) = opacusr_capture::wayland_startup_warning() {
            let _ = self.events.send(AgentEvent::Notice(warning));
        }
        // One auth gate for the whole signaling path: every endpoint and
        // every session it accepts shares the failure budget (see
        // crate::service docs).
        let gate = self.auth_gate();

        // Zero-infra mode: serve the registry + relay in-process and
        // register on the local endpoint like on any other one.
        let mut endpoints = self.cfg.signaling_endpoints();
        if self.cfg.signal_listen {
            match self.spawn_embedded_signaling().await {
                Ok(()) => {
                    let url = self.cfg.embedded_signal_url();
                    if !endpoints.iter().any(|u| u == &url) {
                        endpoints.push(url);
                    }
                }
                Err(e) => {
                    let _ = self.events.send(AgentEvent::Notice(format!(
                        "embedded signaling unavailable: {e}"
                    )));
                }
            }
        }

        // LAN discovery, two channels (both best-effort):
        // * mDNS — fine-grained, but multicast (blocked by some Wi-Fi
        //   APs and by Windows Firewall for unknown executables);
        // * UDP subnet broadcast beacon — survives both. Carries the
        //   assigned ID as soon as the primary endpoint mints it, so
        //   «connect by ID» resolves on plain LAN without any server
        //   URL typed anywhere.
        let my_id = Arc::new(AtomicU64::new(0));
        if self.cfg.beacon_advertise {
            let signal_port = if self.cfg.signal_listen {
                self.cfg.signal_listen_port
            } else {
                0
            };
            crate::beacon::spawn(
                my_id.clone(),
                self.cfg.name.clone(),
                signal_port,
                self.cfg.allow_lan.then_some(self.cfg.lan_port),
                shutdown.clone(),
            );
        }
        let mdns = if self.cfg.mdns_advertise {
            crate::discovery::advertise(
                &self.cfg.name,
                self.cfg.signal_listen_port,
                self.cfg.allow_lan.then_some(self.cfg.lan_port),
                None,
            )
            .map(Arc::new)
        } else {
            None
        };

        let consent: Arc<ConsentFn> = Arc::new(consent);
        let mut set = tokio::task::JoinSet::new();
        for (idx, url) in endpoints.into_iter().enumerate() {
            let svc = AgentService {
                cfg: self.cfg.clone(),
                events: self.events.clone(),
                demo: self.demo,
                unattended: self.unattended,
                my_id: my_id.clone(),
                mdns: mdns.clone(),
                census: self.census.clone(),
            };
            let consent = consent.clone();
            let gate = gate.clone();
            let shutdown = shutdown.clone();
            // Only the primary endpoint (server_url, first in the list)
            // feeds the persisted «your ID»: fan-out endpoints mint
            // their own IDs and the primary one is the address viewers
            // resolve first.
            let primary = idx == 0;
            set.spawn(async move {
                svc.endpoint_loop(url, primary, consent, gate, shutdown)
                    .await
            });
        }

        // Tasks end only on shutdown (they retry errors internally), so
        // an `Ok` here means the agent is shutting down. Everything else
        // is a dead task; fail only when *all* endpoints are dead.
        let mut last_err = None;
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(e)) => last_err = Some(e),
                Err(e) => last_err = Some(anyhow::anyhow!("endpoint task failed: {e}")),
            }
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Supervised loop for one signaling endpoint: connect → register →
    /// serve, reconnecting with capped backoff until shutdown. A flapping
    /// endpoint never takes the other endpoints down.
    async fn endpoint_loop(
        &self,
        url: String,
        primary: bool,
        consent: Arc<ConsentFn>,
        gate: Arc<AuthGate>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        // Time-limited TURN credentials per endpoint, cached across
        // sessions for that endpoint's TTL (no-op when turn_api is off).
        let turn = if self.cfg.turn_api {
            TurnCredentialCache::from_server_url(&url)
        } else {
            TurnCredentialCache::disabled()
        };
        let mut backoff = std::time::Duration::from_secs(1);
        loop {
            let started = std::time::Instant::now();
            match self
                .serve_once(&url, primary, consent.as_ref(), &mut shutdown, &gate, &turn)
                .await
            {
                Ok(()) => return Ok(()), // graceful shutdown
                Err(e) => {
                    // A registration that lived for a while proves the
                    // endpoint works — the next drop must retry
                    // promptly again (the old ever-growing backoff left
                    // a machine offline for up to 30 s after ANY flap).
                    if started.elapsed() >= std::time::Duration::from_secs(60) {
                        backoff = std::time::Duration::from_secs(1);
                    }
                    // Displaced by a newer registration of the same
                    // machine (duplicate agent process): do not fight
                    // for the id in a reconnect ping-pong — back off
                    // hard and let the newer process own the id.
                    if e.to_string().contains("taken over") {
                        backoff = backoff.max(std::time::Duration::from_secs(60));
                    }
                    let wait = jittered(backoff);
                    let _ = self.events.send(AgentEvent::Notice(format!(
                        "{url}: connection lost: {e}; retrying in {}s",
                        wait.as_secs()
                    )));
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = shutdown.changed() => return Ok(()),
                    }
                    backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
                }
            }
        }
    }

    /// Serve the signaling registry + TCP relay inside this process
    /// (zero-infra mode, `signal_listen`): the same machinery as the
    /// standalone `opacusr-server`, sharing its env knobs
    /// (`OPACUSR_RATE_MAX`, `OPACUSR_MAX_PEERS`, `OPACUSR_TURN_SECRET`, …).
    /// Expose it behind a free tunnel or a mesh VPN — docs/serverless.md.
    async fn spawn_embedded_signaling(&self) -> anyhow::Result<()> {
        use opacusr_server::{AppState, Limits, TurnConfig};
        let http_addr: std::net::SocketAddr =
            format!("0.0.0.0:{}", self.cfg.signal_listen_port).parse()?;
        let relay_port = self
            .cfg
            .signal_listen_port
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("relay port overflow"))?;
        let relay_addr: std::net::SocketAddr = format!("0.0.0.0:{relay_port}").parse()?;
        // The bind is retried with a short backoff: after a fast session
        // switch the supervisor kills the previous child (TerminateProcess
        // is asynchronous) and spawns the new one immediately — the old
        // process can still own the ports for a moment. Without retries
        // the new child lost the embedded listener FOREVER and then
        // registered on a dead loopback endpoint: the machine went
        // silently offline despite the healthy service.
        const BIND_ATTEMPTS: u32 = 8;
        const BIND_BACKOFF: std::time::Duration = std::time::Duration::from_millis(750);
        let mut http = None;
        let mut relay = None;
        for attempt in 1..=BIND_ATTEMPTS {
            match (
                tokio::net::TcpListener::bind(http_addr).await,
                tokio::net::TcpListener::bind(relay_addr).await,
            ) {
                (Ok(h), Ok(r)) => {
                    http = Some(h);
                    relay = Some(r);
                    if attempt > 1 {
                        tracing::info!(target: "opacusr", "embedded signaling bound on attempt {attempt}");
                    }
                    break;
                }
                (h, r) => {
                    // Do not leak the half that did bind.
                    drop(h);
                    drop(r);
                    if attempt == BIND_ATTEMPTS {
                        let _ = self.events.send(AgentEvent::Notice(format!(
                            "embedded signaling bind to {} failed after {BIND_ATTEMPTS} attempts (port busy?)",
                            http_addr
                        )));
                        anyhow::bail!("embedded signaling bind: ports busy");
                    }
                    tokio::time::sleep(BIND_BACKOFF).await;
                }
            }
        }
        let http = http.expect("loop exits with both sockets bound");
        let relay = relay.expect("loop exits with both sockets bound");
        let state = Arc::new(
            AppState::with_options(relay_port, Limits::from_env(), TurnConfig::from_env())
                // The admin dashboard's snapshot guard (M3): the same env
                // the standalone server takes. Unset = open, like /metrics.
                .with_admin_token(
                    std::env::var("OPACUSR_ADMIN_TOKEN")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                ),
        );
        // Built-in wss:// for the embedded listener (M3 TLS): the same
        // env pair the standalone server takes. ACME stays out of the
        // agent on purpose (the issuance lives in opacusr-server).
        let mut tls_listener = None;
        let mut http = Some(http);
        if let (Some(cert), Some(key)) = (
            std::env::var("OPACUSR_TLS_CERT").ok(),
            std::env::var("OPACUSR_TLS_KEY").ok(),
        ) {
            if !cert.trim().is_empty() && !key.trim().is_empty() {
                match opacusr_server::tls::TlsHandle::from_pem_files(
                    std::path::Path::new(cert.trim()),
                    std::path::Path::new(key.trim()),
                ) {
                    Ok(handle) => {
                        tls_listener = Some(opacusr_server::tls::TlsListener::new(
                            http.take().expect("embedded TLS owns the listener"),
                            handle,
                        ));
                        let _ = self.events.send(AgentEvent::Notice(
                            "embedded signaling serves TLS (wss://) from OPACUSR_TLS_CERT/OPACUSR_TLS_KEY".into(),
                        ));
                    }
                    Err(e) => {
                        let _ = self.events.send(AgentEvent::Notice(format!(
                            "OPACUSR_TLS_CERT/OPACUSR_TLS_KEY rejected ({e}); embedded signaling stays plain"
                        )));
                    }
                }
            }
        }
        let http = http.take().expect("plain mode keeps the listener");
        tokio::spawn(async move {
            let serve_result = if let Some(tls) = tls_listener {
                opacusr_server::serve_tls(relay, state, tls).await
            } else {
                opacusr_server::serve(http, relay, state).await
            };
            if let Err(e) = serve_result {
                tracing::warn!(target: "opacusr", "embedded signaling stopped: {e}");
            }
        });
        let _ = self.events.send(AgentEvent::Notice(format!(
            "embedded signaling on 0.0.0.0:{} (relay on {}); expose it via a tunnel and list the tunnel URL in `signaling_urls`",
            self.cfg.signal_listen_port, relay_port
        )));
        Ok(())
    }

    async fn serve_once(
        &self,
        url: &str,
        primary: bool,
        consent: &ConsentFn,
        shutdown: &mut tokio::sync::watch::Receiver<bool>,
        gate: &Arc<AuthGate>,
        turn: &TurnCredentialCache,
    ) -> anyhow::Result<()> {
        let proxy = proxy_for_endpoint(&self.cfg.proxy, url)?;
        let mut sig = SignalingClient::connect_via(url, proxy.as_ref()).await?;
        // Stable peer ID: request the persisted assignment, falling back
        // to the value derived from the machine fingerprint. The server
        // re-issues the same id to the same fingerprint even while a
        // dead socket of ours still holds it (takeover), so the ID
        // survives reconnects, restarts and server restarts — saved
        // contacts stop breaking with «peer … is offline».
        let fp = crate::config::AgentConfig::machine_fingerprint();
        let requested_id = crate::config::AgentConfig::disk_last_peer_id()
            .or_else(|| Some(crate::config::AgentConfig::stable_id_for(&fp)));
        sig.send(&SignalMessage::Register(Register {
            platform: opacusr_proto::Platform::current(),
            display_name: self.cfg.name.clone(),
            is_agent: true,
            unattended: self.unattended,
            requested_id,
            key_fp: Some(fp),
        }))
        .await?;

        let my_id = match sig.recv().await? {
            SignalMessage::Welcome(w) => {
                // Remember the assigned ID so every GUI on this machine
                // (and the CLI) can display it even when THIS process is
                // the service child — the GUI never hosts its own agent
                // while the service runs, so otherwise it would never
                // learn the ID (the «регистрация на сервере…» report).
                if primary {
                    // Merge-only disk update: a full load-modify-save from
                    // this process' start-of-run snapshot used to roll
                    // back settings the user changed in the GUI meanwhile
                    // (password included). set_last_peer_id re-reads the
                    // file and touches that one field.
                    crate::config::AgentConfig::set_last_peer_id(w.id);
                    // Publish to the discovery channels: the UDP beacon
                    // starts carrying the ID and the mDNS TXT gains the
                    // `id` record — viewers can now resolve «connect by
                    // ID» straight onto this host's endpoints.
                    self.my_id.store(w.id, Ordering::Relaxed);
                    if let Some(mdns) = &self.mdns {
                        mdns.set_id(w.id);
                    }
                }
                let _ = self.events.send(AgentEvent::Registered {
                    id: w.id,
                    server: url.to_string(),
                });
                w.id
            }
            SignalMessage::Error { message } => anyhow::bail!("server error: {message}"),
            other => anyhow::bail!("unexpected server reply: {other:?}"),
        };
        let _ = my_id;

        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(10));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Per-peer permission decisions, keyed by PeerId (filled on consent).
        // TTL-bounded: a stale "Accept" must not authorize a transport
        // opened much later by the same viewer id.
        let mut decisions: std::collections::HashMap<
            opacusr_proto::PeerId,
            (SessionDecision, std::time::Instant),
        > = std::collections::HashMap::new();

        // Zombie-socket watchdog. The heartbeat + WS ping keep inbound
        // Pongs flowing on a healthy connection (server auto-pongs); if
        // nothing arrives for IDLE_LIMIT_SECS the path is dead — e.g. a
        // NAT mapping was replaced or the server restarted — and this
        // endpoint must reconnect NOW instead of advertising an id the
        // server already pruned (viewers saw «peer … is offline» for
        // minutes while this process still showed the id as active).
        const IDLE_POLL: std::time::Duration = std::time::Duration::from_secs(10);
        const IDLE_LIMIT_SECS: u64 = 75;

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    let _ = sig.close().await;
                    return Ok(());
                }
                _ = tokio::time::sleep(IDLE_POLL) => {
                    if let Some(idle) = sig.last_frame_secs_ago() {
                        if idle >= IDLE_LIMIT_SECS {
                            anyhow::bail!(
                                "no inbound traffic for {idle}s — reconnecting (dead signaling socket?)"
                            );
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    // Errors MUST propagate: a swallowed send error used
                    // to keep this endpoint loop running for minutes on a
                    // socket the server had already discarded.
                    sig.send(&SignalMessage::Heartbeat).await?;
                    // WS-level ping: the server auto-pongs, so inbound
                    // frames prove the path even without protocol traffic.
                    sig.send_ping().await?;
                }
                msg = sig.recv() => {
                    let msg = msg?;
                    match msg {
                        SignalMessage::SessionIncoming(incoming) => {
                            // Permission policy: ACL (+ default) applies in
                            // unattended mode; a human decides in attended
                            // mode. "Deny" always refuses.
                            let mut decision = if self.unattended {
                                SessionDecision::from(self.cfg.permission_for(&incoming.display_name))
                            } else if !self.cfg.is_unattended() {
                                let _ = self.events.send(AgentEvent::IncomingRequest {
                                    from: incoming.from,
                                    name: incoming.display_name.clone(),
                                    platform: incoming.platform,
                                });
                                consent(incoming.from, &incoming.display_name, incoming.platform)
                            } else {
                                // Password configured but running attended
                                // (LAN fallback) — still ask, default allow.
                                let _ = self.events.send(AgentEvent::IncomingRequest {
                                    from: incoming.from,
                                    name: incoming.display_name.clone(),
                                    platform: incoming.platform,
                                });
                                consent(incoming.from, &incoming.display_name, incoming.platform)
                            };
                            // Viewer-count policy (`viewers`): the EARLY
                            // advisory pass — refuse busy hosts before any
                            // transport negotiation and narrow extra viewers
                            // to view-only under the observation policy. The
                            // census can still move before the transport
                            // spawns (fan-out races), so the authoritative
                            // verdict runs again in `spawn_host`.
                            let reject_reason = if decision == SessionDecision::Reject {
                                let _ = self.events.send(AgentEvent::Notice(format!(
                                    "session from {} denied by policy",
                                    incoming.display_name
                                )));
                                Some("declined by the host".to_string())
                            } else {
                                let policy = ViewerPolicy::parse(&self.cfg.viewers);
                                match self
                                    .census
                                    .classify(policy, decision == SessionDecision::Full)
                                {
                                    Admission::Busy(reason) => {
                                        let _ = self.events.send(AgentEvent::Notice(format!(
                                            "session from {} refused: {reason}",
                                            incoming.display_name
                                        )));
                                        Some(reason)
                                    }
                                    Admission::ForceViewOnly => {
                                        let _ = self.events.send(AgentEvent::Notice(format!(
                                            "viewers policy: {} admitted as a view-only observer",
                                            incoming.display_name
                                        )));
                                        decision = SessionDecision::ViewOnly;
                                        None
                                    }
                                    Admission::Admit => None,
                                }
                            };
                            let payload = match &reject_reason {
                                Some(reason) => PeerPayload::Reject { reason: reason.clone() },
                                None => PeerPayload::Accept,
                            };
                            if reject_reason.is_none() {
                                decisions.insert(incoming.from, (decision, std::time::Instant::now()));
                            }
                            sig.send(&SignalMessage::PeerSend(PeerSend { to: incoming.from, payload }))
                                .await?;
                        }
                        SignalMessage::PeerRecv(PeerRecv { from, payload }) => {
                            match payload {
                                PeerPayload::SdpOffer { sdp } => {
                                    // Only peers that went through
                                    // SessionIncoming → Accept may start a
                                    // transport. The old default (Full) let
                                    // any password-knowing viewer bypass the
                                    // consent dialog / ACL by sending a raw
                                    // SdpOffer straight after registration.
                                    let decision = decisions
                                        .get(&from)
                                        .copied()
                                        .filter(|(_, at)| {
                                            at.elapsed() < std::time::Duration::from_secs(120)
                                        })
                                        .map(|(d, _)| d);
                                    match decision {
                                        // iOS ships without the WebRTC host
                                        // transport (nix 0.26 is macOS-only in
                                        // its socket layer); an iOS host
                                        // answers a raw offer with an explicit
                                        // Reject instead of stalling the viewer.
                                        #[cfg(not(target_os = "ios"))]
                                        Some(d) => {
                                            let view_only = d == SessionDecision::ViewOnly;
                                            self.start_webrtc_session(
                                                &mut sig,
                                                from,
                                                &sdp,
                                                view_only,
                                                gate,
                                                turn,
                                            )
                                            .await?;
                                        }
                                        #[cfg(target_os = "ios")]
                                        Some(_) => {
                                            let _ = self.events.send(AgentEvent::Notice(
                                                "session transport unavailable: WebRTC host is not built for iOS".into(),
                                            ));
                                            let _ = sig
                                                .send(&SignalMessage::PeerSend(PeerSend {
                                                    to: from,
                                                    payload: PeerPayload::Reject {
                                                        reason: "host transport unavailable on this platform".into(),
                                                    },
                                                }))
                                                .await;
                                        }
                                        None => {
                                            let _ = self.events.send(AgentEvent::Notice(
                                                format!("session from {from} refused: no accepted request"),
                                            ));
                                            let _ = sig
                                                .send(&SignalMessage::PeerSend(PeerSend {
                                                    to: from,
                                                    payload: PeerPayload::Reject {
                                                        reason: "session not negotiated (send a request first)".into(),
                                                    },
                                                }))
                                                .await;
                                        }
                                    }
                                }
                                PeerPayload::RelayUse { ticket, port, host } => {
                                    let decision = decisions
                                        .get(&from)
                                        .copied()
                                        .filter(|(_, at)| {
                                            at.elapsed() < std::time::Duration::from_secs(120)
                                        })
                                        .map(|(d, _)| d);
                                    match decision {
                                        Some(d) => {
                                            let view_only = d == SessionDecision::ViewOnly;
                                            self.start_relay_session(
                                                &mut sig,
                                                url,
                                                from,
                                                ticket,
                                                port,
                                                host,
                                                view_only,
                                                gate,
                                            )
                                            .await?;
                                        }
                                        None => {
                                            let _ = self.events.send(AgentEvent::Notice(
                                                format!("relay use from {from} refused: no accepted request"),
                                            ));
                                            let _ = sig
                                                .send(&SignalMessage::PeerSend(PeerSend {
                                                    to: from,
                                                    payload: PeerPayload::Reject {
                                                        reason: "session not negotiated (send a request first)".into(),
                                                    },
                                                }))
                                                .await;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        SignalMessage::PeerGone(g) => {
                            let _ = self.events.send(AgentEvent::Notice(format!("peer {} went offline", g.peer)));
                        }
                        SignalMessage::Error { message } => {
                            if message.contains("taken over") {
                                // Our id was grabbed by a newer registration
                                // of the same machine (a duplicate agent
                                // process). Bail so endpoint_loop backs off
                                // hard instead of stealing the id back in
                                // an endless ping-pong.
                                anyhow::bail!("{message}");
                            }
                            let _ = self.events.send(AgentEvent::Notice(format!("server: {message}")));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// One auth gate per accept path: failed proofs are shared across all
    /// sessions of that path, so rotating peer IDs / display names do not
    /// reset the brute-force budget.
    fn auth_gate(&self) -> Arc<AuthGate> {
        Arc::new(AuthGate::new(AuthGateConfig {
            max_attempts: self.cfg.auth_max_attempts,
            window: Duration::from_secs(self.cfg.auth_window_secs),
            lockout: Duration::from_secs(self.cfg.auth_lockout_secs),
            max_lockout: Duration::from_secs(15 * 60),
        }))
    }

    /// ICE configuration: the configured STUN entries plus, when minted
    /// credentials are available, the server's coturn URIs as a TURN
    /// entry (media can relay when direct paths fail). WebRTC-only —
    /// not built for iOS.
    #[cfg(not(target_os = "ios"))]
    fn webrtc_config(&self, turn: Option<&TurnCredentials>) -> WebRtcConfig {
        let mut ice = Vec::new();
        for url in &self.cfg.ice_urls {
            // Plain STUN URLs only — the TURN entry (if any) comes from
            // the server's `GET /turn` below, with matching credentials.
            if let Some(rest) = url.strip_prefix("stun:") {
                ice.push(IceServerConfig::stun(&[&format!("stun:{rest}")]));
            } else {
                ice.push(IceServerConfig::stun(&[url.as_str()]));
            }
        }
        if let Some(t) = turn {
            let uris: Vec<&str> = t.uris.iter().map(String::as_str).collect();
            ice.push(IceServerConfig::turn(&uris, &t.username, &t.password));
        }
        WebRtcConfig { ice_servers: ice }
    }

    /// Minted TURN credentials for the current signaling path, or `None`
    /// (degrade to STUN-only) when disabled, cooling down or unreachable.
    /// WebRTC-only — not built for iOS.
    #[cfg(not(target_os = "ios"))]
    async fn turn_credentials(&self, turn: &TurnCredentialCache) -> Option<TurnCredentials> {
        if !turn.enabled() {
            return None;
        }
        let fetch = tokio::task::spawn_blocking({
            let turn = turn.clone();
            move || turn.get()
        });
        match tokio::time::timeout(Duration::from_secs(8), fetch).await {
            Ok(Ok(creds)) => creds,
            Ok(Err(e)) => {
                tracing::warn!(target: "opacusr", "TURN fetch task failed: {e}");
                None
            }
            Err(_) => {
                tracing::warn!(target: "opacusr", "TURN credential fetch timed out; STUN-only");
                None
            }
        }
    }

    /// Accept a viewer's WebRTC offer and spawn the encrypted host
    /// session over the resulting data channels. Not built for iOS —
    /// the `SdpOffer` arm answers with an explicit `Reject` there.
    #[cfg(not(target_os = "ios"))]
    async fn start_webrtc_session(
        &self,
        sig: &mut SignalingClient,
        peer: opacusr_proto::PeerId,
        offer_sdp: &str,
        view_only: bool,
        gate: &Arc<AuthGate>,
        turn: &TurnCredentialCache,
    ) -> anyhow::Result<()> {
        let turn_creds = self.turn_credentials(turn).await;
        let pc = new_peer_connection(&self.webrtc_config(turn_creds.as_ref())).await?;
        let mut pending = AnswerPending::new(pc);
        let answer = pending.accept_offer(offer_sdp).await?;
        sig.send(&SignalMessage::PeerSend(PeerSend {
            to: peer,
            payload: PeerPayload::SdpAnswer { sdp: answer },
        }))
        .await?;
        let transport = pending.finish().await?;
        self.spawn_host(
            SecureSession::new(Box::new(transport), None),
            peer,
            view_only,
            gate,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // the v14 relay choreography state + the session identity
    async fn start_relay_session(
        &self,
        sig: &mut SignalingClient,
        url: &str,
        peer: opacusr_proto::PeerId,
        ticket: [u8; 16],
        port: u16,
        host: String,
        view_only: bool,
        gate: &Arc<AuthGate>,
    ) -> anyhow::Result<()> {
        // The zero ticket is the viewer's «please allocate» request:
        // the HOST allocates on its own node (a relay ticket is only
        // valid on the node that minted it) and echoes the minted
        // ticket back in a fresh RelayUse — the viewer dials the
        // advertised host, so a multi-node deployment pairs the peers
        // on the host's node even when the viewer signaled elsewhere.
        let (ticket, port, host) = if ticket == [0u8; 16] && port == 0 && host.is_empty() {
            sig.send(&SignalMessage::RelayAlloc(
                opacusr_proto::signal::RelayAlloc,
            ))
            .await?;
            let relay_ticket = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    match sig.recv().await? {
                        SignalMessage::RelayTicket(t) => return Ok(t),
                        SignalMessage::Error { message } => {
                            return Err(anyhow::anyhow!("relay ticket refused: {message}"))
                        }
                        _ => continue,
                    }
                }
            })
            .await
            .map_err(|_| anyhow::anyhow!("relay ticket timed out"))??;
            // Echo the minted ticket back so the viewer can dial the
            // same relay.
            sig.send(&SignalMessage::PeerSend(PeerSend {
                to: peer,
                payload: PeerPayload::RelayUse {
                    ticket: relay_ticket.ticket,
                    port: relay_ticket.port,
                    host: relay_ticket.host.clone(),
                },
            }))
            .await?;
            (relay_ticket.ticket, relay_ticket.port, relay_ticket.host)
        } else {
            // A pre-negotiated RelayUse carrying a real ticket (the
            // audited direct path): use it as-is.
            (ticket, port, host)
        };
        // Connect to the relay endpoint: the advertised host when the
        // node provides one, else the host of THIS signaling endpoint
        // (fan-out: every endpoint carries its own relay).
        let host = if host.is_empty() {
            relay_host_of(url)?
        } else {
            host
        };
        let proxy = proxy_for_endpoint(&self.cfg.proxy, url)?;
        let relay = opacusr_transport::relay::RelayTransport::connect_via(
            &format!("{host}:{port}"),
            ticket,
            opacusr_transport::relay::RelayRole::Host,
            proxy.as_ref(),
        )
        .await?;
        self.spawn_host(
            SecureSession::new(Box::new(relay), None),
            peer,
            view_only,
            gate,
        );
        Ok(())
    }

    fn spawn_host(
        &self,
        session: SecureSession,
        peer: opacusr_proto::PeerId,
        view_only: bool,
        gate: &Arc<AuthGate>,
    ) {
        // Viewer-count policy (`viewers`): the AUTHORITATIVE verdict —
        // the census slot is taken atomically here, covering every
        // accept path (signaling WebRTC/relay, LAN, meeting codes) and
        // closing the races the early SessionIncoming check cannot (the
        // census may move between the two passes). A refused viewer is
        // still authenticated first — only a proven viewer learns the
        // host is busy, and wrong passwords keep feeding the lockout
        // gate — then told the reason via SessionReject.
        let policy = ViewerPolicy::parse(&self.cfg.viewers);
        let wants_control = !view_only;
        let mut view_only = view_only;
        let slot = match self.census.try_admit(policy, wants_control) {
            Admission::Admit => Some(CensusSlot {
                census: self.census.clone(),
                was_control: wants_control,
            }),
            Admission::ForceViewOnly => {
                let _ = self.events.send(AgentEvent::Notice(format!(
                    "viewers policy: viewer {peer} admitted as a view-only observer"
                )));
                view_only = true;
                Some(CensusSlot {
                    census: self.census.clone(),
                    was_control: false,
                })
            }
            Admission::Busy(reason) => {
                let _ = self.events.send(AgentEvent::Notice(format!(
                    "session from {peer} refused: {reason}"
                )));
                self.reject_after_handshake(session, reason, gate);
                return;
            }
        };

        // Event pump: HostEvent → AgentEvent for the UI.
        let (tx, rx) = mpsc::unbounded_channel();
        let events = self.events.clone();
        tokio::spawn(async move {
            let mut rx = rx;
            while let Some(ev) = rx.recv().await {
                let _ = events.send(match ev {
                    HostEvent::Started { viewer, .. } => {
                        AgentEvent::Notice(format!("session started with {viewer}"))
                    }
                    HostEvent::Ended { reason } => AgentEvent::SessionEnded { reason },
                    HostEvent::Chat(text) => AgentEvent::Notice(format!("chat: {text}")),
                    HostEvent::Ft(f) => AgentEvent::Notice(format!("file transfer: {f:?}")),
                    HostEvent::Notice(s) => AgentEvent::Notice(s),
                });
            }
        });

        // Per-session resources.
        let cfg = SessionConfig {
            // `None` (nothing configured) rejects handshakes outright —
            // an empty password must never become the session secret.
            password: self.cfg.effective_password(),
            display_name: self.cfg.name.clone(),
            // The handshake `Hello.host_id` — the viewer verifies it
            // dialed the right machine on direct-LAN attempts and
            // remembers `ID → ip:port` for reconnects. `None` until the
            // primary endpoint has minted one (session requests can
            // only arrive after registration, so this is always set by
            // the time a session starts — keep the guard anyway).
            host_id: {
                let id = self.my_id.load(Ordering::Relaxed);
                (id != 0).then_some(id)
            },
            fps: self.cfg.fps,
            jpeg_quality: self.cfg.jpeg_quality,
            scale_percent: self.cfg.scale_percent,
            download_dir: self.cfg.download_dir.clone(),
            auto_accept_files: self.cfg.auto_accept_files,
            codec: CodecChoice::parse(&self.cfg.codec),
            view_only,
            clipboard_sync: self.cfg.clipboard_sync,
            adaptive_quality: self.cfg.adaptive_quality,
            incremental_encode: self.cfg.incremental_encode,
            region_max_percent: self.cfg.region_max_percent,
            audio: self.cfg.audio,
            audio_device: self.cfg.audio_device.clone(),
            lock_input: self.cfg.lock_input,
            privacy_mode: self.cfg.privacy_mode,
            totp_secret: self.cfg.totp_secret.clone(),
            default_permission: self.cfg.default_permission.clone(),
            acl_rules: self.cfg.acl_rules.clone(),
            record: self.cfg.record,
            record_dir: self.cfg.record_dir.clone(),
            print_redirect: self.cfg.print_redirect,
            print_spool_dir: self.cfg.print_spool_dir.clone(),
            tunnel: crate::tunnel::TunnelPolicy::parse(&self.cfg.tunnel),
            auth_gate: Some(gate.clone()),
        };
        // Per-session command channel: the UI pushes HostCommands (file
        // sends) into the live session through it.
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let _ = self.events.send(AgentEvent::SessionStarted {
            peer,
            commands: cmd_tx,
        });
        let host = SessionHost {
            cfg,
            events: tx,
            commands: cmd_rx,
        };
        let demo = self.demo;
        let capture_backend = self.cfg.capture.clone();
        let spawn_events = self.events.clone();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let privacy_pref = crate::config::PrivacyDisplayPref::parse(&self.cfg.privacy_display);
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = &self.cfg.privacy_display;
        tokio::spawn(async move {
            // The census slot lives exactly as long as this task — the
            // guard releases it on EVERY exit path below (capture
            // failure returns early, the rest end after host.run).
            let _slot = slot;
            // Privacy mode v2 (Linux/X11): prefer a dedicated Xvfb virtual
            // display — the viewer sees and controls a SEPARATE desktop
            // while the physical screens keep showing the user's own.
            // Blanking (v1) becomes the fallback: when the virtual display
            // takes the session, the physical screens stay live and the
            // DisplayBlank guard inside session::run is not engaged.
            #[cfg(target_os = "linux")]
            let mut virtual_display: Option<
                opacusr_capture::virtual_display::VirtualDisplay,
            > = if !demo
                && host.cfg.privacy_mode
                && privacy_pref != crate::config::PrivacyDisplayPref::Off
            {
                let (w, h) = match privacy_pref {
                    crate::config::PrivacyDisplayPref::Xvfb(w, h) => (w, h),
                    _ => crate::config::PRIVACY_DISPLAY_DEFAULT_SIZE,
                };
                match opacusr_capture::virtual_display::VirtualDisplay::spawn(w, h) {
                    Ok(vd) => {
                        let _ = spawn_events.send(AgentEvent::Notice(format!(
                            "privacy mode: session runs on virtual display {} ({}x{}, Xvfb) — physical screens stay live",
                            vd.display(), vd.width(), vd.height()
                        )));
                        Some(vd)
                    }
                    Err(e) => {
                        let _ = spawn_events.send(AgentEvent::Notice(format!(
                            "privacy: virtual display unavailable ({e}); physical displays will be blanked instead"
                        )));
                        None
                    }
                }
            } else {
                None
            };
            // Capture on the virtual display (privacy v2). Any failure here
            // degrades to the default capture + v1 blanking.
            #[cfg(target_os = "linux")]
            let privacy_capture: Option<Box<dyn ScreenCapture>> = match virtual_display.as_ref() {
                Some(vd) => {
                    match opacusr_capture::x11::X11Capture::connect_to(Some(vd.display())) {
                        Ok(c) => Some(Box::new(c)),
                        Err(e) => {
                            let _ = spawn_events.send(AgentEvent::Notice(format!(
                                    "privacy: capture on virtual display {} failed ({e}); falling back to display blanking",
                                    vd.display()
                                )));
                            virtual_display = None;
                            None
                        }
                    }
                }
                None => None,
            };
            // Privacy mode v2 (Windows): prefer the opacusr IddCx virtual
            // display — the session runs on the virtual monitor the
            // opacusr driver reports, the physical screens stay live.
            // Blanking (v1) stays the fallback when the driver is not
            // installed / the monitor is not attached. privacy_display =
            // off forces v1 here too.
            #[cfg(target_os = "windows")]
            let privacy_capture: Option<Box<dyn ScreenCapture>> = if !demo
                && host.cfg.privacy_mode
                && privacy_pref != crate::config::PrivacyDisplayPref::Off
            {
                match opacusr_capture::virtual_monitor::virtual_monitor_capture() {
                    Ok(c) => {
                        let _ = spawn_events.send(AgentEvent::Notice(
                            "privacy mode: session runs on the opacusr virtual display — physical screens stay live".into(),
                        ));
                        Some(c)
                    }
                    Err(e) => {
                        let _ = spawn_events.send(AgentEvent::Notice(format!(
                            "privacy: opacusr virtual display unavailable ({e}); physical displays will be blanked instead"
                        )));
                        None
                    }
                }
            } else {
                None
            };
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            let privacy_capture: Option<Box<dyn ScreenCapture>> = None;

            // Effective v1 blank flag: false when the virtual display took
            // the session (the physical screens stay live); otherwise the
            // configured privacy_mode as before. privacy_capture is Some
            // exactly when the virtual monitor serves the session — on
            // Linux that coincides with virtual_display.is_some() (the
            // capture-on-virtual-display failure resets both).
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let session_privacy_blank = if privacy_capture.is_some() {
                false
            } else {
                host.cfg.privacy_mode
            };

            // Capture backend creation. On Android this is where the
            // phone-as-host consent dance happens: if MediaProjection is
            // not live yet, pop the system consent dialog and wait for the
            // user to approve (the PC viewer sits in «Ожидание первого
            // кадра» meanwhile); deny → honest close instead of a hang.
            // iOS is the ReplayKit sibling: the broadcast upload extension
            // feeds frames through the C FFI (opacusr-capture::replaykit),
            // so a live broadcast IS the consent — the backend is handed
            // out only while one is active, otherwise the platform stub
            // below closes the session with the honest «no capture
            // backend» message.
            let capture: Box<dyn ScreenCapture> = if demo {
                Box::new(opacusr_capture::test::TestSource::new(1280, 720))
            } else if let Some(c) = privacy_capture {
                c
            } else if let Some(c) = opacusr_capture::replaykit::maybe_backend() {
                c
            } else {
                match android_capture_or_request(&spawn_events, &capture_backend).await {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = spawn_events
                            .send(AgentEvent::Notice(format!("no capture backend: {e}")));
                        // Do NOT strand the viewer in «Ожидание первого кадра»:
                        // the session is already accepted, so explain the close
                        // on the wire before tearing it down (PC-viewing-phone
                        // consent denied / capture unavailable).
                        let reason = format!("screen streaming unavailable on this host: {e}");
                        let mut session = session;
                        let _ = session
                            .send_msg(&Message::ChatMessage(message::ChatMessage {
                                id: 0,
                                text: reason.clone(),
                                ts_ms: 0,
                            }))
                            .await;
                        let _ = session
                            .send_msg(&Message::Bye(ByeReason::Error(reason)))
                            .await;
                        session.close().await;
                        return;
                    }
                }
            };
            // Remote input goes where the session lives: the virtual
            // display in privacy v2, the platform default otherwise.
            #[cfg(target_os = "linux")]
            let injector: Box<dyn InputInjector> = match virtual_display.as_ref() {
                Some(vd) => opacusr_input::platform_injector_for(Some(vd.display())),
                None => opacusr_input::platform_injector(),
            };
            #[cfg(not(target_os = "linux"))]
            let injector: Box<dyn InputInjector> = opacusr_input::platform_injector();
            // Cursor overlay source: synthetic in demo mode, platform poller
            // otherwise (backends without support simply never send updates).
            // Privacy v2 polls the virtual display's pointer.
            #[cfg(target_os = "linux")]
            let cursor: Box<dyn opacusr_capture::CursorSource> = if demo {
                Box::new(opacusr_capture::TestCursor::new((1280, 720)))
            } else {
                opacusr_capture::platform_cursor_for(
                    virtual_display.as_ref().map(|vd| vd.display()),
                )
            };
            #[cfg(not(target_os = "linux"))]
            let cursor: Box<dyn opacusr_capture::CursorSource> = if demo {
                Box::new(opacusr_capture::TestCursor::new((1280, 720)))
            } else {
                opacusr_capture::platform_cursor()
            };
            // The v1/v2 privacy decision made above overrides the raw
            // config flag for this session (blank only when no virtual
            // display is serving it). The virtual display guard must stay
            // alive for the whole session — it is dropped when this task
            // ends, right after the session tears down.
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            let host = {
                let mut h = host;
                h.cfg.privacy_mode = session_privacy_blank;
                h
            };
            // Phone-host honesty: input injection is not implemented on
            // Android (NullInjector swallows everything silently) — say so
            // once instead of letting the PC user wonder why clicks do
            // nothing. The session is threaded through the cfg block so
            // BOTH platform builds see a coherent ownership chain (the
            // android cross-check compiles code the desktop build cannot
            // even see — the b785eb9/81433e3 lesson, again).
            #[cfg(not(target_os = "android"))]
            let session = session;
            #[cfg(target_os = "android")]
            let session = {
                let mut s = session;
                let _ = s
                    .send_msg(&Message::ChatMessage(message::ChatMessage {
                        id: 0,
                        text: "Просмотр экрана телефона: управление с ПК пока не \
                               поддерживается — сессия только для просмотра."
                            .into(),
                        ts_ms: 0,
                    }))
                    .await;
                s
            };
            let _ = host.run(session, capture, injector, cursor).await;
        });
    }

    /// Busy verdict: authenticate the refused viewer exactly like a
    /// real session (the lockout gate still counts wrong proofs; a
    /// proven viewer is the only one who learns the host is busy), then
    /// send `SessionReject` with the policy reason and close — the same
    /// wire shape the device-identity ACL deny path produces. Bounded:
    /// a viewer that never finishes the handshake is dropped by the
    /// timeout (the inner handshake carries its own 30 s limit).
    fn reject_after_handshake(
        &self,
        mut session: SecureSession,
        reason: String,
        gate: &Arc<AuthGate>,
    ) {
        let password = self.cfg.effective_password();
        let totp = self.cfg.totp_secret.clone();
        let name = self.cfg.name.clone();
        let host_id = {
            let id = self.my_id.load(Ordering::Relaxed);
            (id != 0).then_some(id)
        };
        let gate = gate.clone();
        tokio::spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(45), async {
                let ok = host_handshake(
                    &mut session,
                    password.as_deref(),
                    totp.as_deref(),
                    &name,
                    host_id,
                    Some(&gate),
                )
                .await
                .is_ok();
                if ok {
                    let _ = session
                        .send_msg(&Message::SessionReject(message::SessionReject { reason }))
                        .await;
                }
                let _ = session.send_msg(&Message::Bye(ByeReason::Normal)).await;
                session.close().await;
            })
            .await;
        });
    }

    /// Direct LAN listener: no signaling, password still required.
    pub async fn serve_lan(
        &self,
        port: u16,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        if let Some(warning) = opacusr_capture::wayland_startup_warning() {
            let _ = self.events.send(AgentEvent::Notice(warning));
        }
        // LAN path has its own gate (separate budget from signaling).
        let gate = self.auth_gate();
        let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
        let _ = self.events.send(AgentEvent::Notice(format!(
            "LAN listener on 0.0.0.0:{port}"
        )));
        loop {
            tokio::select! {
                _ = shutdown.changed() => return Ok(()),
                accepted = listener.accept() => {
                    let (sock, addr) = accepted?;
                    let _ = self.events.send(AgentEvent::Notice(format!("LAN connection from {addr}")));
                    let transport = TcpTransport::from_stream(sock);
                    // LAN sessions are password-gated; the ACL still applies
                    // (the viewer's Hello carries its display name — checked
                    // here by name after the handshake would be too late, so
                    // the configured default decides).
                    let view_only = SessionDecision::from(
                        self.cfg.permission_for(""),
                    ) == SessionDecision::ViewOnly;
                    self.spawn_host(SecureSession::new(Box::new(transport), None), 0, view_only, &gate);
                }
            }
        }
    }
}

/// Meeting-code session (zero-infra networking Phase 4,
/// docs/serverless.md §3C): accept the viewer's pasted OFFER code, hand
/// the ANSWER code back through `answer_tx` (the operator carries it to
/// the viewer through any channel they share), then serve the session
/// exactly like every other accepted WebRTC one — same password gate,
/// ACL layers, capture backends. There is no registry and no signaling:
/// the codes ARE the signaling, the password handshake still
/// authenticates the viewer. ICE runs STUN-only (`ice_urls` config) —
/// minted TURN credentials come from a signaling endpoint's `GET
/// /turn`, which this flow deliberately skips.
///
/// Not built for iOS (no WebRTC stack there).
#[cfg(not(target_os = "ios"))]
pub async fn run_meeting(
    cfg: AgentConfig,
    demo: bool,
    offer_code: &str,
    answer_tx: mpsc::UnboundedSender<String>,
    events: mpsc::UnboundedSender<AgentEvent>,
) -> anyhow::Result<()> {
    use opacusr_transport::meeting::{decode_meeting_code, encode_meeting_code, MeetingKind};

    let (svc_tx, mut svc_rx) = mpsc::unbounded_channel();
    let svc = AgentService {
        cfg,
        events: svc_tx,
        demo,
        // The meet operator hands the session password to the viewer
        // together with the codes — no consent dialog is possible (the
        // operator IS the consent).
        unattended: true,
        my_id: Arc::new(AtomicU64::new(0)),
        mdns: None,
        // The meeting host is one viewer by construction (the codes ARE
        // the signaling, peer id 0) — a fresh census is enough; the
        // `viewers` policy still applies to that one session.
        census: Arc::default(),
    };
    let gate = svc.auth_gate();

    let offer = decode_meeting_code(offer_code, MeetingKind::Offer)?;
    let pc = new_peer_connection(&svc.webrtc_config(None)).await?;
    let mut pending = AnswerPending::new(pc);
    let answer = pending.accept_offer(&offer).await?;
    let _ = answer_tx.send(encode_meeting_code(MeetingKind::Answer, &answer));
    drop(answer_tx);

    // The pumps for the announced data channels must attach the moment
    // the channels appear — call `finish_within` RIGHT HERE with the
    // meeting-scale deadline (the answer may take minutes to reach the
    // viewer by hand). Waiting for the connection first would attach
    // the pumps minutes late and drop the viewer's first handshake
    // frame; the channel-collection phase itself absorbs the human
    // paste step, and the internal connection wait runs against an
    // already-established link (channels are announced post-DTLS).
    let transport = pending.finish_within(MEETING_CONNECT_WAIT).await?;
    let _ = events.send(AgentEvent::Notice(
        "connected — running the session handshake".into(),
    ));
    // The session is keyed by the pasted codes, not a registry id —
    // peer 0, the same placeholder LAN sessions use.
    let view_only = SessionDecision::from(svc.cfg.permission_for("")) == SessionDecision::ViewOnly;
    svc.spawn_host(
        SecureSession::new(Box::new(transport), None),
        0,
        view_only,
        &gate,
    );

    // Stay alive until the session ends: spawn_host and its session
    // pump report through the internal channel; forward everything to
    // the caller's log while watching for the end.
    let mut ended = false;
    while !ended {
        let ev = svc_rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("session event stream closed"))?;
        ended = matches!(&ev, AgentEvent::SessionEnded { .. });
        let _ = events.send(ev);
    }
    Ok(())
}

/// Extract `host[:port]` from a `ws://host[:port]/path` URL (the relay
/// endpoint shares the signaling server host).
fn relay_host_of(url: &str) -> anyhow::Result<String> {
    let rest = url
        .strip_prefix("ws://")
        .or_else(|| url.strip_prefix("wss://"))
        .ok_or_else(|| anyhow::anyhow!("unsupported signaling url: {url}"))?;
    let host_port = rest.split('/').next().unwrap_or(rest);
    Ok(host_port.to_string())
}

/// Parse the configured outbound proxy URL (`""` = direct).
pub fn parse_proxy(raw: &str) -> anyhow::Result<Option<opacusr_transport::proxy::Proxy>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    opacusr_transport::proxy::Proxy::parse(raw)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("bad proxy url {raw:?}: {e}"))
}

/// Proxy for a specific endpoint: `None` when unset, invalid, or when
/// the endpoint itself is loopback — the embedded signaling server must
/// never be tunneled through an external proxy.
pub fn proxy_for_endpoint(
    raw: &str,
    url: &str,
) -> anyhow::Result<Option<opacusr_transport::proxy::Proxy>> {
    if is_loopback_endpoint(url) {
        return Ok(None);
    }
    parse_proxy(raw)
}

/// Backoff with ±20% jitter (nanosecond clock, no extra dependency).
/// Two retrying loops (e.g. a displaced duplicate agent and the winner)
/// must not wake in lock-step and keep stealing the id from each other.
fn jittered(d: std::time::Duration) -> std::time::Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos() as f64;
    let factor = 0.8 + 0.4 * (nanos / 1_000_000_000.0);
    std::time::Duration::from_secs(((d.as_secs_f64() * factor).round() as u64).max(1))
}

/// True for ws:// URLs whose host part is a loopback address/name.
fn is_loopback_endpoint(url: &str) -> bool {
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map(|(_, a)| a)
        .unwrap_or(authority);
    let host = authority
        .rsplit_once(':')
        .map(|(h, p)| if p.is_empty() { authority } else { h })
        .unwrap_or(authority);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host == "::1"
        || host.starts_with("127.")
        || host.starts_with("::ffff:127.")
}

/// Build the capture backend for a host session.
///
/// Desktop: `platform_capture` exactly as before. Android (phone-as-host):
/// the MediaProjection backend — when the projection is not live yet,
/// pop the system consent dialog via the CaptureActivity shim and wait up
/// to 45 s for the user to approve it (the PC viewer shows «Ожидание
/// первого кадра» meanwhile). A denial or timeout surfaces as an error so
/// the session closes with an honest message instead of hanging.
async fn android_capture_or_request(
    events: &mpsc::UnboundedSender<AgentEvent>,
    capture_cfg: &str,
) -> Result<Box<dyn ScreenCapture>, opacusr_capture::CaptureError> {
    #[cfg(target_os = "android")]
    {
        let _ = capture_cfg;
        if !opacusr_capture::android_projection::is_active() {
            if opacusr_capture::android_projection::start_failed() {
                return Err(opacusr_capture::CaptureError::Other(
                    "screen capture consent was denied earlier — approve the \
                     projection dialog on the phone (or press «Трансляция» on \
                     its host card)"
                        .into(),
                ));
            }
            let _ = events.send(AgentEvent::Notice(
                "ПК запрашивает экран телефона: подтвердите трансляцию в \
                 системном диалоге на телефоне"
                    .into(),
            ));
            opacusr_capture::android_projection::request_start();
            for _ in 0..90 {
                if opacusr_capture::android_projection::is_active() {
                    break;
                }
                if opacusr_capture::android_projection::start_failed() {
                    return Err(opacusr_capture::CaptureError::Other(
                        "screen capture consent denied on the phone".into(),
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            if !opacusr_capture::android_projection::is_active() {
                return Err(opacusr_capture::CaptureError::Other(
                    "screen capture consent timed out on the phone (45 s)".into(),
                ));
            }
        }
        Ok(Box::new(
            opacusr_capture::android_projection::AndroidCapture::new(),
        ))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = events;
        opacusr_capture::platform_capture(false, opacusr_capture::WinBackend::parse(capture_cfg))
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::{is_loopback_endpoint, parse_proxy, proxy_for_endpoint};

    #[test]
    fn empty_proxy_is_direct() {
        assert_eq!(parse_proxy("").unwrap(), None);
        assert_eq!(parse_proxy("   ").unwrap(), None);
    }

    #[test]
    fn parses_valid_proxy() {
        let p = parse_proxy("socks5://u:p@1.2.3.4:1080").unwrap().unwrap();
        assert_eq!(p.host, "1.2.3.4");
        assert_eq!(p.port, 1080);
    }

    #[test]
    fn rejects_broken_proxy() {
        assert!(parse_proxy("http://no-port").is_err());
        assert!(parse_proxy("https://x:1").is_err());
    }

    #[test]
    fn loopback_endpoints_bypass_the_proxy() {
        // Even with a proxy configured, the embedded loopback signaling
        // server must be dialed directly.
        assert_eq!(
            proxy_for_endpoint("socks5://1.2.3.4:1080", "ws://127.0.0.1:8080/signal").unwrap(),
            None
        );
        assert_eq!(
            proxy_for_endpoint("socks5://1.2.3.4:1080", "ws://localhost:8080/signal").unwrap(),
            None
        );
        assert_eq!(
            proxy_for_endpoint("socks5://1.2.3.4:1080", "ws://[::1]:8080/signal").unwrap(),
            None
        );
        // Non-loopback keeps the proxy.
        let p = proxy_for_endpoint("socks5://1.2.3.4:1080", "ws://sig.example:80/signal")
            .unwrap()
            .unwrap();
        assert_eq!(p.host, "1.2.3.4");
    }

    #[test]
    fn loopback_detection_covers_common_spellings() {
        for url in [
            "ws://127.0.0.1:8080/signal",
            "ws://localhost/signal",
            "ws://[::1]:80/",
            "ws://user@127.0.0.1:8080/signal",
        ] {
            assert!(is_loopback_endpoint(url), "{url}");
        }
        for url in ["ws://sig.example:80/signal", "ws://10.0.0.5:8080/signal"] {
            assert!(!is_loopback_endpoint(url), "{url}");
        }
    }
}

#[cfg(test)]
mod census_tests {
    use super::{Admission, SessionCensus};
    use crate::config::ViewerPolicy;

    #[test]
    fn single_admits_one_then_busy() {
        let c = SessionCensus::default();
        let p = ViewerPolicy::Single;
        assert_eq!(c.try_admit(p, true), Admission::Admit);
        assert_eq!(c.snapshot(), (1, 1));
        // The second viewer is refused, with or without control intent.
        assert_eq!(
            c.classify(p, true),
            Admission::Busy("host is busy — one viewer at a time".into())
        );
        assert_eq!(
            c.try_admit(p, false),
            Admission::Busy("host is busy — one viewer at a time".into())
        );
        assert_eq!(c.snapshot(), (1, 1), "busy verdicts take no slot");
        // Release → the host is available again.
        c.release(true);
        assert_eq!(c.snapshot(), (0, 0));
        assert_eq!(c.try_admit(p, false), Admission::Admit);
        assert_eq!(c.snapshot(), (1, 0), "a view-only slot is not a controller");
    }

    #[test]
    fn observe_forces_extra_controllers_view_only() {
        let c = SessionCensus::default();
        let p = ViewerPolicy::Observe(None);
        assert_eq!(c.try_admit(p, true), Admission::Admit);
        // Extra viewers wanting control are narrowed, view-only ones are
        // admitted as-is — both count toward the total, none toward the
        // controller cap.
        assert_eq!(c.try_admit(p, true), Admission::ForceViewOnly);
        assert_eq!(c.try_admit(p, false), Admission::Admit);
        assert_eq!(c.snapshot(), (3, 1));
        // The controller leaves: the next control-hungry viewer wins the
        // controller slot.
        c.release(true);
        assert_eq!(c.try_admit(p, true), Admission::Admit);
        assert_eq!(c.snapshot(), (3, 1));
    }

    #[test]
    fn observe_cap_refuses_when_total_is_full() {
        let c = SessionCensus::default();
        let p = ViewerPolicy::Observe(Some(2));
        assert_eq!(c.try_admit(p, true), Admission::Admit);
        assert_eq!(c.try_admit(p, false), Admission::Admit);
        // Cap takes priority over narrowing: a full house refuses
        // everyone, controller or not.
        assert_eq!(
            c.try_admit(p, true),
            Admission::Busy("viewer limit reached (2)".into())
        );
        assert_eq!(
            c.try_admit(p, false),
            Admission::Busy("viewer limit reached (2)".into())
        );
        c.release(false);
        assert_eq!(c.try_admit(p, true), Admission::ForceViewOnly);
        assert_eq!(c.snapshot(), (2, 1));
    }

    #[test]
    fn multi_counts_sessions_of_any_kind() {
        let c = SessionCensus::default();
        let p = ViewerPolicy::Multi(2);
        assert_eq!(c.try_admit(p, true), Admission::Admit);
        assert_eq!(c.try_admit(p, false), Admission::Admit);
        assert_eq!(
            c.try_admit(p, true),
            Admission::Busy("viewer limit reached (2)".into())
        );
        assert_eq!(c.snapshot(), (2, 1));
        c.release(true);
        c.release(false);
        assert_eq!(c.snapshot(), (0, 0));
        assert_eq!(c.try_admit(p, true), Admission::Admit);
    }

    #[test]
    fn release_is_saturating() {
        let c = SessionCensus::default();
        c.release(true);
        c.release(false);
        assert_eq!(
            c.snapshot(),
            (0, 0),
            "a double release must not panic or wrap"
        );
    }
}
