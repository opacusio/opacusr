//! Multi-viewer observation e2e: the viewer-count policy (`viewers`)
//! enforced through the REAL LAN accept path — several live TCP viewers
//! against one `AgentService`, asserting the wire-visible verdicts:
//! `single` refuses the second viewer with an honest reason after the
//! password proof, `observe` forces extra viewers view-only and frees
//! the controller slot when the controller leaves, `multi=N` counts
//! every session regardless of its permission.

use std::time::Duration;

use tokio::sync::mpsc;

use opacusr_agent::config::AgentConfig;
use opacusr_agent::service::{AgentEvent, AgentService, SessionCensus};
use opacusr_client::session::{ClientEvent, SessionClient, SessionSettings};

const PASSWORD: &str = "multi-viewer-e2e";

/// Spawn the host service with the given `viewers` policy on a free
/// loopback port. Returns the dial address and the census handle so the
/// test can wait for slot releases (the service itself moves into the
/// serve_lan task).
async fn spawn_host_with_policy(
    policy: &str,
) -> (
    String,
    std::sync::Arc<SessionCensus>,
    tokio::sync::watch::Sender<bool>,
) {
    // Reserve a free port, then release it for the listener.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let addr = format!("127.0.0.1:{port}");

    let cfg = AgentConfig {
        password: Some(PASSWORD.into()),
        viewers: policy.into(),
        // LAN sessions decide by `permission_for("")` — full control.
        default_permission: "full".into(),
        // The policy e2e runs TWO live sessions concurrently in one
        // process — exactly the scenario the vendored OpenH264 cannot
        // survive on macOS CI (SIGSEGV on concurrent encoder/decoder
        // init, seen twice on run 46857342377 even with the
        // single-threaded harness). The policy assertions never look at
        // the video payload, so the lighter Rust JPEG codec carries the
        // stream and OpenH264 is never instantiated here.
        codec: "jpeg".into(),
        ..Default::default()
    };
    let census = std::sync::Arc::new(SessionCensus::default());
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let svc = AgentService {
        cfg,
        events: ev_tx,
        demo: true,
        unattended: true,
        my_id: std::sync::Arc::default(),
        mdns: None,
        census: census.clone(),
    };
    tokio::spawn(async move { svc.serve_lan(port, shutdown_rx).await });
    // The listener is ready when serve_lan announces the bind — without
    // this wait the first viewer races the bind and gets ECONNREFUSED.
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
            .await
            .expect("host events stalled before the LAN bind")
            .expect("host event channel closed before the LAN bind");
        if let AgentEvent::Notice(text) = ev {
            if text.contains("LAN listener") {
                break;
            }
        }
    }
    (addr, census, shutdown_tx)
}

/// One real viewer over the LAN path. `Ok` = admitted (the caller
/// asserts on `Connected.view_only`), `Err` = refused by the host
/// (the busy/limit reason rides `SessionReject`).
async fn connect_viewer(
    addr: &str,
    name: &str,
) -> Result<
    (
        mpsc::UnboundedReceiver<ClientEvent>,
        tokio::task::JoinHandle<()>,
        mpsc::UnboundedSender<opacusr_client::session::Command>,
    ),
    opacusr_transport::TransportError,
> {
    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: name.into(),
        ..Default::default()
    };
    let (client, events) = SessionClient::connect_direct(addr, settings).await?;
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        let _ = client.run(cmd_rx).await;
    });
    Ok((events, runner, cmd_tx))
}

/// An admitted viewer split into the pieces tests need: the raw event
/// stream (for the `Connected` assertion) plus the runner/command pair.
async fn admitted_viewer(
    addr: &str,
    name: &str,
) -> (
    mpsc::UnboundedReceiver<ClientEvent>,
    tokio::task::JoinHandle<()>,
    mpsc::UnboundedSender<opacusr_client::session::Command>,
) {
    connect_viewer(addr, name)
        .await
        .expect("viewer must be admitted")
}

/// The `Connected` event's view-only flag.
async fn connected_view_only(events: &mut mpsc::UnboundedReceiver<ClientEvent>) -> bool {
    loop {
        match tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await
            .expect("viewer never got Connected in time")
            .expect("event stream closed before Connected")
        {
            ClientEvent::Connected { view_only, .. } => return view_only,
            _ => continue,
        }
    }
}

/// Wait until the census drops to `(total, controllers)` — the session
/// task releases its slot when the wire dies.
async fn wait_census(census: &SessionCensus, want: (usize, usize)) {
    for _ in 0..100 {
        if census.snapshot() == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "census never reached {want:?}; stuck at {:?}",
        census.snapshot()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_policy_refuses_the_second_viewer() {
    let (addr, census, _shutdown) = spawn_host_with_policy("single").await;

    let (mut a_events, _a_runner, _a_cmd) = admitted_viewer(&addr, "viewer-a").await;
    assert!(!connected_view_only(&mut a_events).await);
    assert_eq!(census.snapshot(), (1, 1));

    // The second viewer: authenticated, then refused with the policy
    // reason — the busy verdict rides SessionReject after the password
    // proof (the client surfaces it as the handshake error).
    let err = match SessionClient::connect_direct(
        &addr,
        SessionSettings {
            password: PASSWORD.into(),
            display_name: "viewer-b".into(),
            ..Default::default()
        },
    )
    .await
    {
        Err(e) => e,
        Ok(_) => panic!("second viewer must be refused under viewers = single"),
    };
    let text = format!("{err}");
    assert!(
        text.contains("host is busy — one viewer at a time"),
        "unexpected reject reason: {text}"
    );
    assert_eq!(census.snapshot(), (1, 1), "the refusal takes no slot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn observe_forces_extra_viewers_view_only_then_releases() {
    let (addr, census, _shutdown) = spawn_host_with_policy("observe").await;

    let (mut a_events, a_runner, _a_cmd) = admitted_viewer(&addr, "viewer-a").await;
    assert!(
        !connected_view_only(&mut a_events).await,
        "the first viewer keeps full control"
    );

    let (mut b_events, _b_runner, _b_cmd) = connect_viewer(&addr, "viewer-b")
        .await
        .expect("the observer must be admitted");
    assert!(
        connected_view_only(&mut b_events).await,
        "the extra viewer must be FORCED view-only under the observation policy"
    );
    assert_eq!(census.snapshot(), (2, 1));

    // The controller leaves: its slot AND the controller slot free up,
    // so the next viewer wins full control again.
    a_runner.abort();
    wait_census(&census, (1, 0)).await;

    let (mut c_events, _c_runner, _c_cmd) = admitted_viewer(&addr, "viewer-c").await;
    assert!(
        !connected_view_only(&mut c_events).await,
        "with the controller gone the next viewer controls again"
    );
    assert_eq!(census.snapshot(), (2, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_policy_counts_toward_the_cap() {
    let (addr, census, _shutdown) = spawn_host_with_policy("multi=2").await;

    let (mut a_events, _a_runner, _a_cmd) = admitted_viewer(&addr, "viewer-a").await;
    assert!(!connected_view_only(&mut a_events).await);
    let (mut b_events, _b_runner, _b_cmd) = admitted_viewer(&addr, "viewer-b").await;
    assert!(!connected_view_only(&mut b_events).await);
    assert_eq!(census.snapshot(), (2, 2));

    // The cap counts SESSIONS, not controllers: the third viewer is
    // refused even though both live sessions are view-capable.
    let err = match SessionClient::connect_direct(
        &addr,
        SessionSettings {
            password: PASSWORD.into(),
            display_name: "viewer-c".into(),
            ..Default::default()
        },
    )
    .await
    {
        Err(e) => e,
        Ok(_) => panic!("third viewer must be refused under viewers = multi=2"),
    };
    let text = format!("{err}");
    assert!(
        text.contains("viewer limit reached (2)"),
        "unexpected reject reason: {text}"
    );
    assert_eq!(census.snapshot(), (2, 2));
}
