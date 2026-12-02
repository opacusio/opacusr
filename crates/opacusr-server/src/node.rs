//! Node-to-node mesh: how two signaling servers of one deployment route
//! signaling to each other's peers (M3 Server v2).
//!
//! Every pair of nodes that needs to talk holds one WebSocket link
//! (`/node` route) authenticated with the deployment's shared secret
//! (`OPACUSR_NODE_SECRET`; a node without the secret refuses all mesh
//! links — the route is 503 and outbound connects never start). The link
//! carries bincode [`NodeMessage`]s:
//!
//! * `Hello` — identity handshake right after the upgrade (node id +
//!   mesh protocol version, mismatched versions close the link);
//! * `Forward` — «deliver this client-signaling message to the peer
//!   whose home node you are»; the receiver delivers through its LOCAL
//!   registry and, on failure, answers `DeliverFailed` on the same link;
//! * `DeliverFailed` — the answer that lets the forwarding node report
//!   «peer offline» to its own viewer instead of a silent black hole.
//!
//! Links are lazy and self-healing: the janitor scans the directory
//! every heartbeat and dials any live node without a link (configured
//! `OPACUSR_NODES` URLs first, directory-discovered ones after — that is
//! how a cluster scales by just starting another node). A duplicate
//! connection to an already-linked node still pumps its reads but does
//! not become the outbound sender (first link wins; unregister is
//! pointer-guarded so a duplicate's teardown never evicts the winner).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use opacusr_proto::framing::bincode_config;
use opacusr_proto::{PeerId, SignalMessage};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::{AppState, PeerInfo};

/// Mesh wire version — a node refusing a mismatched link is honest
/// (bincode of a foreign enum could decode into nonsense).
pub const NODE_PROTO: u32 = 1;

/// Hard cap for one mesh frame (SDP payloads ride inside PeerSend; the
/// signaling route already caps peer payloads at 512 KiB + envelope).
const MAX_NODE_FRAME: usize = 1024 * 1024;

/// Bounded window for the forward → deliver → reply round trip. The
/// peers' actual answer travels peer-to-peer and has its own budgets.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a mesh connection may stay silent after the upgrade before
/// it must produce `Hello` (slowloris guard, same as `/signal`).
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Outbound queue depth per mesh link: a stalled node must not grow the
/// forwarder's memory (same reasoning as the per-peer registry queue).
const LINK_QUEUE_DEPTH: usize = 1024;

/// Server → server mesh frame (bincode over the `/node` WebSocket).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum NodeMessage {
    /// First frame both ways after the upgrade.
    Hello { node_id: String, proto: u32 },
    /// Deliver `msg` (an encapsulated client-signaling message) to the
    /// local peer `to` whose home node this link leads to. `from_peer` /
    /// `origin` describe the ORIGINAL sender (who may live on the
    /// forwarding node) — `SessionIncoming` needs the origin's platform
    /// exactly as a direct delivery would.
    Forward {
        id: u64,
        to: PeerId,
        from_peer: PeerId,
        origin: PeerInfo,
        msg: SignalMessage,
    },
    /// The receiving node could not deliver `Forward#id`; `reason` is
    /// the human-readable registry error the forwarding node surfaces
    /// to its own client (SessionFailed / Error per message shape).
    DeliverFailed { id: u64, reason: String },
    /// The receiving node ACCEPTED `Forward#id` into its local registry
    /// (the peers' actual answer travels separately). The verdicts are
    /// explicit — a silent success would leave the forwarder guessing
    /// until its timeout.
    Delivered { id: u64 },
}

fn encode_node(msg: &NodeMessage) -> Result<Vec<u8>, String> {
    bincode::serde::encode_to_vec(msg, bincode_config())
        .map_err(|e| format!("node frame encode: {e}"))
}

fn decode_node(bytes: &[u8]) -> Result<NodeMessage, String> {
    bincode::serde::decode_from_slice(bytes, bincode_config())
        .map(|(m, _)| m)
        .map_err(|e| format!("node frame decode: {e}"))
}

/// One live mesh connection: the outbound queue + the pending-forward
/// table its own reader resolves. Shared between the connection task and
/// every caller forwarding through the links table.
struct LinkHandle {
    /// Outbound queue: forwarders clone the Sender; the Receiver lives
    /// ONLY in the connection task that pumps the socket.
    tx: mpsc::Sender<NodeMessage>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<(), String>>>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl LinkHandle {
    /// (handle, inbound half of the queue for the connection task).
    fn new() -> (Arc<Self>, mpsc::Receiver<NodeMessage>) {
        let (tx, rx) = mpsc::channel(LINK_QUEUE_DEPTH);
        (
            Arc::new(Self {
                tx,
                pending: Mutex::new(HashMap::new()),
                next_id: std::sync::atomic::AtomicU64::new(1),
            }),
            rx,
        )
    }

    /// Queue a forward and wait (bounded) for the delivery verdict.
    /// `Ok` = the remote node accepted it into its local registry (the
    /// peer-to-peer answer travels separately); `Err` = honest reason.
    async fn forward(
        &self,
        to: PeerId,
        from_peer: PeerId,
        origin: PeerInfo,
        msg: SignalMessage,
    ) -> Result<(), String> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, reply_tx);
        let frame = NodeMessage::Forward {
            id,
            to,
            from_peer,
            origin,
            msg,
        };
        if self.tx.send(frame).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("mesh link is down".into());
        }
        match tokio::time::timeout(FORWARD_TIMEOUT, reply_rx).await {
            Ok(Ok(verdict)) => verdict,
            // The link task died mid-forward: fail every waiter, this
            // one included.
            Ok(Err(_recv)) => {
                self.pending.lock().unwrap().remove(&id);
                Err("mesh link dropped mid-forward".into())
            }
            Err(_timeout) => {
                // The entry must not linger — a late reply finds no
                // waiter.
                self.pending.lock().unwrap().remove(&id);
                Err("mesh delivery timed out".into())
            }
        }
    }

    /// Reader-side: resolve a pending forward (both verdicts).
    fn resolve(&self, id: u64, outcome: Result<(), String>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(outcome);
        }
    }

    /// Reader-side teardown: everything still pending fails.
    fn fail_all(&self, reason: &str) {
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    }
}

/// The node's link table, keyed by the ANNOUNCED node id — the Hello,
/// not the configured URL, is authoritative (one `ws://host` may front
/// several nodes behind the same address).
#[derive(Default)]
pub struct NodeMesh {
    links: Mutex<HashMap<String, Arc<LinkHandle>>>,
}

impl NodeMesh {
    pub fn new() -> Self {
        Self::default()
    }

    /// Make `handle` the outbound link for `node_id` unless one exists.
    fn register(&self, node_id: &str, handle: Arc<LinkHandle>) -> bool {
        let mut links = self.links.lock().unwrap();
        if links.contains_key(node_id) {
            return false;
        }
        links.insert(node_id.to_string(), handle);
        true
    }

    /// Remove the link if THIS handle is still the registered one (a
    /// newer connection may have taken over the slot).
    fn unregister(&self, node_id: &str, handle: &Arc<LinkHandle>) {
        let mut links = self.links.lock().unwrap();
        if links.get(node_id).is_some_and(|h| Arc::ptr_eq(h, handle)) {
            links.remove(node_id);
        }
    }

    fn link_of(&self, node_id: &str) -> Option<Arc<LinkHandle>> {
        self.links.lock().unwrap().get(node_id).cloned()
    }

    fn has_link(&self, node_id: &str) -> bool {
        self.links.lock().unwrap().contains_key(node_id)
    }

    /// Number of registered outbound links (the `node_links` gauge).
    pub fn link_count(&self) -> usize {
        self.links.lock().unwrap().len()
    }
}

/// Refresh the `node_links` gauge from the link table.
fn sync_links_gauge(state: &AppState) {
    state.metrics.node_links.store(
        state.mesh.link_count() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Route one client-signaling message to the node whose directory entry
/// claims the peer. Called by [`crate::dispatch`] when the peer is not
/// local; the caller maps the failure into the right message shape.
pub async fn forward(
    state: &Arc<AppState>,
    node_id: &str,
    to: PeerId,
    from_peer: PeerId,
    msg: SignalMessage,
    origin: PeerInfo,
) -> Result<(), String> {
    let handle = match state.mesh.link_of(node_id) {
        Some(h) => h,
        None => match connect_to(state, node_id).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(target: "opacusr", "mesh link to {node_id} failed: {e}");
                return Err(format!("node {node_id} unreachable"));
            }
        },
    };
    tracing::debug!(target: "opacusr", "mesh forward: node={node_id} to={to} from={from_peer}");
    handle.forward(to, from_peer, origin, msg).await
}

/// The OUTBOUND mesh link to a node discovered by id. The node's
/// `/node` URL comes from the directory (configured `OPACUSR_NODES`
/// URLs are probed by the janitor scan instead — see
/// [`spawn_mesh_connectors`]).
async fn connect_to(state: &Arc<AppState>, node_id: &str) -> Result<Arc<LinkHandle>, String> {
    if state.node_secret.is_none() {
        return Err("node mesh disabled (no OPACUSR_NODE_SECRET)".into());
    }
    let info = state
        .directory
        .nodes()
        .await
        .map_err(|e| format!("directory unavailable: {e}"))?
        .into_iter()
        .find(|n: &crate::directory::NodeInfo| n.id == node_id)
        .ok_or_else(|| format!("node {node_id} is not in the directory"))?;
    if info.public_url.is_empty() {
        return Err(format!("node {node_id} has no public mesh url"));
    }
    let (handle, rx, socket, announced) = dial(state, &info).await.map_err(|e| {
        tracing::warn!(target: "opacusr", "mesh dial {} failed: {e}", info.public_url);
        e
    })?;
    let _ = announced; // == info.id (verified inside dial)
    if state.mesh.register(&info.id, handle.clone()) {
        sync_links_gauge(state);
        tracing::info!(target: "opacusr", "mesh link established with node {}", info.id);
        let st = state.clone();
        tokio::spawn(run_connection(
            st,
            socket,
            info.id.clone(),
            handle.clone(),
            rx,
            true,
        ));
        Ok(handle)
    } else {
        // Another task won the slot; this connection is redundant —
        // drop it and use the winner's link.
        Ok(state
            .mesh
            .link_of(&info.id)
            .expect("the winner registered just now"))
    }
}

/// Dial `public_url/node` with the shared secret and complete the Hello
/// handshake. The announced node id is verified against `info.id` when
/// that one is non-empty (directory-driven dials), and returned either
/// way (configured-URL dials learn it here).
async fn dial_raw(
    state: &Arc<AppState>,
    secret: &str,
    url: &str,
) -> Result<
    (
        Arc<LinkHandle>,
        mpsc::Receiver<NodeMessage>,
        MeshSocket,
        String,
    ),
    String,
> {
    let full = format!("{}/node", url.trim_end_matches('/'));
    let full_copy = full.clone();
    let mut request = full
        .into_client_request()
        .map_err(|e| format!("bad mesh url {full_copy:?}: {e}"))?;
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", auth_digest(secret))
            .parse()
            .map_err(|_| "bad authorization header".to_string())?,
    );
    let (ws, _resp) =
        tokio::time::timeout(HELLO_TIMEOUT, tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| format!("mesh dial {full_copy} timed out"))?
            .map_err(|e| format!("mesh dial {full_copy} failed: {e}"))?;
    let mut ws = MeshSocket::Outbound(ws);
    // Announce, then verify the peer's Hello (version-checked).
    ws.send_node(&NodeMessage::Hello {
        node_id: state.node_info.id.clone(),
        proto: NODE_PROTO,
    })
    .await?;
    let node_id = match tokio::time::timeout(HELLO_TIMEOUT, ws.recv_node())
        .await
        .map_err(|_| format!("mesh hello from {full_copy} timed out"))?
    {
        Ok(Some(NodeMessage::Hello { node_id, proto })) => {
            if proto != NODE_PROTO {
                return Err(format!(
                    "peer at {full_copy} speaks mesh proto {proto}, we speak {NODE_PROTO}"
                ));
            }
            node_id
        }
        Ok(Some(_)) => return Err("expected mesh Hello".into()),
        Ok(None) => return Err("mesh peer closed before Hello".into()),
        Err(e) => return Err(format!("mesh hello read failed: {e}")),
    };
    let (handle, rx) = LinkHandle::new();
    Ok((handle, rx, ws, node_id))
}

/// Directory-driven dial: the announced id must match the directory
/// entry (a node fronting several ids behind one address would poison
/// routing otherwise).
async fn dial(
    state: &Arc<AppState>,
    info: &crate::directory::NodeInfo,
) -> Result<
    (
        Arc<LinkHandle>,
        mpsc::Receiver<NodeMessage>,
        MeshSocket,
        String,
    ),
    String,
> {
    let secret = state
        .node_secret
        .as_ref()
        .ok_or("node mesh disabled (no OPACUSR_NODE_SECRET)")?
        .clone();
    let (handle, rx, socket, node_id) = dial_raw(state, &secret, &info.public_url).await?;
    if !info.id.is_empty() && node_id != info.id {
        return Err(format!(
            "node at {} announced id {node_id}, directory says {}",
            info.public_url, info.id
        ));
    }
    Ok((handle, rx, socket, node_id))
}

/// SHA-256 of the secret — the route compares digests (constant-time
/// helper below), so the raw secret is never string-compared.
pub fn auth_digest(secret: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(secret.as_bytes());
    let out = h.finalize();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time equality over hex digests.
pub fn digest_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// The inbound `/node` handshake: expect `Hello` first (a mesh peer
/// that never announces is dropped like a `/signal` socket without a
/// Register).
pub async fn accept_inbound(state: Arc<AppState>, ws: axum::extract::ws::WebSocket) {
    let mut socket = MeshSocket::Inbound(ws);
    let hello = tokio::time::timeout(HELLO_TIMEOUT, socket.recv_node()).await;
    let Ok(Ok(Some(NodeMessage::Hello { node_id, proto }))) = hello else {
        socket.close().await;
        return;
    };
    if proto != NODE_PROTO || node_id == state.node_info.id {
        // Wrong mesh version, or talking to ourselves (misconfigured
        // loop) — refuse politely.
        socket.close().await;
        return;
    }
    // Answer with OUR identity — the dialing node's handshake waits
    // for it before the link goes live.
    if socket
        .send_node(&NodeMessage::Hello {
            node_id: state.node_info.id.clone(),
            proto: NODE_PROTO,
        })
        .await
        .is_err()
    {
        socket.close().await;
        return;
    }
    let (handle, rx) = LinkHandle::new();
    let registered = state.mesh.register(&node_id, handle.clone());
    sync_links_gauge(&state);
    if registered {
        tracing::info!(target: "opacusr", "mesh link accepted from node {node_id}");
    }
    run_connection(state, socket, node_id, handle, rx, registered).await;
}

/// The bidirectional pump for ONE mesh connection (inbound or outbound —
/// same code path): the socket's queue is the outbound direction, the
/// reader resolves `DeliverFailed` verdicts and serves `Forward` against
/// the local registry.
async fn run_connection(
    state: Arc<AppState>,
    mut socket: MeshSocket,
    node_id: String,
    handle: Arc<LinkHandle>,
    mut rx: mpsc::Receiver<NodeMessage>,
    registered: bool,
) {
    loop {
        tokio::select! {
            // Outbound: drain this connection's queue.
            queued = rx.recv() => {
                let Some(frame) = queued else { break };
                tracing::debug!(target: "opacusr", "pump: sending a queued frame");
                let Ok(bytes) = encode_node(&frame) else { break };
                if socket.send_binary(bytes).await.is_err() {
                    break;
                }
            }
            // Inbound: one mesh frame.
            frame = socket.next_frame() => {
                match frame {
                    Some(Ok(bytes)) => {
                        if bytes.len() > MAX_NODE_FRAME {
                            continue;
                        }
                        let Ok(msg) = decode_node(&bytes) else { continue };
                        match msg {
                            NodeMessage::Forward { id, to, from_peer, origin, msg } => {
                                tracing::debug!(target: "opacusr", "pump: received forward #{id} to={to}");
                                state.metrics.node_forwards.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                let outcome = crate::deliver_local(&state, from_peer, &origin, msg, to).await;
                                tracing::debug!(target: "opacusr", "pump: forward #{id} outcome ok={}", outcome.is_ok());
                                match outcome {
                                    Err(reason) => {
                                        state.metrics.node_forward_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        tracing::debug!(target: "opacusr", "mesh forward #{id} to {to} failed: {reason}");
                                        // Best-effort reply over THIS socket.
                                        let _ = handle.tx.try_send(NodeMessage::DeliverFailed {
                                            id,
                                            reason,
                                        });
                                    }
                                    Ok(()) => {
                                        // Explicit ack — the forwarder
                                        // must not wait out its timeout
                                        // on a success.
                                        let _ = handle.tx.try_send(NodeMessage::Delivered { id });
                                    }
                                }
                            }
                            NodeMessage::DeliverFailed { id, reason } => {
                                handle.resolve(id, Err(reason));
                            }
                            NodeMessage::Delivered { id } => {
                                handle.resolve(id, Ok(()));
                            }
                            NodeMessage::Hello { .. } => {}
                        }
                    }
                    Some(Err(())) | None => break,
                }
            }
        }
    }
    // Teardown: fail every pending forward, drop the link if we own it.
    handle.fail_all("mesh link closed");
    if registered {
        state.mesh.unregister(&node_id, &handle);
    }
    sync_links_gauge(&state);
    socket.close().await;
    tracing::info!(target: "opacusr", "mesh link with node {node_id} closed");
}

/// Janitor helper: dial every reachable node we have no link to.
/// Configured URLs first (they may carry several nodes behind one
/// address — the Hello announces the real id), then directory entries.
pub fn spawn_mesh_connectors(state: Arc<AppState>) {
    let urls = state.mesh_urls.clone();
    if urls.is_empty() && state.node_secret.is_none() {
        return; // mesh disabled entirely
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(crate::HEARTBEAT_SECS as u64)).await;
            if state.node_secret.is_none() {
                continue;
            }
            for url in urls.iter() {
                let u = url.trim();
                if u.is_empty() {
                    continue;
                }
                probe_url(&state, u).await;
            }
            if let Ok(nodes) = state.directory.nodes().await {
                for n in nodes {
                    if n.id == state.node_info.id || n.public_url.is_empty() {
                        continue;
                    }
                    if state.mesh.has_link(&n.id) {
                        continue;
                    }
                    probe_url(&state, &n.public_url).await;
                }
            }
        }
    });
}

/// Probe one configured URL. The id is learned from the peer's Hello
/// and the link registers under it (unless one already exists — first
/// link wins).
async fn probe_url(state: &Arc<AppState>, url: &str) {
    let Some(secret) = state.node_secret.clone() else {
        return;
    };
    let u = url.trim();
    if u.is_empty() {
        return;
    }
    match dial_raw(state, &secret, u).await {
        Ok((handle, rx, socket, node_id)) => {
            if node_id == state.node_info.id || state.mesh.has_link(&node_id) {
                return; // loop or duplicate — the socket dies with the fn
            }
            if state.mesh.register(&node_id, handle.clone()) {
                sync_links_gauge(state);
                tracing::info!(target: "opacusr", "mesh link established with node {node_id}");
                let st = state.clone();
                tokio::spawn(run_connection(
                    st,
                    socket,
                    node_id.clone(),
                    handle,
                    rx,
                    true,
                ));
            }
        }
        Err(e) => {
            tracing::debug!(target: "opacusr", "mesh probe {u}: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// Socket plumbing: axum (server side) and tokio-tungstenite (client side)
// speak different Message enums — one adapter keeps the pump generic.
// ---------------------------------------------------------------------------

type OutboundWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

// Both variants ARE one WebSocket each (the axum server half and the
// tungstenite client half, ~370 bytes apiece); the enum lives in
// per-connection tasks where a few hundred bytes are noise. Boxing
// either side changes method resolution — `Box<OutboundWs>` implements
// `Sink`, so `SinkExt::close` (0 args) shadows the inherent
// `close(Option<CloseFrame>)` — for zero practical gain.
#[allow(clippy::large_enum_variant)]
enum MeshSocket {
    Inbound(axum::extract::ws::WebSocket),
    Outbound(OutboundWs),
}

impl MeshSocket {
    async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<(), ()> {
        match self {
            Self::Inbound(ws) => ws
                .send(axum::extract::ws::Message::Binary(bytes.into()))
                .await
                .map_err(|_| ()),
            Self::Outbound(ws) => ws
                .send(tokio_tungstenite::tungstenite::Message::Binary(
                    bytes.into(),
                ))
                .await
                .map_err(|_| ()),
        }
    }

    /// Next binary frame; `Err` = the socket is done (close or IO error).
    async fn next_frame(&mut self) -> Option<Result<Vec<u8>, ()>> {
        loop {
            match self {
                Self::Inbound(ws) => match ws.recv().await {
                    Some(Ok(axum::extract::ws::Message::Binary(b))) => {
                        return Some(Ok(b.to_vec()));
                    }
                    Some(Ok(axum::extract::ws::Message::Close(_))) | Some(Err(_)) => {
                        return Some(Err(()));
                    }
                    Some(Ok(_)) => continue,
                    None => return None,
                },
                Self::Outbound(ws) => match ws.next().await {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(b))) => {
                        return Some(Ok(b.to_vec()));
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => {
                        return Some(Err(()));
                    }
                    Some(Err(_)) => return Some(Err(())),
                    Some(Ok(_)) => continue,
                    None => return None,
                },
            }
        }
    }

    async fn send_node(&mut self, msg: &NodeMessage) -> Result<(), String> {
        let bytes = encode_node(msg)?;
        self.send_binary(bytes)
            .await
            .map_err(|_| "mesh send failed".to_string())
    }

    /// Next mesh message (binary frames only).
    async fn recv_node(&mut self) -> Result<Option<NodeMessage>, String> {
        match self.next_frame().await {
            None => Ok(None),
            Some(Err(())) => Ok(None),
            Some(Ok(bytes)) => decode_node(&bytes).map(Some),
        }
    }

    async fn close(self) {
        let mut me = self;
        match &mut me {
            Self::Inbound(ws) => {
                let _ = ws.close().await;
            }
            Self::Outbound(ws) => {
                let _ = ws.close(None).await;
            }
        }
    }
}
