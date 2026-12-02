//! `opacusr-server` — self-hostable signaling + relay server binary.

use std::net::SocketAddr;
use std::sync::Arc;

use clap::Parser;
use opacusr_server::{directory, AppState, Limits, NodeInfo, TurnConfig};

/// OpacusR signaling & relay server.
#[derive(Debug, Parser)]
#[command(name = "opacusr-server", version, about)]
struct Cli {
    /// HTTP/WS listen host.
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    /// Signaling WebSocket port.
    #[arg(long, default_value_t = 8080)]
    port: u16,
    /// TCP relay port (fallback when direct WebRTC is blocked).
    #[arg(long, default_value_t = 8081)]
    relay_port: u16,
}

/// Parse `OPACUSR_PUBLIC_RELAY` (`host` or `host:port`) into the parts a
/// `RelayTicket` carries: the advertised host and an explicit port
/// override. IPv6 literals keep their brackets out of the host part.
fn parse_public_relay(v: &str) -> (String, Option<u16>) {
    let v = v.trim();
    let rest = v
        .strip_prefix("http://")
        .or_else(|| v.strip_prefix("https://"))
        .unwrap_or(v);
    // A trailing path has no business here, but tolerate one.
    let hostport = rest.split('/').next().unwrap_or(rest);
    if let Some(stripped) = hostport.strip_prefix('[') {
        // [v6]:port — brackets may stay in the dial string, the ticket
        // carries the literal host.
        if let Some(end) = stripped.find(']') {
            let host = &stripped[..end];
            let port = stripped[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse().ok());
            return (host.to_string(), port);
        }
    }
    match hostport.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse().ok())
        }
        _ => (hostport.to_string(), None),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,opacusr=debug".into()),
        )
        .init();

    let cli = Cli::parse();
    let http_addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse()?;
    let relay_addr: SocketAddr = format!("{}:{}", cli.host, cli.relay_port).parse()?;

    let http = tokio::net::TcpListener::bind(http_addr).await?;
    let relay = tokio::net::TcpListener::bind(relay_addr).await?;

    eprintln!("┌──────────────────────────────────────────────┐");
    eprintln!(
        "│        OpacusR server v{}                 │",
        env!("CARGO_PKG_VERSION")
    );
    eprintln!("├──────────────────────────────────────────────┤");
    eprintln!("│ signaling (ws) : ws://{http_addr}/signal      ");
    eprintln!("│ health check   : http://{http_addr}/health    ");
    eprintln!("│ tcp relay      : {relay_addr}                 ");
    eprintln!("└──────────────────────────────────────────────┘");

    let limits = Limits::from_env();
    let turn = TurnConfig::from_env();
    match &turn {
        Some(t) => eprintln!(
            "turn credentials: minting enabled (ttl {}s, GET /turn)",
            t.ttl_secs
        ),
        None => {
            eprintln!("turn credentials: disabled (set OPACUSR_TURN_SECRET to enable GET /turn)")
        }
    }

    // ---- multi-node configuration (M3 Server v2) ----
    let mesh_urls: Vec<String> = std::env::var("OPACUSR_NODES")
        .ok()
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let node_secret = std::env::var("OPACUSR_NODE_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let region = std::env::var("OPACUSR_REGION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".into());
    let public_url = std::env::var("OPACUSR_PUBLIC_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .unwrap_or_default();
    let public_relay = std::env::var("OPACUSR_PUBLIC_RELAY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (relay_host, relay_port_override) = public_relay
        .as_deref()
        .map(parse_public_relay)
        .unwrap_or((String::new(), None));
    let relay_ticket_port = relay_port_override.unwrap_or(cli.relay_port);

    // Node id: explicit, or derived from the public mesh URL (stable
    // per node address). A multi-node deployment without EITHER must be
    // refused — two anonymous nodes would fight over «single» in the
    // shared directory.
    let explicit_node_id = std::env::var("OPACUSR_NODE_ID")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|s| !s.is_empty());
    let node_id = match explicit_node_id {
        Some(id) => id,
        None if public_url.is_empty() => {
            if node_secret.is_some() || !mesh_urls.is_empty() {
                anyhow::bail!(
                    "multi-node needs a stable identity: set OPACUSR_NODE_ID \
                     (or OPACUSR_PUBLIC_URL to derive one)"
                );
            }
            "single".to_string()
        }
        None => {
            let host = public_url
                .strip_prefix("ws://")
                .or_else(|| public_url.strip_prefix("wss://"))
                .unwrap_or(&public_url);
            format!("node-{}", host.split('/').next().unwrap_or(host))
        }
    };

    // Shared directory backend: Redis when configured (requires the
    // `store-redis` feature), else the in-process memory backend.
    let directory: Arc<dyn directory::Directory> = match std::env::var("OPACUSR_REDIS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        Some(url) => {
            #[cfg(feature = "store-redis")]
            {
                let prefix = std::env::var("OPACUSR_REDIS_KEY_PREFIX")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| directory::DEFAULT_KEY_PREFIX.to_string());
                let dir = directory::RedisDirectory::connect(url.trim(), &prefix)
                    .await
                    .map_err(|e| anyhow::anyhow!("OPACUSR_REDIS_URL {url}: {e}"))?;
                eprintln!("directory       : redis ({prefix}:*)");
                Arc::new(dir)
            }
            #[cfg(not(feature = "store-redis"))]
            {
                let _ = &url;
                anyhow::bail!(
                    "OPACUSR_REDIS_URL is set, but this binary was built without \
                         the `store-redis` feature (rebuild with --features store-redis)"
                );
            }
        }
        None => {
            if mesh_urls.is_empty() && node_secret.is_none() {
                eprintln!("directory       : in-memory (single node)");
            } else {
                eprintln!("directory       : in-memory (single node — set OPACUSR_REDIS_URL to share routing across nodes)");
            }
            Arc::new(directory::MemoryDirectory::default())
        }
    };

    let node_info = NodeInfo {
        id: node_id.clone(),
        region,
        public_url: public_url.clone(),
        relay_host: relay_host.clone(),
    };
    eprintln!(
        "node            : {} (region {})",
        node_id, node_info.region
    );
    if node_secret.is_some() {
        eprintln!(
            "node mesh       : enabled ({} configured peers, GET /node)",
            mesh_urls.len()
        );
        if public_url.is_empty() {
            eprintln!("                  note: other nodes cannot dial THIS one (no OPACUSR_PUBLIC_URL) — routing works only outbound");
        }
    } else if !mesh_urls.is_empty() {
        anyhow::bail!(
            "OPACUSR_NODES is set but OPACUSR_NODE_SECRET is not — mesh links need a shared secret"
        );
    } else if !public_url.is_empty() {
        eprintln!("node mesh       : inbound disabled (no OPACUSR_NODE_SECRET)");
    }

    let state = Arc::new(AppState::with_cluster(
        cli.relay_port,
        limits,
        turn,
        node_info,
        relay_ticket_port,
        node_secret,
        mesh_urls,
        directory,
    ));
    opacusr_server::serve(http, relay, state).await?;
    Ok(())
}
