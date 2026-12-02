//! Shared peer directory for multi-node deployments (M3 Server v2).
//!
//! Every node keeps its LOCAL [`crate::Registry`] (the live WebSocket
//! handles — that state cannot leave the process), but the knowledge of
//! WHERE a peer lives must be shared, so a viewer connected to node A can
//! reach a host registered on node B. This module is that shared map:
//!
//! * `peer <id> → home node id` — written by the node the peer connected
//!   to, refreshed by its heartbeats, expired by TTL (a crashed node
//!   cannot leave stale routing behind);
//! * `node <id> → [NodeInfo]` — node self-announcement (region, the URL
//!   other nodes dial for `/node` links, the advertised relay host), so
//!   nodes discover each other through the directory itself and the
//!   cluster can be scaled by just starting another node.
//!
//! Backends: [`MemoryDirectory`] (single-node default, all peers local)
//! and [`RedisDirectory`] behind the `store-redis` feature
//! (`OPACUSR_REDIS_URL`). Both implement the same [`Directory`] trait —
//! switching a deployment from one node to a cluster is a config change,
//! not a code change.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use opacusr_proto::PeerId;
use serde::{Deserialize, Serialize};

/// Identity of one signaling node, as published in the shared directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NodeInfo {
    /// Unique, stable node id (`OPACUSR_NODE_ID`). REQUIRED for
    /// multi-node: the directory routes by it.
    pub id: String,
    /// Deployment region tag (`OPACUSR_REGION`, e.g. `eu-central`) —
    /// exposed on `GET /nodes` so geo-DNS / load-balancer frontends and
    /// operators can steer clients at their nearest node.
    pub region: String,
    /// `ws(s)://host:port` other nodes dial to open a `/node` mesh link
    /// to this node (`OPACUSR_PUBLIC_URL`). Empty = not reachable for
    /// mesh links (fine for a single node).
    pub public_url: String,
    /// Advertised TCP relay host of this node (`OPACUSR_PUBLIC_RELAY`,
    /// host part only — the port travels inside `RelayTicket`). Empty =
    /// clients derive it from their signaling endpoint (single-node).
    pub relay_host: String,
}

/// Errors a backend can surface. The server degrades honestly: a
/// directory failure never loses a LOCAL peer, it only means remote
/// nodes cannot route to it yet.
#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error("directory backend error: {0}")]
    Backend(String),
}

impl DirectoryError {
    pub fn backend(e: impl std::fmt::Display) -> Self {
        Self::Backend(e.to_string())
    }
}

type DirResult<T> = Result<T, DirectoryError>;

/// Where a peer's home node is, from the routing point of view.
#[derive(Debug, Clone, PartialEq)]
pub enum Home {
    /// No directory entry (never registered or TTL expired).
    Unknown,
    /// The peer's home node id (may be THIS node — local delivery wins
    /// anyway because the live registry is checked first).
    Node(String),
}

/// The shared routing directory. All methods are async because the
/// Redis backend is; the memory backend answers immediately.
#[async_trait]
pub trait Directory: Send + Sync + 'static {
    /// Publish/refresh `peer`'s home node with `ttl` (a heartbeat
    /// refresh overwrites the entry and restarts the TTL).
    async fn upsert_peer(&self, peer: PeerId, node_id: &str, ttl: Duration) -> DirResult<()>;

    /// Remove `peer`'s entry, but ONLY if this node still owns it — a
    /// takeover on another node must not be deleted by the stale
    /// connection's cleanup (mirrors the registry's generation guard).
    /// Returns `true` when this call actually removed the entry.
    async fn drop_peer_if_owner(&self, peer: PeerId, node_id: &str) -> DirResult<bool>;

    /// Which node the peer lives on.
    async fn home_of(&self, peer: PeerId) -> DirResult<Home>;

    /// Publish/refresh this node's own [`NodeInfo`] with `ttl`.
    async fn upsert_node(&self, info: &NodeInfo, ttl: Duration) -> DirResult<()>;

    /// All LIVE nodes (TTL not expired). Used by `GET /nodes` and by the
    /// mesh to discover peers it has no configured URL for.
    async fn nodes(&self) -> DirResult<Vec<NodeInfo>>;

    /// Drop expired entries (memory backend); TTL backends expire
    /// themselves and implement this as a no-op.
    async fn prune(&self);
}

// ---------------------------------------------------------------------------
// Memory backend
// ---------------------------------------------------------------------------

struct PeerEntry {
    node: String,
    expires: Instant,
}

struct NodeEntry {
    info: NodeInfo,
    expires: Instant,
}

/// In-process directory: one node (and every test that wires several
/// `AppState`s to one shared `Arc<MemoryDirectory>` to simulate a
/// cluster without external services).
#[derive(Default)]
pub struct MemoryDirectory {
    peers: Mutex<HashMap<PeerId, PeerEntry>>,
    nodes: Mutex<HashMap<String, NodeEntry>>,
}

impl MemoryDirectory {
    fn expired(t: Instant) -> bool {
        Instant::now() >= t
    }
}

#[async_trait]
impl Directory for MemoryDirectory {
    async fn upsert_peer(&self, peer: PeerId, node_id: &str, ttl: Duration) -> DirResult<()> {
        self.peers.lock().unwrap().insert(
            peer,
            PeerEntry {
                node: node_id.to_string(),
                expires: Instant::now() + ttl,
            },
        );
        Ok(())
    }

    async fn drop_peer_if_owner(&self, peer: PeerId, node_id: &str) -> DirResult<bool> {
        let mut peers = self.peers.lock().unwrap();
        match peers.get(&peer) {
            Some(e) if e.node == node_id => {
                peers.remove(&peer);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn home_of(&self, peer: PeerId) -> DirResult<Home> {
        let mut peers = self.peers.lock().unwrap();
        match peers.get(&peer) {
            Some(e) if Self::expired(e.expires) => {
                peers.remove(&peer);
                Ok(Home::Unknown)
            }
            Some(e) => Ok(Home::Node(e.node.clone())),
            None => Ok(Home::Unknown),
        }
    }

    async fn upsert_node(&self, info: &NodeInfo, ttl: Duration) -> DirResult<()> {
        self.nodes.lock().unwrap().insert(
            info.id.clone(),
            NodeEntry {
                info: info.clone(),
                expires: Instant::now() + ttl,
            },
        );
        Ok(())
    }

    async fn nodes(&self) -> DirResult<Vec<NodeInfo>> {
        let now = Instant::now();
        let mut nodes = self.nodes.lock().unwrap();
        nodes.retain(|_, e| now < e.expires);
        Ok(nodes.values().map(|e| e.info.clone()).collect())
    }

    async fn prune(&self) {
        let now = Instant::now();
        self.peers.lock().unwrap().retain(|_, e| now < e.expires);
        self.nodes.lock().unwrap().retain(|_, e| now < e.expires);
    }
}

// ---------------------------------------------------------------------------
// Redis backend (`store-redis` feature)
// ---------------------------------------------------------------------------

/// Keys live under one prefix so a shared Redis can host several
/// deployments (`OPACUSR_REDIS_KEY_PREFIX`). The constant lives outside
/// the cfg gate so the binary can reference it in messages.
pub const DEFAULT_KEY_PREFIX: &str = "opacusr";

/// Redis-backed directory (`store-redis` feature, `OPACUSR_REDIS_URL`).
///
/// Layout (all keys with TTL, no janitor state on the Redis side):
/// * `<prefix>:peer:<id>` → home node id;
/// * `<prefix>:node:<id>` → JSON `NodeInfo`;
/// * `<prefix>:node-ids` → SET of node ids (`nodes()` cross-checks the
///   members against their TTL keys and drops the stale ones).
///
/// The conditional delete (`drop_peer_if_owner`) runs as a small Lua
/// script so the owner check and the delete are atomic — a takeover by
/// another node racing the stale connection's cleanup cannot lose.
#[cfg(feature = "store-redis")]
pub struct RedisDirectory {
    conn: redis::aio::ConnectionManager,
    prefix: String,
}

#[cfg(feature = "store-redis")]
impl RedisDirectory {
    /// Connect to `url` (e.g. `redis://127.0.0.1:6379`). The connection
    /// manager reconnects transparently; a temporarily down Redis
    /// degrades to «remote peers unknown» instead of killing the node.
    pub async fn connect(url: &str, prefix: &str) -> Result<Self, DirectoryError> {
        let client = redis::Client::open(url).map_err(DirectoryError::backend)?;
        let conn = redis::aio::ConnectionManager::new(client)
            .await
            .map_err(DirectoryError::backend)?;
        Ok(Self {
            conn,
            prefix: prefix.to_string(),
        })
    }

    fn peer_key(&self, peer: PeerId) -> String {
        format!("{}:peer:{}", self.prefix, peer)
    }

    fn node_key(&self, id: &str) -> String {
        format!("{}:node:{}", self.prefix, id)
    }

    fn node_ids_key(&self) -> String {
        format!("{}:node-ids", self.prefix)
    }

    /// `DEL key if value == node` — atomic owner-checked delete.
    async fn del_if_owner(&self, key: &str, node_id: &str) -> DirResult<bool> {
        let script = redis::Script::new(
            "if redis.call('get', KEYS[1]) == ARGV[1] then \
                 redis.call('del', KEYS[1]) return 1 \
             else return 0 end",
        );
        let mut conn = self.conn.clone();
        let deleted: i32 = script
            .key(key)
            .arg(node_id)
            .invoke_async(&mut conn)
            .await
            .map_err(DirectoryError::backend)?;
        Ok(deleted == 1)
    }
}

#[cfg(feature = "store-redis")]
#[async_trait]
impl Directory for RedisDirectory {
    async fn upsert_peer(&self, peer: PeerId, node_id: &str, ttl: Duration) -> DirResult<()> {
        let mut conn = self.conn.clone();
        let _: () = redis::AsyncCommands::set_ex(
            &mut conn,
            self.peer_key(peer),
            node_id,
            ttl.as_secs().max(1),
        )
        .await
        .map_err(DirectoryError::backend)?;
        Ok(())
    }

    async fn drop_peer_if_owner(&self, peer: PeerId, node_id: &str) -> DirResult<bool> {
        self.del_if_owner(&self.peer_key(peer), node_id).await
    }

    async fn home_of(&self, peer: PeerId) -> DirResult<Home> {
        let mut conn = self.conn.clone();
        let node: Option<String> = redis::AsyncCommands::get(&mut conn, self.peer_key(peer))
            .await
            .map_err(DirectoryError::backend)?;
        Ok(node.map(Home::Node).unwrap_or(Home::Unknown))
    }

    async fn upsert_node(&self, info: &NodeInfo, ttl: Duration) -> DirResult<()> {
        let mut conn = self.conn.clone();
        let json = serde_json::to_string(info).map_err(DirectoryError::backend)?;
        let ttl_secs = ttl.as_secs().max(1);
        redis::pipe()
            .atomic()
            .cmd("SET")
            .arg(self.node_key(&info.id))
            .arg(json)
            .arg("EX")
            .arg(ttl_secs)
            .cmd("SADD")
            .arg(self.node_ids_key())
            .arg(&info.id)
            .ignore()
            .cmd("EXPIRE")
            .arg(self.node_ids_key())
            .arg(ttl_secs.max(60))
            .ignore()
            .query_async::<()>(&mut conn)
            .await
            .map_err(DirectoryError::backend)
    }

    async fn nodes(&self) -> DirResult<Vec<NodeInfo>> {
        let mut conn = self.conn.clone();
        let ids: Vec<String> = redis::AsyncCommands::smembers(&mut conn, self.node_ids_key())
            .await
            .map_err(DirectoryError::backend)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = ids.iter().map(|id| self.node_key(id)).collect();
        let raw: Vec<Option<String>> = redis::AsyncCommands::mget(&mut conn, &keys)
            .await
            .map_err(DirectoryError::backend)?;
        let mut out = Vec::new();
        for (id, entry) in ids.iter().zip(raw.iter()) {
            match entry {
                // Live node: parse and keep.
                Some(json) => match serde_json::from_str::<NodeInfo>(json) {
                    Ok(info) => out.push(info),
                    Err(e) => {
                        // A malformed entry must not poison the listing —
                        // drop it so it cannot linger forever.
                        tracing::warn!(target: "opacusr", "dropping malformed node entry {id}: {e}");
                        let _: Result<i8, _> =
                            redis::AsyncCommands::srem(&mut conn, self.node_ids_key(), id).await;
                    }
                },
                // TTL key expired: drop the stale set member.
                None => {
                    let _: Result<i8, _> =
                        redis::AsyncCommands::srem(&mut conn, self.node_ids_key(), id).await;
                }
            }
        }
        Ok(out)
    }

    /// Redis expires keys by TTL — nothing to do.
    async fn prune(&self) {}
}

/// Shared directory handle used across [`crate::AppState`] and tests.
pub type SharedDirectory = Arc<dyn Directory>;

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str) -> NodeInfo {
        NodeInfo {
            id: id.to_string(),
            region: "eu-central".into(),
            public_url: format!("ws://{id}:8080"),
            relay_host: String::new(),
        }
    }

    #[tokio::test]
    async fn memory_directory_peer_lifecycle() {
        let dir = MemoryDirectory::default();
        assert!(matches!(dir.home_of(7).await.unwrap(), Home::Unknown));
        dir.upsert_peer(7, "node-a", Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(dir.home_of(7).await.unwrap(), Home::Node("node-a".into()));
        // A stale connection of another node must not delete a takeover.
        assert!(!dir.drop_peer_if_owner(7, "node-b").await.unwrap());
        assert_eq!(dir.home_of(7).await.unwrap(), Home::Node("node-a".into()));
        assert!(dir.drop_peer_if_owner(7, "node-a").await.unwrap());
        assert!(matches!(dir.home_of(7).await.unwrap(), Home::Unknown));
    }

    #[tokio::test]
    async fn memory_directory_ttl_expires_peers() {
        let dir = MemoryDirectory::default();
        dir.upsert_peer(9, "node-a", Duration::from_millis(30))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Lazily expired on read…
        assert!(matches!(dir.home_of(9).await.unwrap(), Home::Unknown));
        // …and dropped by prune() once its OWN TTL runs out (a fresh
        // entry must survive the janitor).
        dir.upsert_peer(10, "node-a", Duration::from_millis(30))
            .await
            .unwrap();
        assert!(matches!(dir.home_of(10).await.unwrap(), Home::Node(_)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        dir.prune().await;
        assert!(matches!(dir.home_of(10).await.unwrap(), Home::Unknown));
    }

    #[tokio::test]
    async fn memory_directory_nodes_listing() {
        let dir = MemoryDirectory::default();
        dir.upsert_node(&info("a"), Duration::from_secs(60))
            .await
            .unwrap();
        dir.upsert_node(&info("b"), Duration::from_millis(30))
            .await
            .unwrap();
        let live = dir.nodes().await.unwrap();
        assert_eq!(live.len(), 2, "both nodes alive right after upsert");
        tokio::time::sleep(Duration::from_millis(60)).await;
        dir.upsert_node(&info("a"), Duration::from_secs(60))
            .await
            .unwrap();
        let live = dir.nodes().await.unwrap();
        assert_eq!(live.len(), 1, "the expired node must drop out");
        assert_eq!(live[0].id, "a");
        // The TTL-refresh also re-announces — upsert overwrites cleanly.
        let a = dir.nodes().await.unwrap().remove(0);
        assert_eq!(a.region, "eu-central");
    }
}
