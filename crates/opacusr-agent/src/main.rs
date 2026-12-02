//! `opacusr-agent` — host-side CLI: run the agent, set the unattended
//! password, show your ID.

use clap::Parser;
use opacusr_agent::config::AgentConfig;
use opacusr_agent::service::{AgentEvent, SessionDecision};
use opacusr_agent::AgentService;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Parser)]
#[command(name = "opacusr-agent", version, about = "OpacusR host agent")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, clap::Subcommand)]
enum Cmd {
    /// Connect to the signaling server and accept sessions.
    Run {
        /// Override the signaling server URL from the config.
        #[arg(long)]
        server: Option<String>,
        /// Override the display name.
        #[arg(long)]
        name: Option<String>,
        /// Stream a synthetic test pattern instead of the real screen
        /// (useful in VMs/CI).
        #[arg(long)]
        demo: bool,
        /// Also accept direct TCP LAN sessions (overrides config;
        /// the session still needs the password).
        #[arg(long)]
        allow_lan: bool,
        /// Serve the embedded signaling registry + relay in this process
        /// (zero-infra mode; see docs/serverless.md).
        #[arg(long)]
        signal_listen: bool,
        /// Windows capture backend: auto | gdi | dxgi (overrides config).
        #[arg(long)]
        capture: Option<String>,
        /// Disable mDNS LAN discovery (overrides config `mdns_advertise`).
        #[arg(long)]
        no_mdns: bool,
        /// Disable the UDP-broadcast LAN beacon (overrides config
        /// `beacon_advertise`).
        #[arg(long)]
        no_beacon: bool,
        /// Lock this machine's keyboard/mouse while a viewer has full
        /// control (overrides config; view-only sessions never lock).
        #[arg(long)]
        lock_input: bool,
        /// Privacy mode: while a session is active the viewer gets a
        /// dedicated virtual display (Xvfb on Linux; config
        /// `privacy_display`), falling back to blanking the physical
        /// displays (overrides config `privacy_mode`; capture keeps
        /// running).
        #[arg(long)]
        privacy: bool,
        /// Record every accepted session to an MP4 video file
        /// (overrides config; H.264 codec only).
        #[arg(long)]
        record: bool,
        /// Host-side TCP tunnel policy for viewers:
        /// off | loopback | any (overrides config).
        #[arg(long)]
        tunnel: Option<String>,
        /// Outbound proxy for signaling/relay:
        /// socks5://[user:pass@]host:port or http://[user:pass@]host:port
        /// (overrides config).
        #[arg(long)]
        proxy: Option<String>,
    },
    /// Set the unattended access password (OS keychain, file fallback).
    Passwd {
        /// Store the password in the config file instead of the OS keychain.
        #[arg(long)]
        file: bool,
    },
    /// Clear the unattended access password.
    PasswdClear,
    /// Register on the server and print the assigned ID.
    Id {
        #[arg(long)]
        server: Option<String>,
    },
    /// Zero-infra meeting session (no signaling server at all):
    /// paste the viewer's connect code, send the printed answer code
    /// back (docs/serverless.md §3C). The session still authenticates
    /// with the password.
    Meet {
        /// Stream a synthetic test pattern instead of the real screen
        /// (useful in VMs/CI).
        #[arg(long)]
        demo: bool,
        /// Windows capture backend: auto | gdi | dxgi (overrides config).
        #[arg(long)]
        capture: Option<String>,
    },
    /// Print the effective config location and summary.
    Config,
    /// Download and install the latest release binary for this platform
    /// (SHA-256-verified; the running binary is kept as <name>.opacusr-old
    /// for rollback; the new version activates on the next start).
    Update {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// OS service management: Windows — SCM supervisor + per-session
    /// agent; macOS — per-user launchd LaunchAgent.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Virtual printer that feeds the host print spool: a machine-wide
    /// printer "OpacusR-Print" whose jobs land as PDF/PNG documents in
    /// the spool dir and are offered to the connected viewer (proto v12
    /// print channel). Windows — the built-in «Microsoft Print To PDF»
    /// driver + a Local Port (elevated prompt); Linux/macOS — a CUPS
    /// backend + raw queue (needs root).
    Printer {
        #[command(subcommand)]
        action: PrinterAction,
    },
}

#[derive(Debug, clap::Subcommand)]
enum PrinterAction {
    /// Install the virtual printer (Windows: run as Administrator;
    /// Linux/macOS: run under sudo).
    Install,
    /// Remove the virtual printer and its helper files.
    Remove,
    /// Show whether the virtual printer is installed.
    Status,
}

#[derive(Debug, clap::Subcommand)]
enum ServiceAction {
    /// Register an auto-start OS service: Windows — SCM supervisor
    /// `OpacusRAgent` (run as Administrator); macOS — per-user LaunchAgent
    /// `io.opacusr.agent` (starts at login, kept alive).
    Install,
    /// Remove the OS service registration (Windows: run as Administrator).
    Uninstall,
    /// Show the OS service status (SCM state on Windows, launchctl list
    /// on macOS).
    Status,
    /// Manual dispatch entry (the SCM launches the bare exe with the
    /// service name as argv[1], routed to the dispatcher before the
    /// CLI parser). `--in-session` is the per-session agent child
    /// spawned by the supervisor inside the user's session.
    Run {
        /// Internal: run the regular agent in this (already interactive) session.
        #[arg(long, hide = true)]
        in_session: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Service mode first. The SCM starts the service process with the
    // bare ImagePath and appends NOTHING to the command line (the
    // service name goes to `ServiceMain` through the dispatcher, never
    // to `main()`), so argv can never identify a service start. The old
    // `argv[1] == SERVICE_NAME` routing therefore never fired, the
    // process fell into the CLI parser, clap exited with "requires a
    // subcommand" and the service could not start at all (Windows
    // Installer showed the generic "failed to start" dialog).
    //
    // Instead: try the SCM dispatcher before the CLI parser. As a
    // service process it connects and blocks for the whole service
    // lifetime; launched any other way (CLI, GUI, the in-session child)
    // it fails immediately with ERROR_FAILED_SERVICE_CONTROLLER_CONNECT
    // (1063) and we continue as a regular CLI run below.
    match opacusr_agent::win_service::try_dispatch() {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => return Err(e),
    }

    opacusr_transport::update::spawn_update_notice();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,opacusr=debug".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Run {
            server,
            name,
            demo,
            allow_lan,
            signal_listen,
            capture,
            no_mdns,
            no_beacon,
            lock_input,
            privacy,
            record,
            tunnel,
            proxy,
        } => {
            run(
                server,
                name,
                demo,
                allow_lan,
                signal_listen,
                capture,
                no_mdns,
                no_beacon,
                lock_input,
                privacy,
                record,
                tunnel,
                proxy,
            )
            .await
        }
        Cmd::Passwd { file } => passwd(file),
        Cmd::PasswdClear => passwd_clear(),
        Cmd::Id { server } => id(server).await,
        Cmd::Meet { demo, capture } => meet_cmd(demo, capture).await,
        Cmd::Config => config_info(),
        Cmd::Update { yes } => update_cmd(yes),
        Cmd::Service { action } => match action {
            ServiceAction::Install => opacusr_agent::win_service::install(),
            ServiceAction::Uninstall => opacusr_agent::win_service::uninstall(),
            ServiceAction::Status => opacusr_agent::win_service::status(),
            ServiceAction::Run { in_session } => {
                if in_session {
                    // Spawned by the service supervisor inside the user's
                    // console session: run the plain agent (config-only).
                    eprintln!("OpacusR agent (service session instance)");
                    run(
                        None, None, false, false, false, None, false, false, false, false, false,
                        None, None,
                    )
                    .await
                } else {
                    opacusr_agent::win_service::dispatch()
                }
            }
        },
        Cmd::Printer { action } => match action {
            PrinterAction::Install => opacusr_agent::printer::install(),
            PrinterAction::Remove => opacusr_agent::printer::remove(),
            PrinterAction::Status => opacusr_agent::printer::status(),
        },
    }
}

fn load_cfg(server: Option<String>, name: Option<String>) -> AgentConfig {
    let mut cfg = AgentConfig::load();
    if let Some(s) = server {
        cfg.server_url = s;
    }
    if let Some(n) = name {
        cfg.name = n;
    }
    cfg
}

#[allow(clippy::too_many_arguments)] // CLI flags mirror the config surface 1:1
async fn run(
    server: Option<String>,
    name: Option<String>,
    demo: bool,
    allow_lan: bool,
    signal_listen: bool,
    capture: Option<String>,
    no_mdns: bool,
    no_beacon: bool,
    lock_input: bool,
    privacy: bool,
    record: bool,
    tunnel: Option<String>,
    proxy: Option<String>,
) -> anyhow::Result<()> {
    let mut cfg = load_cfg(server, name);
    if let Some(c) = capture {
        cfg.capture = c;
    }
    if signal_listen {
        cfg.signal_listen = true;
    }
    if no_mdns {
        cfg.mdns_advertise = false;
    }
    if no_beacon {
        cfg.beacon_advertise = false;
    }
    if lock_input {
        cfg.lock_input = true;
    }
    if privacy {
        cfg.privacy_mode = true;
    }
    if record {
        cfg.record = true;
    }
    if allow_lan {
        cfg.allow_lan = true;
    }
    if let Some(t) = tunnel {
        cfg.tunnel = t;
    }
    if let Some(p) = proxy {
        // Validate early: a typo should fail the run, not every reconnect.
        opacusr_agent::parse_proxy(&p)?;
        cfg.proxy = p;
    }
    if !cfg.proxy.trim().is_empty() {
        eprintln!(
            "Outbound proxy: {} (signaling + relay; ICE/UDP bypasses it).",
            cfg.proxy.trim()
        );
    }
    match opacusr_agent::tunnel::TunnelPolicy::parse(&cfg.tunnel) {
        opacusr_agent::tunnel::TunnelPolicy::Any => {
            eprintln!(
                "TCP tunnel policy: any target (viewer can reach any address this host can)."
            );
        }
        opacusr_agent::tunnel::TunnelPolicy::Loopback => {
            eprintln!("TCP tunnel policy: loopback-only targets.");
        }
        opacusr_agent::tunnel::TunnelPolicy::Off => {}
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let unattended = cfg.is_unattended();
    if unattended {
        let where_ = if cfg.password_in_keychain {
            "OS keychain"
        } else {
            "config file"
        };
        eprintln!("Unattended mode: sessions are accepted after a password check ({where_}).");
    } else {
        eprintln!("Attended mode: every session needs your confirmation (set a password with `opacusr-agent passwd`).");
    }
    if cfg.lock_input {
        eprintln!(
            "Input lock: the host keyboard/mouse will be locked while a viewer has full control."
        );
    }
    if cfg.privacy_mode {
        eprintln!(
            "Privacy mode: a dedicated virtual display is preferred while a session is active (Xvfb on Linux, config `privacy_display`); the physical displays are blanked when none is available."
        );
    }
    if cfg.record {
        eprintln!("Session recording: enabled ({}).", cfg.record_dir.display());
    }
    if cfg.allow_lan {
        eprintln!(
            "Direct LAN: accepting `ip:port` sessions on port {} (advertised via mDNS).",
            cfg.lan_port
        );
    }
    let policy = opacusr_agent::config::ViewerPolicy::parse(&cfg.viewers);
    if policy != opacusr_agent::config::ViewerPolicy::Single {
        let policy_text = match policy {
            opacusr_agent::config::ViewerPolicy::Single => unreachable!("guarded above"),
            opacusr_agent::config::ViewerPolicy::Observe(None) => {
                "one viewer controls, extra viewers watch (view-only)".to_string()
            }
            opacusr_agent::config::ViewerPolicy::Observe(Some(n)) => {
                format!("one viewer controls, extra viewers watch, at most {n} sessions")
            }
            opacusr_agent::config::ViewerPolicy::Multi(n) => {
                format!("up to {n} simultaneous viewers (each keeps its ACL permission)")
            }
        };
        eprintln!("Viewer policy ({}): {policy_text}.", cfg.viewers.trim());
    }

    // One census for BOTH services below: the signaling path and the LAN
    // listener serve the same host, so the viewer-count policy must count
    // their sessions together.
    let census = std::sync::Arc::new(opacusr_agent::service::SessionCensus::default());

    let service = AgentService {
        cfg: cfg.clone(),
        events: tx,
        demo,
        unattended,
        my_id: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        mdns: None,
        census: census.clone(),
    };

    // Console UI: event log.
    let ui = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::Registered { id, server } => {
                    eprintln!("┌─────────────────────────────────────────────┐");
                    eprintln!("│  OpacusR agent online                       │");
                    eprintln!("│  Your ID: {id}            ");
                    eprintln!("│  Server:  {server}  ");
                    eprintln!("└─────────────────────────────────────────────┘");
                }
                AgentEvent::IncomingRequest { name, platform, .. } => {
                    eprintln!("· session request from {name} ({})…", platform.as_str());
                }
                AgentEvent::SessionStarted { .. } => eprintln!("▶ session started"),
                AgentEvent::SessionEnded { reason } => eprintln!("■ session ended: {reason}"),
                AgentEvent::Notice(text) => eprintln!("· {text}"),
            }
        }
    });

    // Attended consent: a blocking stdin prompt on a dedicated thread,
    // bridged through a channel (the GUI replaces this with a dialog).
    // Answers are keyed BY PEER: the old answer-queue (Vec popped by any
    // waiter) could hand viewer B viewer A's "yes" when two requests
    // raced — full control granted to the wrong peer.
    let service_run = async {
        let is_unattended = unattended;
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<(opacusr_proto::PeerId, String)>();
        let answers: std::sync::Arc<
            std::sync::Mutex<std::collections::HashMap<opacusr_proto::PeerId, SessionDecision>>,
        > = Default::default();
        let prompt_answers = answers.clone();
        std::thread::spawn(move || {
            while let Some((id, name)) = req_rx.blocking_recv() {
                let d = prompt_consent(id, &name).unwrap_or(SessionDecision::Reject);
                prompt_answers.lock().unwrap().insert(id, d);
            }
        });
        service
            .run(
                move |id, name, _| {
                    if is_unattended {
                        return SessionDecision::Full;
                    }
                    let _ = req_tx.send((id, name.to_string()));
                    // Wait for THIS peer's console answer (the prompt
                    // thread sets it); 30 s timeout → decline. 30 s keeps
                    // the blocking wait inside the 45 s server-side peer
                    // TTL, so the agent never falls out of the registry
                    // while the operator thinks (the old 60 s did).
                    for _ in 0..300 {
                        if let Some(v) = answers.lock().unwrap().remove(&id) {
                            return v;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    SessionDecision::Reject
                },
                shutdown_rx.clone(),
            )
            .await
    };

    let lan_task = async {
        if cfg.allow_lan {
            let lan_service = AgentService {
                cfg: cfg.clone(),
                events: mpsc::unbounded_channel().0,
                demo,
                unattended: true, // LAN still requires the password
                my_id: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                mdns: None,
                census: census.clone(),
            };
            lan_service
                .serve_lan(cfg.lan_port, shutdown_rx.clone())
                .await
        } else {
            futures::future::pending::<anyhow::Result<()>>().await
        }
    };

    tokio::select! {
        r = service_run => { shutdown_tx.send(true).ok(); r?; }
        r = lan_task => { shutdown_tx.send(true).ok(); r?; }
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nshutting down…");
            shutdown_tx.send(true).ok();
        }
    }
    ui.abort();
    Ok(())
}

/// Blocking console prompt (CLI-only). `y` = full control, `v` = view
/// only, anything else = reject.
fn prompt_consent(id: opacusr_proto::PeerId, name: &str) -> std::io::Result<SessionDecision> {
    use std::io::Write;
    eprint!("Session request from {name} (id {id}). Allow? [y=full / v=view-only / N=no] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let a = line.trim().to_ascii_lowercase();
    Ok(match a.as_str() {
        "y" | "yes" => SessionDecision::Full,
        "v" | "view" | "view-only" => SessionDecision::ViewOnly,
        _ => SessionDecision::Reject,
    })
}

/// Store the unattended password: OS keychain when available (default),
/// config-file fallback otherwise, or force the file with `force_file`.
fn passwd(force_file: bool) -> anyhow::Result<()> {
    let mut cfg = AgentConfig::load();
    let p1 = rpassword::prompt_password("Set unattended password: ")?;
    let p2 = rpassword::prompt_password("Repeat password: ")?;
    if p1 != p2 {
        anyhow::bail!("passwords do not match");
    }
    if p1.len() < 4 {
        anyhow::bail!("password too short (min 4 chars)");
    }
    if !force_file {
        match opacusr_agent::keychain::store_password(&p1) {
            Ok(()) => {
                cfg.password = None;
                cfg.password_in_keychain = true;
                let path = cfg.save()?;
                println!("Unattended password saved to the OS keychain (service 'opacusr').");
                println!("Config flag updated: {}", path.display());
                println!(
                    "The agent will now accept sessions that pass this password without prompting."
                );
                return Ok(());
            }
            Err(e) => {
                eprintln!("warning: {e}");
                eprintln!("falling back to the config file (mode 0600 on unix)");
            }
        }
    }
    // File fallback (also clears a stale keychain flag).
    let _ = opacusr_agent::keychain::delete_password();
    cfg.password = Some(p1);
    cfg.password_in_keychain = false;
    let path = cfg.save()?;
    println!("Unattended password saved to {}", path.display());
    println!("The agent will now accept sessions that pass this password without prompting.");
    Ok(())
}

fn passwd_clear() -> anyhow::Result<()> {
    let mut cfg = AgentConfig::load();
    // Remove from both stores; report keychain problems but stay successful.
    if let Err(e) = opacusr_agent::keychain::delete_password() {
        eprintln!("note: {e}");
    }
    cfg.password = None;
    cfg.password_in_keychain = false;
    cfg.save()?;
    println!("Unattended password cleared; attended mode (interactive consent) is active.");
    Ok(())
}

async fn id(server: Option<String>) -> anyhow::Result<()> {
    let cfg = load_cfg(server, None);
    // Fan-out: every configured endpoint assigns its own ID.
    for url in cfg.signaling_endpoints() {
        match register_once(&cfg, &url).await {
            Ok(id) => println!("{url} -> {id}"),
            Err(e) => eprintln!("{url} -> error: {e}"),
        }
    }
    Ok(())
}

async fn register_once(cfg: &AgentConfig, url: &str) -> anyhow::Result<opacusr_proto::PeerId> {
    let proxy = opacusr_agent::proxy_for_endpoint(&cfg.proxy, url)?;
    let mut sig =
        opacusr_transport::signaling::SignalingClient::connect_via(url, proxy.as_ref()).await?;
    // Same stable-ID rules as AgentService::serve_once: the CLI probe
    // must not mint a throwaway id that overwrites the persisted one.
    let fp = AgentConfig::machine_fingerprint();
    let requested_id =
        AgentConfig::disk_last_peer_id().or_else(|| Some(AgentConfig::stable_id_for(&fp)));
    sig.send(&opacusr_proto::signal::SignalMessage::Register(
        opacusr_proto::signal::Register {
            platform: opacusr_proto::Platform::current(),
            display_name: cfg.name.clone(),
            is_agent: true,
            unattended: cfg.is_unattended(),
            requested_id,
            key_fp: Some(fp),
        },
    ))
    .await?;
    match sig.recv().await? {
        opacusr_proto::signal::SignalMessage::Welcome(w) => Ok(w.id),
        opacusr_proto::signal::SignalMessage::Error { message } => anyhow::bail!(message),
        other => anyhow::bail!("unexpected reply: {other:?}"),
    }
}

/// Meeting-code session (zero-infra Phase 4): interactive console flow
/// around [`opacusr_agent::service::run_meeting`] — read the viewer's
/// offer code, print the answer code to carry back, then log the
/// session until it ends. Not built for iOS (no WebRTC there).
#[cfg(not(target_os = "ios"))]
async fn meet_cmd(demo: bool, capture: Option<String>) -> anyhow::Result<()> {
    let mut cfg = AgentConfig::load();
    if let Some(c) = capture {
        cfg.capture = c;
    }
    // The session still authenticates: reuse the stored unattended
    // password when present, else collect one interactively — the
    // operator hands it to the viewer together with the codes.
    if cfg.effective_password().is_none() {
        let p1 = rpassword::prompt_password(
            "Session password (hand it to the viewer with the codes): ",
        )?;
        let p2 = rpassword::prompt_password("Repeat password: ")?;
        if p1 != p2 {
            anyhow::bail!("passwords do not match");
        }
        if p1.len() < 4 {
            anyhow::bail!("password too short (min 4 chars)");
        }
        cfg.password = Some(p1);
    }
    eprintln!("Meeting-code mode: no signaling server, no tunnel, no DNS.");
    eprintln!("Paste the viewer's connect code (the long base64 line), then press Enter:");
    let mut offer = String::new();
    std::io::stdin().read_line(&mut offer)?;
    if offer.trim().is_empty() {
        anyhow::bail!("no offer code pasted");
    }

    let (answer_tx, mut answer_rx) = tokio::sync::mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();

    // The answer code arrives on its channel the moment the host side
    // accepted the offer — print it prominently for the trip back.
    let printer = tokio::spawn(async move {
        while let Some(code) = answer_rx.recv().await {
            println!();
            println!("Send this ANSWER code back to the viewer:");
            println!();
            println!("{code}");
            println!();
        }
    });

    // Console event log (the subset meeting mode produces).
    let log = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            match ev {
                AgentEvent::SessionStarted { .. } => eprintln!("▶ session started"),
                AgentEvent::SessionEnded { reason } => eprintln!("■ session ended: {reason}"),
                AgentEvent::Notice(text) => eprintln!("· {text}"),
                _ => {}
            }
        }
    });

    let meet = opacusr_agent::service::run_meeting(cfg, demo, offer.trim(), answer_tx, ev_tx);
    tokio::select! {
        r = meet => {
            printer.abort();
            log.abort();
            r?;
        }
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nshutting down…");
            anyhow::bail!("cancelled");
        }
    }
    Ok(())
}

/// Download and install the latest release binary (self-update).
fn update_cmd(yes: bool) -> anyhow::Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    if !yes {
        let latest = opacusr_transport::update::fetch_latest_release()
            .map(|r| r.tag)
            .unwrap_or_else(|e| format!("<unknown: {e}>"));
        print!("Download and replace this binary with {latest}? [y/N] ");
        use std::io::Write;
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("aborted");
            return Ok(());
        }
    }
    println!("downloading the latest release (currently running {current})…");
    match opacusr_transport::update::self_update("opacusr-agent") {
        Ok(msg) => println!("{msg}"),
        Err(e) => anyhow::bail!(e),
    }
    Ok(())
}

fn config_info() -> anyhow::Result<()> {
    let path = AgentConfig::path();
    let cfg = AgentConfig::load();
    println!("config file: {}", path.display());
    println!("server:      {}", cfg.server_url);
    println!(
        "signaling:   {} endpoint(s)",
        cfg.signaling_endpoints().len()
    );
    for u in cfg.signaling_endpoints() {
        println!("  - {u}");
    }
    println!(
        "embedded:    {} (port {}, relay +1)",
        if cfg.signal_listen { "on" } else { "off" },
        cfg.signal_listen_port
    );
    println!(
        "mdns:        {}",
        if cfg.mdns_advertise { "on" } else { "off" }
    );
    println!(
        "beacon:      {} (udp {})",
        if cfg.beacon_advertise { "on" } else { "off" },
        opacusr_proto::beacon::BEACON_PORT
    );
    println!(
        "lan:         {} (port {})",
        if cfg.allow_lan { "on" } else { "off" },
        cfg.lan_port
    );
    println!(
        "privacy:     {} (display: {})",
        if cfg.privacy_mode { "on" } else { "off" },
        cfg.privacy_display
    );
    println!(
        "proxy:       {}",
        if cfg.proxy.trim().is_empty() {
            "direct".to_string()
        } else {
            cfg.proxy.trim().to_string()
        }
    );
    println!("name:        {}", cfg.name);
    println!("fps:         {}", cfg.fps);
    println!("quality:     {}", cfg.jpeg_quality);
    println!("scale:       {}%", cfg.scale_percent);
    println!("downloads:   {}", cfg.download_dir.display());
    println!("codec:       {}", cfg.codec);
    println!(
        "clipboard:   {}",
        if cfg.clipboard_sync { "synced" } else { "off" }
    );
    println!(
        "adaptive:    {}",
        if cfg.adaptive_quality { "on" } else { "off" }
    );
    println!(
        "incremental: {}",
        if cfg.incremental_encode { "on" } else { "off" }
    );
    println!(
        "acl:         default {}, {} rule(s)",
        cfg.default_permission,
        cfg.acl_rules.len()
    );
    println!("audio:       {}", if cfg.audio { "on" } else { "off" });
    let storage = if cfg.password.is_some() {
        "file"
    } else if cfg.password_in_keychain {
        "keychain"
    } else {
        "—"
    };
    println!("unattended:  {} ({storage})", cfg.is_unattended());
    Ok(())
}
