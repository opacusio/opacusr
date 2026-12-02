//! TLS termination for the built-in `wss://` (M3 — TLS everywhere).
//!
//! The signaling endpoint serves every HTTP route (`/signal`, `/health`,
//! `/turn`, `/metrics`, `/node`, `/nodes`) over rustls when the caller
//! wires a [`TlsHandle`] into [`crate::serve`]. The TCP relay stays plain
//! on purpose: its payloads are app-encrypted E2E and the server must
//! stay ignorant of the content, so a TLS hop there would only move the
//! trust anchor — deployments that want relay TLS put a proxy in front.
//!
//! [`TlsHandle`] is hot-swappable: ACME renewals (feature `acme`) build
//! the new [`rustls::ServerConfig`] first and only then swap it in, so a
//! failed renewal never disturbs the serving certificate. The accept
//! loop reads a fresh snapshot per connection — no restart required.

use std::io;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio_rustls::server::TlsStream;

/// Install the ring crypto provider once per process (the transport
/// stack does the same client-side; the first installer wins and both
/// sides agree on ring, so the pair always match).
pub(crate) fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Parse a PEM certificate chain + private key into a server config.
fn server_config_from_pem(
    cert_pem: &str,
    key_pem: &str,
) -> anyhow::Result<Arc<rustls::ServerConfig>> {
    ensure_crypto_provider();
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("bad certificate PEM: {e}"))?;
    if certs.is_empty() {
        anyhow::bail!("certificate file contains no PEM certificates");
    }
    let key = rustls_pemfile::private_key(&mut key_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("bad private key PEM: {e}"))?
        .ok_or_else(|| anyhow::anyhow!("private key file contains no PEM key"))?;
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| anyhow::anyhow!("cert/key pair rejected by rustls: {e}"))?;
    Ok(Arc::new(cfg))
}

/// Hot-swappable TLS server config shared between the accept loop and
/// the ACME renewer. `Clone` is cheap (an `Arc` behind an `Arc`).
#[derive(Clone)]
pub struct TlsHandle {
    cfg: Arc<RwLock<Option<Arc<rustls::ServerConfig>>>>,
}

impl TlsHandle {
    /// Load a certificate chain + private key from PEM files.
    pub fn from_pem_files(cert: &Path, key: &Path) -> anyhow::Result<Self> {
        let cert_pem = std::fs::read_to_string(cert)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", cert.display()))?;
        let key_pem = std::fs::read_to_string(key)
            .map_err(|e| anyhow::anyhow!("read {}: {e}", key.display()))?;
        let cfg = server_config_from_pem(&cert_pem, &key_pem)?;
        Ok(Self {
            cfg: Arc::new(RwLock::new(Some(cfg))),
        })
    }

    /// Build an empty handle (ACME fills it after issuance/renewal).
    pub fn empty() -> Self {
        Self {
            cfg: Arc::new(RwLock::new(None)),
        }
    }

    /// Swap in a new certificate pair parsed from PEM strings. Builds
    /// the config first and swaps only on success — a bad renewal file
    /// must not take down the serving certificate.
    pub fn reload_pem(&self, cert_pem: &str, key_pem: &str) -> anyhow::Result<()> {
        let cfg = server_config_from_pem(cert_pem, key_pem)?;
        *self
            .cfg
            .write()
            .map_err(|_| anyhow::anyhow!("TLS config lock poisoned"))? = Some(cfg);
        Ok(())
    }

    /// Current config snapshot for one accept.
    fn snapshot(&self) -> Option<Arc<rustls::ServerConfig>> {
        self.cfg.read().ok().and_then(|g| g.clone())
    }

    /// `true` once a certificate has been loaded (serve refuses to
    /// start a TLS listener without one).
    pub fn is_ready(&self) -> bool {
        self.cfg.read().map(|g| g.is_some()).unwrap_or(false)
    }
}

/// An axum `Listener` that accepts TCP and completes a rustls handshake
/// per connection. Handshake failures (probes, plain HTTP against the
/// TLS port, expired client offers) log at debug and keep the loop
/// alive — the same contract as axum's own TCP accept loop.
pub struct TlsListener {
    inner: tokio::net::TcpListener,
    handle: TlsHandle,
}

impl TlsListener {
    /// Wrap an already-bound TCP listener.
    pub fn new(inner: tokio::net::TcpListener, handle: TlsHandle) -> Self {
        Self { inner, handle }
    }

    /// The shared config handle — the ACME renewer swaps certificates
    /// through it while the listener keeps accepting.
    pub fn handle(&self) -> &TlsHandle {
        &self.handle
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<tokio::net::TcpStream>;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (sock, addr) = match self.inner.accept().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(target: "opacusr", "tls accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            let cfg = match self.handle.snapshot() {
                Some(c) => c,
                None => {
                    // serve() refuses a not-ready handle, so this is a
                    // mid-run emptying that should never happen; drop
                    // the connection rather than panic the loop.
                    tracing::error!(target: "opacusr", "tls config missing — refusing connection");
                    continue;
                }
            };
            match tokio_rustls::TlsAcceptor::from(cfg).accept(sock).await {
                Ok(stream) => return (stream, addr),
                Err(e) => {
                    tracing::debug!(target: "opacusr", "tls handshake from {addr} failed: {e}");
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn self_signed_pair() -> (String, String) {
        let cert = rcgen::generate_simple_self_signed(vec!["opacusr.test".into()])
            .expect("self-signed cert");
        (cert.cert.pem(), cert.key_pair.serialize_pem())
    }

    #[test]
    fn handle_loads_and_reports_ready() {
        let (cert, key) = self_signed_pair();
        let dir = tempfile::tempdir().expect("tmpdir");
        let cp = dir.path().join("cert.pem");
        let kp = dir.path().join("key.pem");
        std::fs::write(&cp, &cert).unwrap();
        std::fs::write(&kp, &key).unwrap();
        let h = TlsHandle::from_pem_files(&cp, &kp).expect("valid pair loads");
        assert!(h.is_ready());
    }

    #[test]
    fn handle_rejects_mismatched_key() {
        let (cert, _) = self_signed_pair();
        let (_, other_key) = self_signed_pair();
        let h = TlsHandle::empty();
        assert!(h.reload_pem(&cert, &other_key).is_err(), "mismatched pair");
        assert!(!h.is_ready(), "failed reload must keep the handle empty");
    }

    #[test]
    fn reload_survives_bad_pem_and_keeps_serving_config() {
        let (cert, key) = self_signed_pair();
        let h = TlsHandle::empty();
        h.reload_pem(&cert, &key).expect("first load");
        assert!(h.is_ready());
        assert!(h.reload_pem("garbage", &key).is_err());
        assert!(h.is_ready(), "failed reload must not clear the old config");
    }
}
