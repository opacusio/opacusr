//! Full ACME flow against Pebble (the Let's Encrypt test server) — the
//! ONLY live check of the `acme` feature: account create, order,
//! HTTP-01 answers served by the challenge listener, finalize,
//! certificate pick-up, cache write, reload into the TLS handle, then
//! a second run proving the cache path serves without re-issuing.
//!
//! Needs the pebble binary + its mini CA + its config (from the pebble
//! repo: test/certs/pebble.minica.pem + test/config/pebble-config.json
//! with ABSOLUTE cert paths):
//!   OPACUSR_TEST_PEBBLE_BIN=/path/pebble
//!   OPACUSR_TEST_PEBBLE_CA=/path/pebble.minica.pem
//!   OPACUSR_TEST_PEBBLE_CONFIG=/path/pebble-config.json
//! The test spawns pebble itself with PEBBLE_VA_SITES pointed at the
//! challenge listener, so the HTTP-01 validation is REAL (no
//! ALWAYS_VALID shortcut). Skipped silently without the env trio —
//! CI compiles it, sandbox runs it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use opacusr_server::acme::AcmeConfig;
use opacusr_server::tls::TlsHandle;

fn pebble_paths() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let bin = std::env::var("OPACUSR_TEST_PEBBLE_BIN").ok()?;
    let ca = std::env::var("OPACUSR_TEST_PEBBLE_CA").ok()?;
    let config = std::env::var("OPACUSR_TEST_PEBBLE_CONFIG").ok()?;
    let (bin, ca, config) = (PathBuf::from(bin), PathBuf::from(ca), PathBuf::from(config));
    if !bin.is_file() || !ca.is_file() || !config.is_file() {
        return None;
    }
    Some((bin, ca, config))
}

/// The challenge port must be fixed (pebble's VA dials it before the
/// test learns the bound addr). Uncommon high port; run() binds it.
const CHALLENGE_PORT: u16 = 18643;

struct Pebble {
    child: std::process::Child,
}

impl Pebble {
    fn start(bin: &Path, config: &Path) -> Self {
        let mut child = std::process::Command::new(bin)
            .arg("-config")
            .arg(config)
            .env("PEBBLE_VA_NOSLEEP", "1")
            // REAL validation: the VA must fetch the answer from OUR
            // challenge listener over plain HTTP.
            .env(
                "PEBBLE_VA_SITES",
                format!("http://127.0.0.1:{CHALLENGE_PORT}"),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pebble");
        // Readiness: the ACME endpoint is TLS on :14000 — TCP-open is
        // enough (the Go server answers as soon as the socket binds).
        let mut ready = false;
        for _ in 0..100 {
            if std::net::TcpStream::connect("127.0.0.1:14000").is_ok() {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !ready {
            let _ = child.kill();
            panic!("pebble did not open :14000 within 10 s");
        }
        Self { child }
    }
}

impl Drop for Pebble {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acme_full_flow_against_pebble() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("debug"))
        .with_writer(std::io::stderr)
        .try_init();
    let Some((bin, ca, config)) = pebble_paths() else {
        eprintln!(
            "skipped: set OPACUSR_TEST_PEBBLE_BIN, OPACUSR_TEST_PEBBLE_CA and \
             OPACUSR_TEST_PEBBLE_CONFIG (pebble binary, test/certs/pebble.minica.pem, \
             test/config/pebble-config.json)"
        );
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("acme");
    let pebble = Pebble::start(&bin, &config);

    let cfg = AcmeConfig {
        // "localhost" on purpose: pebble's VA dials
        // http://{identifier}:{httpPort} and the sandbox has no DNS to
        // bend — localhost resolves to 127.0.0.1, where the challenge
        // listener and pebble's configured httpPort point. REAL
        // HTTP-01 validation, no ALWAYS_VALID shortcut.
        domain: "localhost".to_string(),
        cache_dir: cache.clone(),
        http_port: CHALLENGE_PORT,
        contact: vec!["mailto:acme-test@example.org".to_string()],
        staging: false,
        // Pebble's own ACME directory + trust its mini CA.
        directory: Some("https://127.0.0.1:14000/dir".to_string()),
        root_pem: Some(ca),
    };

    let store = opacusr_server::acme::ChallengeStore::default();
    let addr = opacusr_server::acme::bind_challenge_server(CHALLENGE_PORT, &store)
        .await
        .expect("challenge server binds the fixed port");
    assert_eq!(addr.port(), CHALLENGE_PORT);

    let handle = TlsHandle::empty();
    let info = opacusr_server::acme::run(&cfg, &handle, &store)
        .await
        .expect("full ACME flow");
    assert!(!info.cache_hit, "first run must issue");
    assert!(handle.is_ready(), "certificate installed into the handle");

    // Cache artifacts on disk: cert + key + metadata + account.
    for f in ["cert.pem", "key.pem", "cert.json", "account.json"] {
        assert!(cache.join(f).is_file(), "missing cache file {f}");
    }
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cache.join("cert.json")).unwrap()).unwrap();
    assert_eq!(
        meta["directory"].as_str().unwrap(),
        "https://127.0.0.1:14000/dir",
        "metadata remembers the issuing directory"
    );

    // A second run must serve from the cache — no re-issuance (pebble
    // is still alive; a fresh order would flip cache_hit to false) and
    // the SAME challenge server keeps serving (no second bind).
    let handle2 = TlsHandle::empty();
    let info2 = opacusr_server::acme::run(&cfg, &handle2, &store)
        .await
        .expect("cached run");
    assert!(info2.cache_hit, "second run must hit the cache");
    assert!(handle2.is_ready());

    drop(pebble);
}
