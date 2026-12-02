//! Multi-node end-to-end (M3 Server v2): TWO signaling nodes over ONE
//! shared in-process directory, a real mesh link between them, and the
//! full relay-fallback flow across the cluster.
//!
//! The scenario is the one a two-node deployment produces in the wild:
//! the HOST registers on node B, the VIEWER connects to node A. The
//! directory makes the cluster look like one registry:
//!
//! * `RequestSession` travels A → B over the mesh (with the origin's
//!   PeerInfo, so `SessionIncoming` carries the viewer's platform);
//! * the WebRTC SDP blobs route back B → A the same way (they are
//!   opaque `PeerSend` payloads to the nodes);
//! * the relay ticket is minted by the HOST's node (B) and BOTH peers
//!   dial B's relay — the ticket address travels inside `RelayUse`;
//! * after the host disconnects, the directory entry goes with it and
//!   the next request honestly reports «peer offline».

use std::sync::Arc;
use std::time::Duration;

use opacusr_proto::signal::*;
use opacusr_proto::Platform;
use opacusr_server::directory::{Directory, MemoryDirectory};
use opacusr_server::{serve, AppState, NodeInfo};
use opacusr_transport::signaling::SignalingClient;

const SECRET: &str = "mesh-test-secret";

/// One shared subscriber so `--nocapture` shows the server's own
/// diagnostics (the binary installs one; tests must too).
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "debug,opacusr=debug".into()),
        )
        .with_test_writer()
        .try_init();
}

/// How the node publishes its mesh URL into the shared directory.
enum MeshUrl {
    /// Empty public_url — a NAT'd node that dials others first.
    None,
    /// `ws://127.0.0.1:<real listener port>` (the test analog of a
    /// configured OPACUSR_PUBLIC_URL).
    Auto,
    /// An explicit URL string.
    Explicit(String),
}

/// Start one NODE of the cluster on its own listeners, publishing
/// itself into the shared directory with its REAL listener URL BEFORE
/// serve() runs (serve re-announces the same info on the janitor
/// cadence — a startup announce without a race with the config).
async fn start_node(
    dir: Arc<MemoryDirectory>,
    node_id: &str,
    region: &str,
    mesh_url: MeshUrl,
    relay_host: String,
) -> (u16, u16) {
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http.local_addr().unwrap().port();
    let relay_port = relay.local_addr().unwrap().port();
    let public_url = match mesh_url {
        MeshUrl::None => String::new(),
        MeshUrl::Auto => format!("ws://127.0.0.1:{http_port}"),
        MeshUrl::Explicit(u) => u,
    };
    let info = NodeInfo {
        id: node_id.to_string(),
        region: region.to_string(),
        public_url,
        relay_host,
    };
    dir.upsert_node(&info, Duration::from_secs(300))
        .await
        .unwrap();
    let state = Arc::new(AppState::with_cluster(
        relay_port,
        opacusr_server::Limits::permissive(),
        None,
        info,
        relay_port,
        Some(SECRET.to_string()),
        Vec::new(),
        dir,
    ));
    tokio::spawn(async move {
        serve(http, relay, state).await.unwrap();
    });
    (http_port, relay_port)
}

async fn client(port: u16, is_agent: bool, name: &str) -> (SignalingClient, Welcome) {
    let mut c = SignalingClient::connect(&format!("ws://127.0.0.1:{port}/signal"))
        .await
        .unwrap();
    c.send(&SignalMessage::Register(Register {
        platform: Platform::Linux,
        display_name: name.into(),
        is_agent,
        unattended: false,
        requested_id: None,
        key_fp: None,
    }))
    .await
    .unwrap();
    match c.recv().await.unwrap() {
        SignalMessage::Welcome(w) => (c, w),
        other => panic!("expected Welcome, got {other:?}"),
    }
}

/// Host half: dial, write the payload EARLY (it sits in the socket
/// buffer until the server pairs the two connections), then block until
/// the viewer's LATE write arrives — the socket must stay open while
/// the other half reads, or its close would cut the peer's pipe short.
async fn relay_host_leg(addr: &str, ticket: [u8; 16]) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    eprintln!("LEG: host dialing {addr} ticket={ticket:02x?}");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    eprintln!("LEG: host connected");
    let mut preamble = Vec::with_capacity(17);
    preamble.extend_from_slice(&ticket);
    preamble.push(1); // role host
    s.write_all(&preamble).await.unwrap();
    s.write_all(b"host-hello").await.unwrap();
    eprintln!("LEG: host wrote preamble+hello");
    let mut buf = [0u8; 11];
    if let Err(e) = s.read_exact(&mut buf).await {
        panic!("host leg read_exact: {e}");
    }
    eprintln!("STEP: host leg done");
    buf.to_vec()
}

/// Viewer half: dial, READ the host's early payload first (it arrives
/// the moment the server pairs the legs), then answer — the exact
/// write/read order the real clients play.
async fn relay_viewer_leg(addr: &str, ticket: [u8; 16]) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    eprintln!("LEG: viewer dialing {addr} ticket={ticket:02x?}");
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    eprintln!("LEG: viewer connected");
    let mut preamble = Vec::with_capacity(17);
    preamble.extend_from_slice(&ticket);
    preamble.push(0); // role viewer
    s.write_all(&preamble).await.unwrap();
    eprintln!("LEG: viewer wrote preamble");
    let mut buf = [0u8; 10]; // receives the host's "host-hello"
    if let Err(e) = s.read_exact(&mut buf).await {
        panic!("viewer leg read_exact: {e}");
    }
    s.write_all(b"viewer-ping").await.unwrap();
    eprintln!("STEP: viewer leg done");
    buf.to_vec()
}

#[tokio::test]
async fn two_nodes_route_signaling_and_relay_tickets_across_the_mesh() {
    init_tracing();
    let dir = Arc::new(MemoryDirectory::default());

    // Node B: the host's home, reachable for mesh dials.
    let (b_http, b_relay) = start_node(
        dir.clone(),
        "node-b",
        "eu-central",
        MeshUrl::Auto,
        "relay-b.example.org".into(),
    )
    .await;

    // Node A: the viewer's entry point, another region, NAT'd (dials
    // others, is not dialed).
    let (a_http, _a_relay) =
        start_node(dir, "node-a", "us-east", MeshUrl::None, String::new()).await;

    // The host lives on node B, the viewer on node A.
    let (mut host, host_w) = client(b_http, true, "host").await;
    let (mut viewer, viewer_w) = client(a_http, false, "viewer").await;
    assert_ne!(host_w.id, viewer_w.id);

    // 1) Viewer asks for a session — the request crosses the mesh (the
    // first forwarded message dials node B's /node lazily).
    viewer
        .send(&SignalMessage::RequestSession(RequestSession {
            peer: host_w.id,
            display_name: "remote viewer".into(),
        }))
        .await
        .unwrap();
    match host.recv().await.unwrap() {
        SignalMessage::SessionIncoming(s) => {
            assert_eq!(s.from, viewer_w.id, "the original peer id survives the hop");
            assert_eq!(s.display_name, "remote viewer");
            assert_eq!(
                s.platform,
                Platform::Linux,
                "origin info rides the envelope"
            );
        }
        other => panic!("expected SessionIncoming via mesh, got {other:?}"),
    }

    // 2) Host accepts — the answer crosses the mesh back (B routes via
    // its INBOUND link from A; A's public_url is empty, B cannot dial
    // it, so this proves inbound links are usable as senders).
    host.send(&SignalMessage::PeerSend(PeerSend {
        to: viewer_w.id,
        payload: PeerPayload::Accept,
    }))
    .await
    .unwrap();
    match viewer.recv().await.unwrap() {
        SignalMessage::PeerRecv(p) => {
            assert_eq!(p.from, host_w.id);
            assert!(matches!(p.payload, PeerPayload::Accept));
        }
        other => panic!("expected PeerRecv(Accept) via mesh, got {other:?}"),
    }

    // 3) WebRTC-style SDP round trip through the mesh (opaque payload).
    host.send(&SignalMessage::PeerSend(PeerSend {
        to: viewer_w.id,
        payload: PeerPayload::SdpAnswer {
            sdp: "v0 answer".into(),
        },
    }))
    .await
    .unwrap();
    match viewer.recv().await.unwrap() {
        SignalMessage::PeerRecv(p) => match p.payload {
            PeerPayload::SdpAnswer { sdp } => assert_eq!(sdp, "v0 answer"),
            other => panic!("expected SdpAnswer, got {other:?}"),
        },
        other => panic!("expected PeerRecv(SdpAnswer), got {other:?}"),
    }

    // 4) The relay fallback across the cluster — the fixed client flow
    // with the test playing the agent half: the viewer asks to
    // allocate (zero ticket crosses the mesh), the host allocates on
    // ITS node (RelayAlloc), node B mints a ticket bound to B's
    // advertised relay, the echo carries host+port back to the viewer.
    viewer
        .send(&SignalMessage::PeerSend(PeerSend {
            to: host_w.id,
            payload: PeerPayload::RelayUse {
                ticket: [0u8; 16],
                port: 0,
                host: String::new(),
            },
        }))
        .await
        .unwrap();
    match host.recv().await.unwrap() {
        SignalMessage::PeerRecv(p) => match p.payload {
            PeerPayload::RelayUse { ticket, port, .. } => {
                assert_eq!(ticket, [0u8; 16], "the request rides the zero ticket");
                assert_eq!(port, 0);
            }
            other => panic!("expected the allocate request, got {other:?}"),
        },
        other => panic!("expected PeerRecv(RelayUse request), got {other:?}"),
    }
    host.send(&SignalMessage::RelayAlloc(
        opacusr_proto::signal::RelayAlloc,
    ))
    .await
    .unwrap();
    let minted = match host.recv().await.unwrap() {
        SignalMessage::RelayTicket(t) => t,
        other => panic!("expected RelayTicket from node B, got {other:?}"),
    };
    assert_eq!(
        minted.port, b_relay,
        "the ticket carries node B's relay port"
    );
    assert_eq!(
        minted.host, "relay-b.example.org",
        "the advertised host travels inside the ticket"
    );
    host.send(&SignalMessage::PeerSend(PeerSend {
        to: viewer_w.id,
        payload: PeerPayload::RelayUse {
            ticket: minted.ticket,
            port: minted.port,
            host: minted.host.clone(),
        },
    }))
    .await
    .unwrap();
    match viewer.recv().await.unwrap() {
        SignalMessage::PeerRecv(p) => match p.payload {
            PeerPayload::RelayUse {
                ticket,
                port,
                host: h,
            } => {
                assert_ne!(ticket, [0u8; 16], "the minted ticket reaches the viewer");
                assert_eq!(port, b_relay);
                assert_eq!(h, "relay-b.example.org", "the viewer learns node B's relay");
            }
            other => panic!("expected the minted RelayUse echo, got {other:?}"),
        },
        other => panic!("expected PeerRecv(RelayUse echo), got {other:?}"),
    }

    // 5) Host disconnects → directory entry dropped → the next request
    // fails honestly (the mesh delivers the verdict back to A).
    drop(host);
    tokio::time::sleep(Duration::from_millis(300)).await;
    viewer
        .send(&SignalMessage::RequestSession(RequestSession {
            peer: host_w.id,
            display_name: "again".into(),
        }))
        .await
        .unwrap();
    match viewer.recv().await.unwrap() {
        SignalMessage::SessionFailed(f) => {
            assert_eq!(f.peer, host_w.id);
            assert!(f.reason.contains("offline"), "honest reason: {}", f.reason);
        }
        other => panic!("expected SessionFailed after the host left, got {other:?}"),
    }
}

#[tokio::test]
async fn relay_pipe_runs_on_the_host_node_with_both_halves() {
    init_tracing();
    let dir = Arc::new(MemoryDirectory::default());
    let (b_http, b_relay) = start_node(
        dir.clone(),
        "node-b",
        "eu-central",
        MeshUrl::Auto,
        "relay-b.example.org".into(),
    )
    .await;
    let (a_http, _a_relay) =
        start_node(dir, "node-a", "us-east", MeshUrl::None, String::new()).await;

    let (mut host, host_w) = client(b_http, true, "host").await;
    let (mut viewer, viewer_w) = client(a_http, false, "viewer").await;

    // Request → accept through the mesh (A dials B lazily on the first
    // forwarded message).
    viewer
        .send(&SignalMessage::RequestSession(RequestSession {
            peer: host_w.id,
            display_name: "v".into(),
        }))
        .await
        .unwrap();
    let _incoming = host.recv().await.unwrap();
    eprintln!("STEP: request delivered via mesh");
    host.send(&SignalMessage::PeerSend(PeerSend {
        to: viewer_w.id,
        payload: PeerPayload::Accept,
    }))
    .await
    .unwrap();
    eprintln!("STEP: accept sent");
    let _accept = viewer.recv().await.unwrap();
    eprintln!("STEP: accept received");

    // The full host-driven relay flow: viewer RelayUse{0} → host
    // RelayAlloc → RelayTicket{host,port} → echo RelayUse{ticket,port,
    // host} → both dial the advertised relay.
    viewer
        .send(&SignalMessage::PeerSend(PeerSend {
            to: host_w.id,
            payload: PeerPayload::RelayUse {
                ticket: [0u8; 16],
                port: 0,
                host: String::new(),
            },
        }))
        .await
        .unwrap();
    let _request = host.recv().await.unwrap();
    eprintln!("STEP: relay request via mesh");
    eprintln!("STEP: sending RelayAlloc");
    host.send(&SignalMessage::RelayAlloc(
        opacusr_proto::signal::RelayAlloc,
    ))
    .await
    .unwrap();
    eprintln!("STEP: RelayAlloc sent, awaiting ticket (3s timeout)");
    let minted = match tokio::time::timeout(Duration::from_secs(3), host.recv()).await {
        Ok(Ok(SignalMessage::RelayTicket(t))) => t,
        Ok(Ok(other)) => panic!("expected RelayTicket, got {other:?}"),
        Ok(Err(e)) => panic!("recv error: {e}"),
        Err(_) => panic!("RelayTicket never arrived"),
    };
    eprintln!("STEP: ticket received");
    assert_eq!(minted.port, b_relay);
    assert_eq!(minted.host, "relay-b.example.org");
    host.send(&SignalMessage::PeerSend(PeerSend {
        to: viewer_w.id,
        payload: PeerPayload::RelayUse {
            ticket: minted.ticket,
            port: minted.port,
            host: minted.host.clone(),
        },
    }))
    .await
    .unwrap();
    eprintln!("STEP: echo sent");
    let (ticket, port) = match tokio::time::timeout(Duration::from_secs(5), viewer.recv()).await {
        Ok(Ok(SignalMessage::PeerRecv(p))) => match p.payload {
            PeerPayload::RelayUse { ticket, port, .. } => (ticket, port),
            other => panic!("expected RelayUse echo, got {other:?}"),
        },
        Ok(Ok(other)) => panic!("expected PeerRecv, got {other:?}"),
        Ok(Err(e)) => panic!("viewer recv error: {e}"),
        Err(_) => panic!("echo never arrived at the viewer"),
    };
    eprintln!("STEP: echo received by viewer");
    assert_eq!(port, b_relay);

    // The raw halves dial node B's relay listener by its loopback
    // address (a real client resolves the advertised host name; the
    // PAIRING is what this test proves).
    let addr = format!("127.0.0.1:{port}");
    let host_task = tokio::spawn(async move { relay_host_leg(&addr, ticket).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let viewer_addr = format!("127.0.0.1:{port}");
    let viewer_task = tokio::spawn(async move { relay_viewer_leg(&viewer_addr, ticket).await });
    let back = host_task
        .await
        .unwrap_or_else(|e| panic!("host leg: {e:?}"));
    assert_eq!(back, b"viewer-ping");
    let got = viewer_task
        .await
        .unwrap_or_else(|e| panic!("viewer leg: {e:?}"));
    assert_eq!(got, b"host-hello");
    let _ = (&mut viewer, &mut host, b_http);
}

#[tokio::test]
async fn cluster_listing_exposes_region_routing_info() {
    let dir = Arc::new(MemoryDirectory::default());
    let (a_http, _) = start_node(
        dir.clone(),
        "node-a",
        "us-east",
        MeshUrl::None,
        String::new(),
    )
    .await;
    let (b_http, _) = start_node(
        dir,
        "node-b",
        "eu-central",
        MeshUrl::Explicit("ws://127.0.0.1:59999".into()),
        "relay-b.example.org".into(),
    )
    .await;

    let text = http_get(a_http, "/nodes", None).await;
    assert!(text.contains("node-b"), "directory lists B: {text}");
    assert!(text.contains("eu-central"), "region exposed: {text}");
    let text = http_get(b_http, "/nodes", None).await;
    assert!(
        text.contains("node-a"),
        "directory lists A on any node: {text}"
    );
    assert!(text.contains("us-east"), "region of A exposed: {text}");
}

/// The mesh refuses a link with a WRONG secret (constant-time digest
/// check) and refuses to serve `/node` at all when no secret is set.
#[tokio::test]
async fn node_route_auth_and_disable() {
    let dir = Arc::new(MemoryDirectory::default());
    // A node WITHOUT a secret: the route is 503.
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let open_port = http.local_addr().unwrap().port();
    let state = Arc::new(AppState::with_cluster(
        relay.local_addr().unwrap().port(),
        opacusr_server::Limits::permissive(),
        None,
        NodeInfo {
            id: "open".into(),
            region: "r".into(),
            public_url: String::new(),
            relay_host: String::new(),
        },
        0,
        None, // no secret
        Vec::new(),
        dir,
    ));
    tokio::spawn(async move { serve(http, relay, state).await.unwrap() });
    let body = http_get(open_port, "/node", None).await;
    assert!(
        body.contains("503"),
        "no-secret node must refuse the mesh route: {body}"
    );

    // A node WITH a secret rejects a wrong one.
    let (sec_http, _) = start_node(
        Arc::new(MemoryDirectory::default()),
        "guarded",
        "r",
        MeshUrl::None,
        String::new(),
    )
    .await;
    let body = http_get(
        sec_http,
        "/node",
        Some("Bearer 0000000000000000000000000000000000000000000000000000000000000000"),
    )
    .await;
    assert!(
        body.contains("401"),
        "wrong secret must be rejected: {body}"
    );
}

/// Minimal raw HTTP client. For `/node` the WebSocket upgrade headers
/// are REQUIRED — the axum `WebSocketUpgrade` extractor rejects plain
/// GETs before the handler body (and its 503/401) can run.
async fn http_get(port: u16, path: &str, auth: Option<&str>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let auth_line = auth
        .map(|a| format!("authorization: {a}\r\n"))
        .unwrap_or_default();
    let (upgrade, conn) = if path == "/node" {
        (
            "upgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n",
            "connection: upgrade\r\n",
        )
    } else {
        ("", "connection: close\r\n")
    };
    s.write_all(
        format!("GET {path} HTTP/1.1\r\nhost: t\r\n{auth_line}{upgrade}{conn}\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut buf = Vec::new();
    // An upgrade-shaped request that gets a plain HTTP error (503/401)
    // comes back on a connection the server keeps open (keep-alive) —
    // read_to_end would never see EOF, so bound the read and parse what
    // arrived (the status line is in the first segment).
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), s.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}
