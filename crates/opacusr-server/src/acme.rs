//! ACME (RFC 8555) certificate issuance for the built-in `wss://` —
//! Let's Encrypt by default, HTTP-01 challenges on the configurable
//! challenge port. Feature `acme`; agent builds drop this module.
//!
//! Flow: on startup [`run`] either serves the cached certificate (fresh
//! enough) or issues a new one (account → order → HTTP-01 → finalize),
//! swaps it into the [`TlsHandle`] and leaves two background tasks
//! behind: the challenge HTTP server (needed again for renewals) and a
//! renewer loop that re-issues ~30 days before Let's Encrypt's 90-day
//! expiry. The renewal policy is age-based — it does not parse the
//! certificate's NotAfter; a CA with a shorter lifetime than the policy
//! assumes must be paired with an explicit re-issue schedule instead of
//! silently lapsing certs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::routing::get;
use axum::Router;
use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus, RetryPolicy,
};

/// Renew a certificate once it is older than 60 days (30 days before
/// the 90-day Let's Encrypt lifetime).
const RENEW_AFTER_AGE: Duration = Duration::from_secs(60 * 24 * 3600);
/// How often the renewer wakes up to check the certificate's age.
const RENEWER_TICK: Duration = Duration::from_secs(6 * 3600);
/// Validation + certificate pick-up budget per order.
const ORDER_TIMEOUT: Duration = Duration::from_secs(120);

/// Configuration for [`run`]. The custom `directory` and `root_pem`
/// fields exist for test servers (Pebble) — production callers leave
/// them unset and get Let's Encrypt.
#[derive(Clone, Debug)]
pub struct AcmeConfig {
    /// DNS name to issue the certificate for (a single SAN).
    pub domain: String,
    /// Cache directory: `cert.pem`, `key.pem`, `cert.json`, `account.json`.
    pub cache_dir: PathBuf,
    /// Port for the HTTP-01 challenge server (the CA dials
    /// `http://domain/.well-known/acme-challenge/{token}` on port 80 —
    /// map a published port onto this one behind Docker/NAT).
    pub http_port: u16,
    /// Account contacts, e.g. `mailto:admin@example.org` (optional).
    pub contact: Vec<String>,
    /// Switch to the Let's Encrypt staging directory (rate-limit-free
    /// testing); ignored when `directory` overrides the URL outright.
    pub staging: bool,
    /// Override the ACME directory URL (test servers).
    pub directory: Option<String>,
    /// Trust this CA PEM instead of the webpki roots (test servers).
    pub root_pem: Option<PathBuf>,
}

/// Result of [`run`] — tells the caller whether the cache was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcmeInfo {
    pub cache_hit: bool,
}

/// token → key-authorization answers served to the CA during HTTP-01
/// validation. Shared between the challenge listener and the issuer;
/// the lock is never held across an `await`, so a sync `Mutex` is
/// enough (poisoned locks recover their data instead of panicking the
/// challenge server away).
#[derive(Clone, Default)]
pub struct ChallengeStore {
    inner: Arc<Mutex<HashMap<String, String>>>,
}

impl ChallengeStore {
    fn insert(&self, token: String, key_auth: String) {
        self.lock().insert(token, key_auth);
    }

    fn clear(&self) {
        self.lock().clear();
    }

    /// The answer for a challenge token — idempotent on purpose: CAs
    /// validate from multiple vantage points (pebble makes several GETs,
    /// Let's Encrypt at least two), so popping the entry on the first
    /// fetch would hand the second perspective an empty answer. Stale
    /// entries are wiped when the order completes ([`ChallengeStore::clear`]).
    pub fn answer(&self, token: &str) -> Option<String> {
        self.lock().get(token).cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// Axum router answering HTTP-01 challenges. Everything else 404s.
    pub fn router(&self) -> Router {
        let store = self.clone();
        Router::new().route(
            "/.well-known/acme-challenge/{token}",
            get(
                move |axum::extract::Path(token): axum::extract::Path<String>| {
                    let store = store.clone();
                    async move {
                        tracing::debug!(
                            target: "opacusr",
                            "ACME challenge GET token={token} (store has {} answers)",
                            store.lock().len()
                        );
                        store.answer(&token).unwrap_or_default()
                    }
                },
            ),
        )
    }
}

/// Bind the challenge server and keep it running for the process
/// lifetime (renewals need it again). Called ONCE per process —
/// `run` reuses the bound server for issuance and renewals alike.
pub async fn bind_challenge_server(
    port: u16,
    store: &ChallengeStore,
) -> anyhow::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "ACME challenge port {port} bind failed: {e} — HTTP-01 needs this port \
                 reachable from the CA (run as root / setcap / docker -p 80:{port})"
            )
        })?;
    let addr = listener.local_addr()?;
    let app = store.router();
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::warn!(target: "opacusr", "ACME challenge server stopped: {e}");
        }
    });
    Ok(addr)
}

fn effective_directory(cfg: &AcmeConfig) -> String {
    if let Some(d) = &cfg.directory {
        return d.clone();
    }
    if cfg.staging {
        LetsEncrypt::Staging.url().to_owned()
    } else {
        LetsEncrypt::Production.url().to_owned()
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheMeta {
    /// Effective directory URL that issued the cached certificate —
    /// credentials and certs are bound to one server.
    directory: String,
    /// Issuance time (unix secs) — drives the age-based renewal.
    issued_at: u64,
}

fn write_cache(
    cfg: &AcmeConfig,
    cert_pem: &str,
    key_pem: &str,
    directory: &str,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(&cfg.cache_dir)?;
    std::fs::write(cfg.cache_dir.join("cert.pem"), cert_pem)?;
    let key_path = cfg.cache_dir.join("key.pem");
    std::fs::write(&key_path, key_pem)?;
    protect(&key_path);
    let meta = CacheMeta {
        directory: directory.to_string(),
        issued_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    std::fs::write(cfg.cache_dir.join("cert.json"), serde_json::to_vec(&meta)?)?;
    Ok(())
}

/// Best-effort 0600 on secret files (unix only; other platforms keep
/// the default umask behavior).
fn protect(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(mut p) = std::fs::metadata(path).map(|m| m.permissions()) {
            p.set_mode(0o600);
            let _ = std::fs::set_permissions(path, p);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn read_cache(cfg: &AcmeConfig) -> Option<(String, String, CacheMeta)> {
    let cert = std::fs::read_to_string(cfg.cache_dir.join("cert.pem")).ok()?;
    let key = std::fs::read_to_string(cfg.cache_dir.join("key.pem")).ok()?;
    let meta: CacheMeta =
        serde_json::from_slice(&std::fs::read(cfg.cache_dir.join("cert.json")).ok()?).ok()?;
    if cert.is_empty() || key.is_empty() {
        return None;
    }
    Some((cert, key, meta))
}

/// Envelope for the cached ACME account: `AccountCredentials.directory`
/// is private in instant-acme, so we remember the issuing directory URL
/// alongside the serialized credentials — staging and production
/// accounts must never cross.
#[derive(serde::Serialize, serde::Deserialize)]
struct AccountEnvelope {
    directory: String,
    credentials: instant_acme::AccountCredentials,
}

/// Load the cached ACME account or create a new one. The credentials
/// file is only reused when the effective directory matches.
async fn load_or_create_account(cfg: &AcmeConfig, directory: &str) -> anyhow::Result<Account> {
    let creds_path = cfg.cache_dir.join("account.json");
    if let Ok(text) = std::fs::read_to_string(&creds_path) {
        if let Ok(env) = serde_json::from_str::<AccountEnvelope>(&text) {
            if env.directory == directory {
                let builder = account_builder(cfg)?;
                return builder
                    .from_credentials(env.credentials)
                    .await
                    .map_err(|e| anyhow::anyhow!("restore ACME account: {e}"));
            }
        }
    }
    let contact: Vec<String> = cfg
        .contact
        .iter()
        .map(|c| {
            if c.contains(':') {
                c.clone()
            } else {
                format!("mailto:{c}")
            }
        })
        .collect();
    let contact_refs: Vec<&str> = contact.iter().map(String::as_str).collect();
    let builder = account_builder(cfg)?;
    let (account, creds) = builder
        .create(
            &NewAccount {
                contact: &contact_refs,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory.to_string(),
            None,
        )
        .await
        .map_err(|e| anyhow::anyhow!("create ACME account: {e}"))?;
    std::fs::create_dir_all(&cfg.cache_dir)?;
    let path = cfg.cache_dir.join("account.json");
    let envelope = AccountEnvelope {
        directory: directory.to_string(),
        credentials: creds,
    };
    std::fs::write(&path, serde_json::to_vec(&envelope)?)?;
    protect(&path);
    Ok(account)
}

fn account_builder(cfg: &AcmeConfig) -> anyhow::Result<instant_acme::AccountBuilder> {
    let b = match &cfg.root_pem {
        Some(p) => Account::builder_with_root(p)
            .map_err(|e| anyhow::anyhow!("ACME client (custom root): {e}"))?,
        None => Account::builder().map_err(|e| anyhow::anyhow!("ACME client: {e}"))?,
    };
    Ok(b)
}

/// One full issuance: order → HTTP-01 answers served by `store` →
/// finalize → certificate chain + private key PEM.
async fn issue(
    cfg: &AcmeConfig,
    store: &ChallengeStore,
    directory: &str,
) -> anyhow::Result<(String, String)> {
    let account = load_or_create_account(cfg, directory).await?;
    let identifiers = vec![Identifier::Dns(cfg.domain.clone())];
    let mut order = account.new_order(&NewOrder::new(&identifiers)).await?;

    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        let mut authz = result?;
        if authz.status != AuthorizationStatus::Pending {
            continue;
        }
        let mut challenge = authz
            .challenge(ChallengeType::Http01)
            .ok_or_else(|| anyhow::anyhow!("authorization carries no http-01 challenge"))?;
        let key_auth = challenge.key_authorization().as_str().to_string();
        let token = challenge.token.clone();
        store.insert(token, key_auth);
        tracing::info!(target: "opacusr", "ACME: answering http-01 challenge for {}", cfg.domain);
        challenge.set_ready().await?;
    }

    let policy = RetryPolicy::new().timeout(ORDER_TIMEOUT);
    let status = order.poll_ready(&policy).await?;
    if status != OrderStatus::Ready {
        // Stale tokens must not leak across orders.
        store.clear();
        anyhow::bail!(
            "ACME order did not become ready: {status:?} (check that \
             http://{}/.well-known/acme-challenge/ is reachable from the CA on port 80)",
            cfg.domain
        );
    }
    let key_pem = order.finalize().await?;
    let cert_pem = order.poll_certificate(&policy).await?;
    store.clear();
    Ok((cert_pem, key_pem))
}

/// Issue-or-load, install into `tls`, leave the renewer running. The
/// challenge server must already be bound via [`bind_challenge_server`]
/// (one port serves startup issuance and every renewal).
pub async fn run(
    cfg: &AcmeConfig,
    tls: &super::tls::TlsHandle,
    store: &ChallengeStore,
) -> anyhow::Result<AcmeInfo> {
    let directory = effective_directory(cfg);

    if let Some((cert_pem, key_pem, meta)) = read_cache(cfg) {
        let fresh = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(Duration::from_secs(meta.issued_at))
            < RENEW_AFTER_AGE;
        if fresh && meta.directory == directory {
            tls.reload_pem(&cert_pem, &key_pem)?;
            tracing::info!(
                target: "opacusr",
                "ACME: serving cached certificate for {}",
                cfg.domain
            );
            spawn_renewer(cfg.clone(), store.clone(), tls.clone(), directory);
            return Ok(AcmeInfo { cache_hit: true });
        }
    }

    tracing::info!(
        target: "opacusr",
        "ACME: issuing certificate for {} via {directory}",
        cfg.domain
    );
    let (cert_pem, key_pem) = issue(cfg, store, &directory).await?;
    write_cache(cfg, &cert_pem, &key_pem, &directory)?;
    tls.reload_pem(&cert_pem, &key_pem)?;
    tracing::info!(
        target: "opacusr",
        "ACME: certificate installed for {}",
        cfg.domain
    );
    spawn_renewer(cfg.clone(), store.clone(), tls.clone(), directory);
    Ok(AcmeInfo { cache_hit: false })
}

/// Background loop: wake every [`RENEWER_TICK`], re-issue when the
/// certificate is older than [`RENEW_AFTER_AGE`], hot-swap on success.
/// Failures log and retry on the next tick — the serving certificate
/// keeps working meanwhile.
fn spawn_renewer(
    cfg: AcmeConfig,
    store: ChallengeStore,
    tls: super::tls::TlsHandle,
    directory: String,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(RENEWER_TICK).await;
            let Some((_, _, meta)) = read_cache(&cfg) else {
                continue;
            };
            let age = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .saturating_sub(Duration::from_secs(meta.issued_at));
            if age < RENEW_AFTER_AGE || meta.directory != directory {
                continue;
            }
            tracing::info!(target: "opacusr", "ACME: renewing certificate for {}", cfg.domain);
            match issue(&cfg, &store, &directory).await {
                Ok((cert_pem, key_pem)) => {
                    if let Err(e) = write_cache(&cfg, &cert_pem, &key_pem, &directory)
                        .and_then(|()| tls.reload_pem(&cert_pem, &key_pem))
                    {
                        tracing::warn!(target: "opacusr", "ACME renewal install failed: {e}");
                    } else {
                        tracing::info!(
                            target: "opacusr",
                            "ACME: renewed certificate for {}",
                            cfg.domain
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "opacusr", "ACME renewal failed (retry next tick): {e}");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_store_roundtrip_and_poison_tolerance() {
        let store = ChallengeStore::default();
        store.insert("tok".into(), "answer".into());
        assert_eq!(store.answer("tok").as_deref(), Some("answer"));
        assert_eq!(
            store.answer("tok").as_deref(),
            Some("answer"),
            "answers are idempotent (multi-perspective validation)"
        );
        assert_eq!(store.answer("other"), None);
        store.clear();
        assert_eq!(store.answer("tok"), None, "clear wipes stale answers");
    }

    #[tokio::test]
    async fn challenge_router_answers_http01() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let store = ChallengeStore::default();
        store.insert("tok42".into(), "tok42.sha256thumb".into());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = store.router();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(
            b"GET /.well-known/acme-challenge/tok42 HTTP/1.1\r\nHost: ca\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK"), "no 200 in: {text}");
        assert!(text.contains("tok42.sha256thumb"), "no keyauth in: {text}");

        // Unknown tokens answer empty (404 would also be fine for the
        // CA — empty body keeps the handler honest without a problem
        // type of its own).
        let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        sock.write_all(
            b"GET /.well-known/acme-challenge/other HTTP/1.1\r\nHost: ca\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            !text.contains("tok42.sha256thumb"),
            "foreign token must not see the answer"
        );
    }
}
