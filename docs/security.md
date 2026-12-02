# OpacusR Security

This document explains the cryptographic design, the trust boundaries and the threat model of OpacusR v0.1.0, plus known limitations and planned improvements. The message flow it describes is specified in [protocol.md](protocol.md).

## 1. Design goals

1. **The password never crosses the wire.** The host verifies *proof* of knowledge, not the password itself.
2. **Every payload is end-to-end encrypted** regardless of transport — WebRTC, LAN TCP or relay. The relay server forwards sealed bytes it cannot read.
3. **Per-session keys.** Compromising one session's key must not help an attacker against any other session, past or future.
4. **Replay resistance.** A captured, re-sent or re-ordered sealed frame is rejected.
5. **Self-hostable trust.** The only long-lived secret is the access password, chosen and stored by the host owner. No vendor account, no vendor cloud.

## 2. Cryptographic building blocks

| Purpose | Primitive | Crate |
| --- | --- | --- |
| Password stretching (PSK) | Argon2id, 32-byte output | `argon2` |
| Proof of password knowledge | HMAC-SHA256 over a per-session nonce | `hmac`/`sha2` |
| Session key derivation | HKDF-SHA256 (`info = "opacusr-session-v1"`) | `hkdf` |
| Payload encryption | ChaCha20-Poly1305 AEAD | `chacha20poly1305` |
| Comparison of proofs | constant-time equality | manual XOR-OR loop |
| Key hygiene | keys wrapped in `Zeroizing` | `zeroize` |

Default Argon2id parameters (`KdfParams`): **m = 8 MiB, t = 1, p = 1**, sent explicitly in every `AuthChallenge` so both sides agree.

## 3. Authentication flow

```
salt  = random 16 B (per session, host-chosen)
nonce = random 16 B (per session, host-chosen)

PSK          = Argon2id(password, salt)             [both sides]
proof        = HMAC-SHA256(PSK, nonce ‖ salt)       [viewer]
host recomputes and compares in constant time

session_salt = random 16 B (host, delivered only after proof passes)
session_key  = HKDF-SHA256(ikm=PSK, salt=session_salt, info="opacusr-session-v1")
```

Consequences:

- A passive observer of the handshake sees `salt`, `nonce`, `proof` — none of which is reversible to the password. The HMAC proof is bound to this session's nonce, so it cannot be replayed in a later session.
- `session_salt` is only ever sent *after* successful proof verification, so an unauthenticated peer never learns the salt that derives the session key.
- Password change takes effect immediately for new sessions (nothing password-derived is persisted server-side).

## 4. Session encryption

`SessionCrypto` (`opacusr-crypto`) seals every frame after the handshake:

- **Nonce discipline:** 12-byte counter nonce = `4 zero bytes ‖ u64 BE counter`. Independent `send_counter`/`recv_counter` per direction, so counters never collide between the two peers and never repeat under one key.
- **Associated data:** the 8-byte big-endian counter is the AEAD AAD — a frame cannot be transplanted to another sequence position.
- **Replay handling:** strict — `recv_counter` must match the envelope counter exactly. A duplicate, reordered or skipped frame returns `CryptoError::Replay`, and per the implementation's contract a corrupted stream is **fatal**: the peers tear the session down rather than resync. (The underlying transports are reliable and ordered — TCP or SCTP — so a mismatch always means tampering or a broken peer, not ordinary loss. A sliding-window resync mode is a roadmap item if lossy datagram transports are added.)

## 5. Trust boundaries

| Component | Trusts | Sees |
| --- | --- | --- |
| Signaling server | nobody | peer IDs, display names, SDP/ICE blobs (routing metadata), not session content |
| Relay server | nobody | sealed frames, ticket bytes, byte counts; not plaintext |
| Viewer | its user, host's password (entered by user) | host screen, files it accepts |
| Host agent | its owner's password | viewer input events, files it accepts |

What the infrastructure *can* do: correlate peer IDs and timing, refuse service, drop connections. What it *cannot* do: read screens, input, chat, file contents or terminal I/O; inject input (frames are AEAD-authenticated); impersonate a peer (HMAC proof requires the password).

## 6. Threat model

**Considered adversaries:**

1. **Passive network observer** (ISP, Wi-Fi snooper) — defeated by AEAD + key agreement above; sees only sizes/timing.
2. **Malicious relay/signaling operator** — cannot read or modify session content; can DoS (see limitations).
3. **Man in the middle between viewer and host** — authentication is password-based; an MITM that does not know the password cannot produce a valid proof, and cannot hijack after auth without the session key. Note: this model assumes the *user* verifies they are connecting to the intended host (ID/name), as there is no PKI web-of-trust in v0.1.0.
4. **Local attacker on the host** — outside scope for session crypto; mitigations are filesystem-level (config `0600`, see §8).
5. **Replay/injection attacker** — counter+AAD scheme rejects everything except exact in-order continuation.

**Out of scope:** compromises of the endpoints themselves (keyloggers, screen scrapers on the host), side channels, traffic-analysis-resistant cover traffic.

## 7. Access policy (v0.3.0)

- **View-only is enforced host-side.** In a view-only session the agent drops input and explicitly refuses file-transfer and terminal requests regardless of what the viewer sends. The viewer is told via `SessionAccept.view_only` and disables its input path too — but never trust the client: the host decides.
- **ACL (access control list).** `default_permission = full | view-only | deny` sets the policy for unattended connections; `acl_rules` override it per viewer. Two matching layers: (1) *pre-handshake* rules match the viewer's **self-reported display name** (case-insensitive; a rule with an empty `peer_fingerprint`) and decide before the handshake, exactly as they always have — a convenience layer, not authentication; (2) since proto v13, rules with a non-empty `peer_fingerprint` match a **cryptographically proven device identity**: the viewer signs the per-session challenge (`nonce ‖ salt`) with its persistent Ed25519 key (`viewer_identity.key` next to `agent.toml`), the host verifies the signature after the password verdict and derives a fingerprint (lowercase hex SHA-256 of the public key). A fingerprint rule is applied after the handshake and can only NARROW the earlier decision: `deny` terminates the authenticated session, `view-only` forces view-only — a self-reported name can never widen a proven identity's rule. A wrong identity signature is an auth failure (recorded by the lockout limiter): knowing the password does not authorize claiming someone else's fingerprint. Viewers without an identity (older builds, opted-out, or mobile embeds passing no key) ride the name layer only.
- **Attended consent** always wins: the GUI dialog (full / view-only / deny) or the CLI prompt overrides ACL defaults for that session.
- **Viewer-count policy (`viewers`).** A host accepts a bounded number of simultaneous sessions: `single` (the default) refuses every viewer beyond the first with an explicit «host is busy» reason, `observe` keeps exactly one controller and forces every additional viewer into a view-only session (optional total cap `observe=5`), `multi=N` admits up to N simultaneous viewers each keeping its ACL/consent permission. The verdicts are taken atomically (a mutex-guarded census counts live sessions and live controllers) on every accept path — signaling (WebRTC and relay), the LAN listener, meeting codes — so racing requests (fan-out endpoints, a second connection mid-negotiation) cannot both slip through the limit. Ordering with authentication: a refused viewer is still run through the FULL password handshake first — the lockout limiter keeps counting wrong proofs on the busy path, and only a password-proven viewer ever learns that the host is busy. The policy narrows but never widens: a forced-observer decision can only downgrade a viewer to view-only (enforced host-side like every other view-only mode), and ACL/consent still decide the permission of every admitted session.
- **Clipboard sync** transfers up to 512 KiB of text per event in both directions. Both sides keep an echo-suppression shadow (text they just sent or applied) so a sync does not ping-pong. Treat clipboard contents as sensitive: sync can be disabled per session (viewer toolbar) or globally (`clipboard_sync = false`).
- **Audio** is opt-in per session (viewer sends `AudioControl`) and globally (`audio = false` disables it); Windows captures the default output device's loopback, Linux/macOS capture the configured input device.

## 8. Known limitations (v0.3.0)

1. **Password storage on Linux without a Secret Service.** On Windows and macOS the unattended password lives in the OS keychain (Credential Manager / Keychain). On Linux it goes to GNOME Keyring/KWallet via the Secret Service; when no provider runs (headless servers), the agent falls back to the `agent.toml` field (mode `0600`). It must be recoverable to compute Argon2id for every challenge; hashed storage would break unattended verification.
2. **The pre-handshake ACL layer still trusts names.** Since proto v13 a name rule can be superseded by a `peer_fingerprint` rule bound to a challenge-signed Ed25519 device identity (§7) — but a viewer that offers no identity is admitted by its self-reported name until the password gate. Fingerprint rules are opt-in per viewer; pinning the host's own identity on the viewer side (server-op-perated TOFU) remains future work.
3. **Auth lockout is global per accept path.** Both layers are rate-limited now: the *server* limits new signaling connections and `/turn` requests per IP (`OPACUSR_RATE_MAX` per `OPACUSR_RATE_WINDOW_SECS`, default 20 per 10 s), caps concurrently registered peers (`OPACUSR_MAX_PEERS`, default 1024) and outstanding relay tickets (8 per peer, 4096 server-wide); the *agent* counts failed password proofs per accept path (signaling / LAN) and, after `auth_max_attempts` (default 5) failures within `auth_window_secs` (default 300 s), refuses new handshakes for `auth_lockout_secs` (default 60 s, doubling per consecutive lockout, capped at 15 min; `0` disables). The budget is shared across all peers of the path — rotating peer IDs or display names does not reset it — so an online brute-force is throttled to a trickle. The trade-off: a flood of wrong attempts also delays legitimate viewers; the lockout is short and escalates, so a human simply retries a minute later. Keep using a strong random password; a reverse proxy with stricter limits adds defense in depth.
4. **WebRTC DTLS certificates are ephemeral** (generated per connection by webrtc-rs). Combined with the password handshake this is acceptable, but pinned/fingerprinted certs would harden the first connection.
5. **TURN credentials** (when using coturn) can be time-limited: set `OPACUSR_TURN_SECRET` to coturn's `static-auth-secret` and the server mints short-lived credentials at `GET /turn` (coturn REST API: HMAC-SHA1 over the expiry timestamp, `OPACUSR_TURN_TTL_SECS`). The agent and the viewer fetch the minted pair automatically at WebRTC session setup (`turn_api = true`, cached for the server-declared TTL, STUN-only fallback when the server does not mint — a 503 disables the fetch for the run). Fetching over plain `ws://` crosses the network unencrypted — put the server behind TLS (`wss://`) for internet-facing deployments.
6. **Strict in-order crypto** means a transport that reorders frames (none today) would require a resync mechanism before use.

## 9. Operational hardening checklist (self-hosting)

- Generate the access password with a password manager (≥ 20 random characters); `opacusr-agent passwd` prompts without echo.
- Let `opacusr-agent passwd` store the password in the OS keychain (default); use `passwd --file` only on systems without a keychain. Keep `agent.toml` permissions at `0600` (default on Unix) in that case; on Windows keep it under the user profile, not a shared location.
- Terminate signaling on TLS in production: put `opacusr-server` behind Caddy/nginx (`wss://`) — the server itself speaks plain `ws://`, so TLS is the proxy's job.
- Set a unique coturn `static-auth-secret` (`openssl rand -hex 32`); the bundled config already disables coturn's CLI, see `docker/turnserver.conf`.
- Give the signaling server the same TURN secret (`OPACUSR_TURN_SECRET` in `docker/.env`) so it mints time-limited credentials at `GET /turn` — fetch those instead of sharing the static secret.
- Tune the built-in limits for the deployment: `OPACUSR_MAX_PEERS` (1024), `OPACUSR_RATE_MAX` (20), `OPACUSR_RATE_WINDOW_SECS` (10).
- Tune the agent-side lockout too: `auth_max_attempts` (5), `auth_window_secs` (300), `auth_lockout_secs` (60). With defaults, a sustained brute-force is capped at ~20 password guesses per hour even after repeated lockouts (5 per 15-minute cycle at the escalation cap).
- Monitor `/health` and logs (`RUST_LOG=info`); every auth failure is logged by the agent.
- Restrict the relay port (8081) and signaling (8080) at the firewall to the networks that need them.

## 10. Roadmap (security items)

- ~~OS keychain for the unattended password~~ **done in v0.2.0** (Windows Credential Manager / macOS Keychain / Secret Service with a vendored libdbus; file fallback).
- ~~Per-session TURN credential minting (coturn REST API) driven by the signaling server~~ **shipped end-to-end** — server-side minting (`GET /turn` with `OPACUSR_TURN_SECRET`) plus automatic fetch in the agent and the viewer (`turn_api = true`, see §8.5).
- Optional TOFU/pinned host fingerprints shown in the viewer UI.
- ~~Auth attempt rate limiting and lockout in the agent~~ **shipped** — sliding-window failure counter with escalating lockout per accept path (see §8.3); server-side connection and ticket limits shipped earlier.
- View-only / scoped permission modes.
- Sliding-window replay resync (enables future datagram transports).
