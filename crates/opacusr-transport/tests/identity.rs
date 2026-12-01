//! Integration: strong viewer identities (proto v13). A viewer that
//! offers its Ed25519 device keypair gets a verified fingerprint on the
//! host (the challenge signature binds the key to THIS session); a
//! viewer without an identity stays anonymous as before; a viewer that
//! presents a WRONG signature fails auth (fingerprint-spoofing attempt,
//! recorded in the auth gate).

use std::sync::Arc;

use opacusr_crypto::identity::identity_message;
use opacusr_crypto::IdentityKeypair;
use opacusr_proto::message::{AuthResponse, Hello};
use opacusr_proto::Message;
use opacusr_transport::auth::{host_handshake, viewer_handshake, HostAuth};
use opacusr_transport::secure::SecureSession;
use opacusr_transport::tcp::TcpTransport;
use opacusr_transport::TransportError;

const PW: &str = "identity-test-password";

async fn tcp_pair() -> (SecureSession, Arc<tokio::net::TcpListener>) {
    let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
    let addr = listener.local_addr().unwrap().to_string();
    let vs = SecureSession::new(Box::new(TcpTransport::connect(&addr).await.unwrap()), None);
    (vs, listener)
}

/// Spawn a host handshake on the next accepted connection.
fn spawn_host(
    listener: Arc<tokio::net::TcpListener>,
) -> tokio::task::JoinHandle<Result<HostAuth, TransportError>> {
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let mut session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        host_handshake(
            &mut session,
            Some(PW),
            None, // no TOTP
            "identity-test-host",
            None, // no host ID
            None, // no gate
        )
        .await
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_keypair_yields_a_verified_fingerprint() {
    let (mut vs, host_listener) = tcp_pair().await;
    let host = spawn_host(host_listener);

    let kp = IdentityKeypair::generate();
    viewer_handshake(&mut vs, PW, "identity-viewer", None, Some(&kp))
        .await
        .unwrap();
    let host_auth = host.await.unwrap().unwrap();
    assert_eq!(
        host_auth.viewer_fingerprint.as_deref(),
        Some(kp.fingerprint().as_str())
    );
    assert_eq!(host_auth.viewer_hello.display_name, "identity-viewer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_identity_stays_fingerprint_free() {
    let (mut vs, host_listener) = tcp_pair().await;
    let host = spawn_host(host_listener);

    viewer_handshake(&mut vs, PW, "legacy-viewer", None, None)
        .await
        .unwrap();
    let host_auth = host.await.unwrap().unwrap();
    assert_eq!(host_auth.viewer_fingerprint, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_identity_signature_fails_auth() {
    let (mut vs, host_listener) = tcp_pair().await;
    let host = spawn_host(host_listener);

    // Raw handshake: the viewer's Hello goes FIRST (the host answers it
    // with its own Hello + challenge), then an AuthResponse that claims
    // an identity but signs garbage.
    vs.send_msg(&Message::Hello(Hello {
        proto_version: opacusr_proto::PROTO_VERSION,
        app_version: "test".into(),
        platform: opacusr_proto::Platform::current(),
        display_name: "spoofer".into(),
        is_agent: false,
        host_id: None,
    }))
    .await
    .unwrap();
    let _ = match vs.recv_msg().await.unwrap() {
        Message::Hello(h) => h,
        other => panic!("expected Hello, got {other:?}"),
    };
    let challenge = match vs.recv_msg().await.unwrap() {
        Message::AuthChallenge(c) => c,
        other => panic!("expected AuthChallenge, got {other:?}"),
    };
    let kp = IdentityKeypair::generate();
    let wrong_sig = kp.sign(&identity_message(&[9u8; 16], &[7u8; 16])); // not THIS challenge
    vs.send_msg(&Message::AuthResponse(AuthResponse {
        proof: opacusr_crypto::auth_proof(
            &opacusr_crypto::derive_psk(PW, &challenge.salt, &challenge.kdf).unwrap(),
            &challenge.salt,
            &challenge.nonce,
        ),
        totp: None,
        identity_pub: Some(kp.public_bytes()),
        identity_sig: Some(wrong_sig.to_vec()),
    }))
    .await
    .unwrap();
    match vs.recv_msg().await.unwrap() {
        Message::AuthResult(r) => {
            assert!(!r.ok, "a wrong identity signature must fail auth");
            assert_eq!(
                r.error.as_deref(),
                Some("invalid viewer identity signature")
            );
        }
        other => panic!("expected AuthResult, got {other:?}"),
    }
    // The host side reports the same verdict.
    let host_err = match host.await.unwrap() {
        Err(e) => e.to_string(),
        Ok(_) => panic!("the host must reject an invalid identity"),
    };
    assert!(host_err.contains("authentication"), "{host_err}");
}
