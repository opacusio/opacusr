//! Shared password handshake between viewer and host.
//!
//! Flow (control channel, plaintext-safe: only public values cross the wire
//! before encryption is enabled):
//! 1. both sides exchange `Hello` (protocol version check);
//! 2. host → viewer: `AuthChallenge { salt, nonce, kdf }`;
//! 3. viewer → host: `AuthResponse { proof = HMAC-SHA256(psk, salt‖nonce),
//!    optional device identity: Ed25519 pubkey + a signature over the same
//!    challenge (proto v13) }`;
//! 4. host → viewer: `AuthResult { ok, session_salt }`;
//! 5. both derive the ChaCha20-Poly1305 session key via HKDF and enable the
//!    application-level cipher in [`SecureSession`].

use std::time::Duration;

use opacusr_crypto::identity::{
    fingerprint_of, identity_message, verify as identity_verify, IdentityKeypair, SIGNATURE_LEN,
};
use opacusr_crypto::{auth_proof, ct_eq, derive_psk, derive_session_key, random_bytes};
use opacusr_proto::message::{AuthChallenge, AuthResponse, AuthResult, Hello, KdfParams};
use opacusr_proto::Message;

use crate::lockout::{AuthGate, GateDecision};
use crate::{SecureSession, TransportError};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Result of a completed handshake on the viewer side.
pub struct ViewerHandshake {
    pub host_hello: Hello,
    /// Session key already installed into the [`SecureSession`].
    pub session_key: [u8; 32],
}

/// Viewer side of the handshake. `totp: Option<&str>` — the RFC 6238 code
/// typed by the user (hosts that require a second factor verify it in
/// addition to the password). `identity: Option<&IdentityKeypair>` — the
/// viewer's device keypair: when present, the auth challenge is signed
/// with it (`AuthResponse.identity_pub` + `identity_sig`, proto v13) so
/// the host can bind fingerprint-based ACL rules to a proven device
/// identity instead of the self-reported display name.
pub async fn viewer_handshake(
    session: &mut SecureSession,
    password: &str,
    display_name: &str,
    totp: Option<&str>,
    identity: Option<&IdentityKeypair>,
) -> std::result::Result<ViewerHandshake, TransportError> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let hello = Hello {
            proto_version: opacusr_proto::PROTO_VERSION,
            app_version: env!("CARGO_PKG_VERSION").into(),
            platform: opacusr_proto::Platform::current(),
            display_name: display_name.into(),
            is_agent: false,
            // Only hosts carry an assigned ID.
            host_id: None,
        };
        session.send_msg(&Message::Hello(hello)).await?;

        let host_hello = match session.recv_msg().await? {
            Message::Hello(h) => h,
            Message::SessionReject(r) => {
                return Err(TransportError::Other(format!(
                    "host rejected the session: {}",
                    r.reason
                )));
            }
            other => {
                return Err(TransportError::Other(format!(
                    "expected Hello, got {other:?}"
                )));
            }
        };
        if host_hello.proto_version != opacusr_proto::PROTO_VERSION {
            return Err(TransportError::Other(format!(
                "protocol version mismatch: host {}, viewer {}",
                host_hello.proto_version,
                opacusr_proto::PROTO_VERSION
            )));
        }

        let challenge = match session.recv_msg().await? {
            Message::AuthChallenge(c) => c,
            other => {
                return Err(TransportError::Other(format!(
                    "expected AuthChallenge, got {other:?}"
                )))
            }
        };
        let psk = derive_psk(password, &challenge.salt, &challenge.kdf)
            .map_err(|e| TransportError::Other(format!("kdf: {e}")))?;
        let proof = auth_proof(&psk, &challenge.salt, &challenge.nonce);
        // Device identity: sign the same challenge material the password
        // proof is bound to (nonce ‖ salt). A per-session nonce makes the
        // signature unrepeatable and untransplantable.
        let (identity_pub, identity_sig) = match identity {
            Some(kp) => {
                let msg = identity_message(&challenge.nonce, &challenge.salt);
                (Some(kp.public_bytes()), Some(kp.sign(&msg).to_vec()))
            }
            None => (None, None),
        };
        session
            .send_msg(&Message::AuthResponse(AuthResponse {
                proof,
                totp: totp.map(str::to_string),
                identity_pub,
                identity_sig,
            }))
            .await?;

        let result = match session.recv_msg().await? {
            Message::AuthResult(r) => r,
            other => {
                return Err(TransportError::Other(format!(
                    "expected AuthResult, got {other:?}"
                )))
            }
        };
        if !result.ok {
            return Err(TransportError::Other(
                result
                    .error
                    .unwrap_or_else(|| "authentication failed".into()),
            ));
        }

        let key = derive_session_key(&psk, &result.session_salt);
        session.enable_crypto(*key);
        Ok(ViewerHandshake {
            host_hello,
            session_key: *key,
        })
    })
    .await
    .map_err(|_| TransportError::Timeout)?
}

/// Host-side decision about an incoming viewer.
pub struct HostAuth {
    pub viewer_hello: Hello,
    pub session_key: [u8; 32],
    /// Verified viewer device fingerprint (lowercase hex SHA-256 of the
    /// Ed25519 public key) — `Some` only when `AuthResponse` carried an
    /// identity the host successfully verified against the challenge.
    /// Fingerprint-based ACL rules are matched against this AFTER the
    /// handshake (the pre-handshake layer only ever sees the name).
    pub viewer_fingerprint: Option<String>,
}

/// Host side of the handshake. `password: Option<&str>` — `None` rejects
/// the session outright (no unattended password configured; an empty
/// string is *not* accepted either — pass `None` when nothing is set).
///
/// `host_id: Option<PeerId>` — this host's assigned 9-digit ID, sent to
/// the viewer inside the `Hello` (new field; older viewers ignore it).
/// It lets the viewer verify it dialed the right machine on direct-LAN
/// attempts and remember `ID → ip:port` for reconnects.
///
/// `gate: Option<&AuthGate>` — shared auth-failure limiter. When set, the
/// handshake is refused before any challenge material is sent while the
/// gate is locked, and wrong proofs are recorded (a wrong proof or an
/// invalid identity signature count — see [`crate::lockout`]).
///
/// `totp_secret: Option<&str>` — base32 RFC 6238 secret. When set, the
/// viewer must present a valid code (previous/current/next window) in
/// `AuthResponse.totp` in addition to the correct password; failures are
/// recorded in the gate just like wrong passwords.
///
/// When `AuthResponse` carries a device identity (`identity_pub` +
/// `identity_sig`, proto v13), the signature over the challenge is
/// verified after the password/TOTP verdict; an invalid identity is an
/// auth failure (recorded in the gate) — it means a password-knowing peer
/// tried to claim a fingerprint it does not own. On success the derived
/// fingerprint lands in [`HostAuth::viewer_fingerprint`].
pub async fn host_handshake(
    session: &mut SecureSession,
    password: Option<&str>,
    totp_secret: Option<&str>,
    display_name: &str,
    host_id: Option<opacusr_proto::PeerId>,
    gate: Option<&AuthGate>,
) -> std::result::Result<HostAuth, TransportError> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let viewer_hello = match session.recv_msg().await? {
            Message::Hello(h) => h,
            other => {
                return Err(TransportError::Other(format!(
                    "expected Hello, got {other:?}"
                )))
            }
        };
        if viewer_hello.proto_version != opacusr_proto::PROTO_VERSION {
            let _ = session
                .send_msg(&Message::SessionReject(
                    opacusr_proto::message::SessionReject {
                        reason: format!(
                            "protocol version mismatch (host {}, viewer {})",
                            opacusr_proto::PROTO_VERSION,
                            viewer_hello.proto_version
                        ),
                    },
                ))
                .await;
            return Err(TransportError::Other("protocol version mismatch".into()));
        }
        // Gate check *after* the Hello is consumed: the rejection must go
        // out on a drained socket, otherwise Windows answers with RST
        // (unread data) and the viewer never sees the reason. The lockout
        // still refuses before any challenge material is sent.
        if let Some(gate) = gate {
            if let GateDecision::Locked(wait) = gate.check() {
                let secs = wait.as_secs().max(1);
                tracing::warn!(target: "opacusr",
                    "auth lockout active; refused a handshake ({secs} s left)");
                let _ = session
                    .send_msg(&Message::SessionReject(
                        opacusr_proto::message::SessionReject {
                            reason: format!(
                                "authentication locked out after repeated failures; retry in {secs} s"
                            ),
                        },
                    ))
                    .await;
                return Err(TransportError::Other(
                    "authentication locked out".into(),
                ));
            }
        }

        let hello = Hello {
            proto_version: opacusr_proto::PROTO_VERSION,
            app_version: env!("CARGO_PKG_VERSION").into(),
            platform: opacusr_proto::Platform::current(),
            display_name: display_name.into(),
            is_agent: true,
            host_id,
        };
        session.send_msg(&Message::Hello(hello)).await?;

        let password = match password {
            Some(p) => p,
            None => {
                let _ = session
                    .send_msg(&Message::SessionReject(
                        opacusr_proto::message::SessionReject {
                            reason: "no password configured on the host".into(),
                        },
                    ))
                    .await;
                return Err(TransportError::Other(
                    "no password configured on the host".into(),
                ));
            }
        };

        let salt = random_bytes::<16>();
        let nonce = random_bytes::<16>();
        let kdf = KdfParams::default();
        session
            .send_msg(&Message::AuthChallenge(AuthChallenge { salt, nonce, kdf }))
            .await?;

        let response = match session.recv_msg().await? {
            Message::AuthResponse(r) => r,
            other => {
                return Err(TransportError::Other(format!(
                    "expected AuthResponse, got {other:?}"
                )))
            }
        };
        let psk = derive_psk(password, &salt, &kdf)
            .map_err(|e| TransportError::Other(format!("kdf: {e}")))?;
        let expected = auth_proof(&psk, &salt, &nonce);

        let (mut ok, mut error) = if !ct_eq(&expected, &response.proof) {
            if let Some(gate) = gate {
                match gate.record_failure() {
                    Some(lock) => tracing::warn!(target: "opacusr",
                        "auth failed: wrong password (lockout engaged for {} s)",
                        lock.as_secs()),
                    None => tracing::warn!(target: "opacusr", "auth failed: wrong password"),
                }
            }
            (false, Some("wrong password".to_string()))
        } else if let Some(secret) = totp_secret {
            // Password proof is valid — the second factor decides.
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let good = response
                .totp
                .as_deref()
                .map(|code| opacusr_crypto::totp::verify_totp(secret, code, now))
                .unwrap_or(false);
            if good {
                (true, None)
            } else {
                if let Some(gate) = gate {
                    match gate.record_failure() {
                        Some(lock) => tracing::warn!(target: "opacusr",
                            "auth failed: invalid 2FA code (lockout engaged for {} s)",
                            lock.as_secs()),
                        None => tracing::warn!(target: "opacusr", "auth failed: invalid 2FA code"),
                    }
                }
                (false, Some("invalid 2FA code".to_string()))
            }
        } else {
            (true, None)
        };

        // Device identity (proto v13): verify the challenge signature and
        // derive the fingerprint. Only evaluated after the password
        // verdict — a wrong password is already an auth failure, and a
        // valid password with an INVALID identity is still an auth
        // failure (fingerprint spoofing attempt). Half-present identity
        // (pub without sig or vice versa) is treated the same way.
        let mut viewer_fingerprint: Option<String> = None;
        if ok {
            let pair_ok = match (response.identity_pub, response.identity_sig) {
                (Some(pub_bytes), Some(sig)) => {
                    let msg = identity_message(&nonce, &salt);
                    // The wire carries the signature as a Vec (serde has
                    // no array impls past 32) — wrong length = broken
                    // peer, treated as an invalid identity.
                    if sig.len() == SIGNATURE_LEN {
                        let mut sig_bytes = [0u8; SIGNATURE_LEN];
                        sig_bytes.copy_from_slice(&sig);
                        if identity_verify(&pub_bytes, &msg, &sig_bytes) {
                            Some(fingerprint_of(&pub_bytes))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                (None, None) => None,
                // Inconsistent identity fields.
                _ => None,
            };
            match pair_ok {
                Some(fp) => viewer_fingerprint = Some(fp),
                None if response.identity_pub.is_some() => {
                    tracing::warn!(target: "opacusr", "auth failed: invalid viewer identity signature");
                    if let Some(gate) = gate {
                        let _ = gate.record_failure();
                    }
                    ok = false;
                    error = Some("invalid viewer identity signature".to_string());
                }
                None => {} // no identity offered — name-based ACL only
            }
        }

        let session_salt = random_bytes::<16>();
        session
            .send_msg(&Message::AuthResult(AuthResult {
                ok,
                error,
                session_salt,
            }))
            .await?;
        if !ok {
            return Err(TransportError::Other("viewer failed authentication".into()));
        }
        if let Some(gate) = gate {
            gate.record_success();
        }

        let key = derive_session_key(&psk, &session_salt);
        session.enable_crypto(*key);
        Ok(HostAuth {
            viewer_hello,
            session_key: *key,
            viewer_fingerprint,
        })
    })
    .await
    .map_err(|_| TransportError::Timeout)?
}
