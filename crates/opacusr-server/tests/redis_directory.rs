//! RedisDirectory against a LIVE Redis (`store-redis` feature).
//!
//! Gated: the tests skip (pass with a notice) unless
//! `OPACUSR_TEST_REDIS_URL` points at a running Redis — CI runs them
//! only where the service exists, and `cargo test` never fails just
//! because a local Redis is absent:
//!
//! ```sh
//! OPACUSR_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p opacusr-server \
//!     --features store-redis --test redis_directory
//! ```

// The whole target compiles to an empty test crate when the backend is
// not built — `cargo test` (no features) stays green on every leg.
#![cfg(feature = "store-redis")]

use std::time::Duration;

use opacusr_proto::{PeerId, MIN_PEER_ID};
use opacusr_server::directory::{Directory, Home, NodeInfo, RedisDirectory};

fn test_url() -> Option<String> {
    std::env::var("OPACUSR_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn open() -> RedisDirectory {
    RedisDirectory::connect(
        test_url().unwrap().as_str(),
        &format!("opacusr-test-{}", std::process::id()),
    )
    .await
    .unwrap()
}

fn peer(n: u64) -> PeerId {
    MIN_PEER_ID + n
}

fn info(id: &str) -> NodeInfo {
    NodeInfo {
        id: id.to_string(),
        region: "eu-central".into(),
        public_url: format!("ws://{id}:8080"),
        relay_host: format!("relay-{id}.example.org"),
    }
}

#[tokio::test]
async fn redis_peer_lifecycle_and_owner_guard() {
    let Some(_) = test_url() else {
        eprintln!("skipping: OPACUSR_TEST_REDIS_URL is not set");
        return;
    };
    let dir = open().await;
    assert!(matches!(dir.home_of(peer(1)).await.unwrap(), Home::Unknown));
    dir.upsert_peer(peer(1), "node-a", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        dir.home_of(peer(1)).await.unwrap(),
        Home::Node("node-a".into())
    );
    // Another node's cleanup must not delete node-a's entry…
    assert!(!dir.drop_peer_if_owner(peer(1), "node-b").await.unwrap());
    assert_eq!(
        dir.home_of(peer(1)).await.unwrap(),
        Home::Node("node-a".into())
    );
    // …and the owner's does.
    assert!(dir.drop_peer_if_owner(peer(1), "node-a").await.unwrap());
    assert!(matches!(dir.home_of(peer(1)).await.unwrap(), Home::Unknown));
}

#[tokio::test]
async fn redis_ttl_expires_the_entry() {
    let Some(_) = test_url() else {
        eprintln!("skipping: OPACUSR_TEST_REDIS_URL is not set");
        return;
    };
    let dir = open().await;
    dir.upsert_peer(peer(2), "node-a", Duration::from_millis(700))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(matches!(dir.home_of(peer(2)).await.unwrap(), Home::Unknown));
}

#[tokio::test]
async fn redis_nodes_listing_and_ttl_expiry() {
    let Some(_) = test_url() else {
        eprintln!("skipping: OPACUSR_TEST_REDIS_URL is not set");
        return;
    };
    let dir = open().await;
    let a = info("redis-node-a");
    dir.upsert_node(&a, Duration::from_secs(60)).await.unwrap();
    dir.upsert_node(&info("redis-node-b"), Duration::from_millis(500))
        .await
        .unwrap();
    let listed = dir.nodes().await.unwrap();
    assert!(listed.iter().any(|n| n.id == "redis-node-a"));
    assert!(listed.iter().any(|n| n.id == "redis-node-b"));
    assert_eq!(
        listed
            .iter()
            .find(|n| n.id == "redis-node-a")
            .unwrap()
            .relay_host,
        "relay-redis-node-a.example.org",
        "the NodeInfo round-trips through JSON"
    );
    tokio::time::sleep(Duration::from_millis(700)).await;
    let listed = dir.nodes().await.unwrap();
    assert!(listed.iter().any(|n| n.id == "redis-node-a"));
    assert!(
        !listed.iter().any(|n| n.id == "redis-node-b"),
        "the expired node's set member must drop out"
    );
}
