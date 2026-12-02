//! Admin dashboard (M3 — session/relay dashboards): the HTML shell,
//! the token gate and a live snapshot around a REAL relay pair.

use std::sync::Arc;

use opacusr_server::AppState;

const TOKEN: &str = "dashboard-test-token";

/// Start the server on loopback with an optional admin token; returns
/// the HTTP address and the state handle (for direct registry/relay
/// seeding).
async fn start_server(token: Option<&str>) -> (std::net::SocketAddr, Arc<AppState>) {
    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = http.local_addr().unwrap();
    let state = Arc::new(
        AppState::new(relay.local_addr().unwrap().port())
            .with_admin_token(token.map(str::to_string)),
    );
    let st = state.clone();
    tokio::spawn(async move {
        opacusr_server::serve(http, relay, st).await.unwrap();
    });
    (addr, state)
}

/// Raw HTTP GET; returns (status, content-type, body).
async fn get(addr: std::net::SocketAddr, path: &str, auth: Option<&str>) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: Bearer {a}\r\n"));
    }
    req.push_str("\r\n");
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    sock.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let ctype = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
        .unwrap_or("")
        .to_ascii_lowercase();
    (status, ctype, body.to_string())
}

#[tokio::test]
async fn admin_page_is_a_data_free_html_shell() {
    let (addr, _state) = start_server(Some(TOKEN)).await;
    // The page itself carries no snapshot data and stays reachable
    // WITHOUT the token — all data flows through the guarded JSON.
    let (status, ctype, body) = get(addr, "/admin", None).await;
    assert_eq!(status, 200);
    assert!(ctype.contains("text/html"), "{ctype}");
    assert!(body.contains("админ-панель"), "missing title: {body}");
    assert!(!body.contains(TOKEN), "the token must never be embedded");
    // The shell names JS fields (p.info.display_name) but carries no
    // snapshot DATA.
    assert!(!body.contains("\"peers\":"));
    assert!(!body.contains("\"node\":{"));
}

#[tokio::test]
async fn snapshot_is_token_gated_and_json() {
    let (addr, _state) = start_server(Some(TOKEN)).await;
    let (status, _, _) = get(addr, "/admin/snapshot", None).await;
    assert_eq!(status, 401, "no token must be refused");
    let (status, _, _) = get(addr, "/admin/snapshot", Some("wrong-token")).await;
    assert_eq!(status, 401, "a wrong token must be refused");
    let (status, ctype, body) = get(addr, "/admin/snapshot", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert!(ctype.contains("application/json"), "{ctype}");
    let v: serde_json::Value =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("bad JSON ({e}): {body}"));
    assert_eq!(v["node"]["id"], "single");
    assert_eq!(v["node"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(v["peers"].is_array());
    assert!(v["relay"]["pipes"].is_array());
    assert!(v["relay"]["pending"].is_array());
    assert!(v["counters"]["upgrades"].is_u64());
}

#[tokio::test]
async fn snapshot_open_when_no_token_configured() {
    let (addr, _state) = start_server(None).await;
    let (status, _, body) = get(addr, "/admin/snapshot", None).await;
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["peers"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn snapshot_reflects_registry_and_relay() {
    let (addr, state) = start_server(Some(TOKEN)).await;

    // Two registered peers straight through the registry.
    let info = |name: &str| opacusr_server::PeerInfo {
        platform: opacusr_proto::Platform::Linux,
        display_name: name.to_string(),
        is_agent: true,
        unattended: false,
    };
    let (id1, _rx1, g1) = state
        .registry
        .register(info("host-machine"), None, Some("fp-dash-1"), 16)
        .unwrap();
    let (id2, _rx2, g2) = state
        .registry
        .register(info("viewer-machine"), None, Some("fp-dash-2"), 16)
        .unwrap();
    assert_ne!(id1, id2);

    // An unpaired relay ticket owned by the viewer.
    let ticket = state.relay.alloc(id2).unwrap();

    let (status, _, body) = get(addr, "/admin/snapshot", Some(TOKEN)).await;
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let peers = v["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 2, "{v}");
    let names: Vec<&str> = peers
        .iter()
        .map(|p| p["info"]["display_name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"host-machine"), "{names:?}");
    assert!(names.contains(&"viewer-machine"), "{names:?}");
    let host_entry = peers
        .iter()
        .find(|p| p["info"]["display_name"] == "host-machine")
        .unwrap();
    assert_eq!(host_entry["info"]["platform"], "Linux");
    assert_eq!(host_entry["info"]["is_agent"], true);
    assert_eq!(host_entry["idle_secs"], 0);
    assert_eq!(host_entry["connected_secs"], 0);
    // The pending ticket: owner + neither role dialed yet.
    let pending = v["relay"]["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "{v}");
    assert_eq!(pending[0]["owner"], id2);
    assert_eq!(pending[0]["has_viewer"], false);
    assert_eq!(pending[0]["has_host"], false);
    assert_eq!(v["relay"]["tickets_total"], 1);

    // Complete the pair with real TCP connections (viewer role byte 0,
    // host role byte 1) and push bytes both ways; both ends HOLD their
    // sockets so the live pipe is deterministically present, then the
    // record disappears once both sides close.
    let relay_port = state.relay_port;
    let host_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", relay_port))
            .await
            .unwrap();
        let mut preamble = Vec::with_capacity(17);
        preamble.extend_from_slice(&ticket);
        preamble.push(1u8); // host role
        s.write_all(&preamble).await.unwrap();
        s.write_all(b"ping-from-host").await.unwrap();
        let mut buf = [0u8; 4]; // the viewer's "pong"
        s.read_exact(&mut buf).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        buf
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let viewer_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", relay_port))
            .await
            .unwrap();
        let mut preamble = Vec::with_capacity(17);
        preamble.extend_from_slice(&ticket);
        preamble.push(0u8); // viewer role
        s.write_all(&preamble).await.unwrap();
        let mut buf = vec![0u8; 14]; // the host's "ping-from-host"
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(b"pong").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        buf
    });

    // Both directions delivered: h2v ≥ 14 bytes (host's ping), v2h ≥ 4
    // bytes (viewer's pong). The counters update when the relay's copy
    // tasks poll-read — strictly before the far side's read returns —
    // so poll the snapshot until BOTH thresholds hold; the tasks hold
    // their sockets for 800 ms after their IO, giving the poll loop a
    // generous window while the pipe is deterministically live.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (status, _, body) = get(addr, "/admin/snapshot", Some(TOKEN)).await;
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pipes = v["relay"]["pipes"].as_array().unwrap();
        // All conditions together: the ticket paired (1), left the
        // pending list, and the live pipe surfaced with both byte
        // counts above their thresholds. Before the viewer's preamble
        // lands (pairing takes a moment) paired_total is 0 and pending
        // is 1 — the strict asserts belong to the BREAK condition, not
        // to every poll.
        if v["relay"]["paired_total"].as_u64().unwrap() == 1
            && v["relay"]["pending"].as_array().unwrap().is_empty()
            && pipes.len() == 1
            && pipes[0]["to_viewer_bytes"].as_u64().unwrap() >= 14
            && pipes[0]["to_host_bytes"].as_u64().unwrap() >= 4
        {
            assert!(pipes[0]["id"].is_u64());
            assert!(
                v["relay"]["bytes_total"].as_u64().unwrap() >= 18,
                "lifetime relay bytes: {v}"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the live pipe never surfaced with both byte counts: {v}"
        );
    }

    // Both sockets dropped when the tasks returned — the pipe record
    // removes itself once both copy directions hit EOF.
    let _ = host_task.await.unwrap();
    let _ = viewer_task.await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let (status, _, body) = get(addr, "/admin/snapshot", Some(TOKEN)).await;
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        v["relay"]["pipes"].as_array().unwrap().is_empty(),
        "the pipe record must remove itself after both sides close: {v}"
    );
    assert_eq!(
        v["counters"]["peers"], 0,
        "direct registry seeding never bumps the WS counters"
    );

    // Cleanup the registry (the receivers must stay alive until here).
    assert!(state.registry.unregister(id1, g1));
    assert!(state.registry.unregister(id2, g2));
}
