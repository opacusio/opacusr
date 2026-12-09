# OpacusR

[![Release](https://img.shields.io/github/v/release/opacusio/opacusr)](https://github.com/opacusio/opacusr/releases/latest)
[![CI](https://github.com/opacusio/opacusr/actions/workflows/ci.yml/badge.svg)](https://github.com/opacusio/opacusr/actions/workflows/ci.yml)
[![Release build](https://github.com/opacusio/opacusr/actions/workflows/release.yml/badge.svg)](https://github.com/opacusio/opacusr/actions/workflows/release.yml)
[![License](https://img.shields.io/github/license/opacusio/opacusr)](LICENSE)

**Open-source remote desktop** — screen sharing, control, file transfer, chat and terminal over a self-hostable transport. Built in Rust: an alternative to TeamViewer / AnyDesk where *you* own the infrastructure.

> 🇷🇺 Russian documentation: [README.ru.md](README.ru.md)

- **License:** AGPL-3.0
- **Status:** v0.19.1 — settings and contacts drawers open again on all platforms (since the egui 0.35 migration they were painted under the home screen — one shared root Ui now), the update banner and Android app bar/system insets restored; iOS viewer (unsigned IPA), macOS ScreenCaptureKit capture + real per-app cursor shapes, Wayland multi-monitor streams + Unicode IME input, stable IDs, audited, hardened, actively developed
- **Platforms:** Windows (DXGI/GDI), Linux (X11 / Wayland via PipeWire), macOS (CoreGraphics), Android (viewer + phone-host)
- **Repository home:** [github.com/opacusio](https://github.com/opacusio)

---

## Why OpacusR

Commercial remote-desktop tools route your sessions through the vendor's cloud. OpacusR is designed so that the **signaling and relay servers are yours**: one small binary (or two Docker containers), WebRTC data channels for direct peer-to-peer traffic, and an encrypted TCP relay as the automatic fallback when a direct connection is impossible.

### Feature set (MVP, implemented)

| Feature | State |
| --- | --- |
| Screen streaming — H.264 (Cisco OpenH264, screen-content tuned) with JPEG fallback, opt-in AV1 (rav1e/rav1d, `codec = "av1"` — 26-70 % fewer bytes on screen content, ~10× slower encode; see [docs/codecs.md](docs/codecs.md)); adjustable quality / scale / fps | ✅ |
| **Adaptive quality** — RTT/FPS-driven tiers, fast-degrade / slow-upgrade hysteresis, manual override wins; named presets (Auto / Best / Balanced / Frugal / Text) hand control back without killing the controller for the session | ✅ |
| **Session stats panel** — tier, receive-vs-target fps, wire bitrate, RTT, host-side encode/capture times (EWMA, 5 s reports), lost-frame counter (seq gaps) | ✅ |
| **LAN discovery (mDNS)** — hosts announce `_opacusr._tcp.local.`; the viewer lists them on the connect tab — no server URL or ID to type on a LAN | ✅ |
| **Multi-monitor** — enumerate + switch monitors mid-session (X11 RandR, GDI, DXGI) | ✅ |
| **Clipboard sync** — both directions with echo suppression | ✅ |
| **View-only mode + ACL** — full / view-only / deny per session and per viewer, with cryptographic device fingerprints (proto v13) | ✅ |
| **Audio** — Windows: system sound (WASAPI loopback); Linux/macOS: mic; Opus 48 kHz mono ~32 kbps | ✅ |
| Remote mouse & keyboard control | ✅ |
| File transfer (chunked, resumable, SHA-256 verified) | ✅ |
| **Remote printing (proto v12)** — host spool dir → viewer's local printer after an explicit per-job prompt (SHA-256 verified, 100 MiB cap); a per-platform virtual printer (`opacusr-agent printer install`) feeds the spool from any app's Print dialog | ✅ |
| Chat | ✅ |
| Interactive terminal (PTY: ConPTY / openpty) | ✅ |
| Unattended access (password, challenge-response) | ✅ |
| Password in the OS keychain (Windows Credential Manager / macOS Keychain / Linux Secret Service), 0600-file fallback | ✅ |
| WebRTC transport (webrtc-rs, DTLS-secured data channels) | ✅ |
| TCP relay fallback + direct LAN TCP | ✅ |
| E2E encryption on every transport (ChaCha20-Poly1305) | ✅ |
| Signaling + relay self-hosted server | ✅ |
| Docker Compose bundle (signaling + coturn) | ✅ |
| Packages: deb (agent + viewer, systemd unit, .desktop) · MSI (WiX) · release CI | ✅ |
| Capture: DXGI Desktop Duplication (Windows), X11 (Linux), Wayland via PipeWire portal (in the default build) | ✅ |

## Quick start

### 1. Run a server (self-hosted)

```bash
# from source
cargo run --release -p opacusr-server
# signaling : ws://0.0.0.0:8080/signal
# health    : http://0.0.0.0:8080/health
# metrics   : http://0.0.0.0:8080/metrics (Prometheus text format)
# tcp relay : 0.0.0.0:8081

# or with Docker (server + coturn STUN/TURN)
cd docker
sed -i "s/CHANGE_ME_opacusr_turn_secret/$(openssl rand -hex 32)/" turnserver.conf
docker compose up -d
```

**Multi-node deployments** (one small cluster instead of one box): nodes
share a peer directory and route signaling to each other over a
node-to-node mesh — a viewer connected to node A reaches a host
registered on node B, and every node serves its own TCP relay (a ticket
is only valid on the node that minted it, so both peers dial the
host's node). The default in-process directory serves a single node;
shared routing needs Redis and a stable identity on every node:

```bash
export OPACUSR_NODE_SECRET=$(openssl rand -hex 32)   # one value per deployment
export OPACUSR_REDIS_URL=redis://redis-host:6379     # shared directory (build with --features store-redis)
export OPACUSR_NODE_ID=eu-1                          # stable node id
export OPACUSR_REGION=eu-central                     # exposed on GET /nodes
export OPACUSR_PUBLIC_URL=ws://eu-1.example.org:8080 # what other nodes dial for mesh links
export OPACUSR_PUBLIC_RELAY=eu-1.example.org:8081    # advertised relay address inside tickets
export OPACUSR_NODES=ws://us-1.example.org:8080      # optional: peer URLs probed before discovery
```

Without the variables nothing changes — the server stays a plain
single node. `GET /nodes` lists the live cluster (ids, regions, mesh
URLs, relay hosts) for geo-DNS / load-balancer frontends; new metrics
`opacusr_node_forwards_total`, `opacusr_node_forward_errors_total` and
`opacusr_node_links` observe the mesh. See
[architecture.md](docs/architecture.md) §5.1 for the routing model.

**TLS everywhere** (built-in `wss://`): the server terminates TLS itself
— with your own certificate pair or with automatic Let's Encrypt
issuance (HTTP-01, challenge port 80 by default):

```bash
opacusr-server --acme-domain wss.example.org --acme-contact admin@example.org
# signaling : wss://0.0.0.0:8080/signal   (TLS terminated in-process)
# health    : https://0.0.0.0:8080/health
# tcp relay : 0.0.0.0:8081                (plain: payloads are E2E-encrypted)
# acme      : cache ./acme, renewal hot-swaps without dropping connections
```

or `--tls-cert/--tls-key` (env `OPACUSR_TLS_CERT`/`OPACUSR_TLS_KEY` — the
agent's embedded listener reads the same pair), or one command of Caddy
in front (`caddy reverse-proxy --from wss.example.org --to 127.0.0.1:8080`).
Dry-run the issuance with `--acme-staging` first. See
[serverless.md](docs/serverless.md) §8.

**Admin dashboard** (`GET /admin`): a self-contained operator page — peers
online (id, name, platform, agent/viewer, heartbeat freshness, connection
age), live relay pipes with per-direction byte rates, unpaired tickets and
the Prometheus counters as cards, refreshed every 2 s. Session payloads
stay invisible (they are E2E-encrypted and never touch the server). The
snapshot is open like `/metrics` until you set
`export OPACUSR_ADMIN_TOKEN=$(openssl rand -hex 16)` — then the page asks
for the token once (kept in the browser) and sends it as a bearer header.
The agent's embedded listener serves the same dashboard and reads the same
env. See [serverless.md](docs/serverless.md) §9.

### 2. Host side (the machine to be controlled)

```bash
cargo run --release -p opacusr-agent -- run --server ws://your-server:8080/signal

# unattended access
opacusr-agent passwd            # prompts for a password
opacusr-agent id                # print this host's registered ID
opacusr-agent config            # print config location & summary

# virtual printer feeding the print spool (Windows: elevated prompt;
# Linux/macOS: sudo)
opacusr-agent printer install   # "OpacusR-Print" printer → spool dir
opacusr-agent printer status
```

Settings live in `~/.config/opacusr/agent.toml` (Linux), `%APPDATA%\opacusr\agent.toml` (Windows), `~/Library/Application Support/opacusr/agent.toml` (macOS). Notable keys: `server_url`, `name`, `password` / `password_in_keychain`, `fps`, `jpeg_quality`, `scale_percent`, `auto_accept_files`, `download_dir`, `lan_port`, `allow_lan` (serve direct `ip:port` sessions on `lan_port` and advertise them via the mDNS `lan` TXT record; default off; sessions still require the password), `ice_urls` (STUN/TURN), `proxy` (outbound proxy for the internet-facing paths — signaling WebSocket and TCP relay: `socks5://[user:pass@]host:port` with default port 1080, or `http://[user:pass@]host:port` with an explicit port; empty = direct; LAN/direct connections bypass it, WebRTC ICE/UDP cannot traverse it — behind strict firewalls the transport ladder lands on the relayed TCP path), `codec` (`auto` | `h264` | `jpeg` | `av1`), `clipboard_sync`, `adaptive_quality`, `incremental_encode` (H.264 incremental/region encode, proto v11: while the screen is pixel-identical the host sends nothing at all, small changes stream as dirty-region patches the viewer composites — default on), `region_max_percent` (max share of the picture a dirty patch may cover before a full-frame encode; default 25), `audio`, `audio_device` (input-device substring; empty = system sound on Linux — the default output's monitor — and default-output loopback on Windows), `capture` (`auto` | `gdi` | `dxgi`, Windows), `default_permission` (`full` | `view-only` | `deny`), `acl_rules` (per-viewer overrides: `peer` matches the self-reported name pre-handshake; `peer_fingerprint` matches a challenge-signed Ed25519 device identity — lower-case hex SHA-256 of the viewer's public key, applied post-handshake, where `deny` terminates the authenticated session and `view-only` forces the mode; a name rule can never widen a fingerprint rule; the viewer's fingerprint is logged on the host for every session), `viewers` (viewer-count policy for concurrent sessions on one host: `single` — the default, one viewer at a time, extra viewers are authenticated and then refused with an honest «host is busy»; `observe` — one viewer controls, extra viewers are forced view-only so a team can watch one host, optional total cap `observe=5`; `multi=N` — up to N simultaneous viewers each keeping its ACL permission, limits capped at 16; verdicts are taken atomically across the signaling, LAN and meeting-code accept paths), `lock_input` (TeamViewer-style: swallow this machine's physical keyboard/mouse while a viewer has full control; Windows LL hooks / Linux evdev grabs, injected remote input still passes, view-only sessions never lock), `privacy_mode` (privacy mode: while a session is active the viewer gets a dedicated virtual display — Xvfb on Linux, the opacusr IddCx virtual monitor on Windows (`driver/iddcx/`, auto-preferred by adapter brand), `privacy_display = auto | off | xvfb:WxH`, a separate desktop the host's physical screens never show; when no virtual display is available the physical displays are blanked instead — a bystander sees a dark monitor while the viewer keeps working; Windows `SC_MONITORPOWER` / X11 `xset dpms force off` / macOS `pmset displaysleepnow`; capture keeps running, fail-open with a notice), auth lockout: `auth_max_attempts` / `auth_window_secs` / `auth_lockout_secs` (defaults 5 / 300 / 60; `0` disables), `turn_api` (fetch time-limited TURN credentials from the server's `GET /turn`; default on), `mdns_advertise` (announce the signaling endpoint over mDNS so viewers on this network can discover the host; default on, `--no-mdns` to disable).

### 3. Viewer side (the controller)

```bash
cargo run --release -p opacusr-app
```

In the GUI: enter the signaling URL, connect, pick the host from the list (or type its ID), enter the access password, and the remote desktop opens. The session window includes the video stream, chat, file-transfer and terminal panels.

### Installing (packages)

**Download:** [latest release](https://github.com/opacusio/opacusr/releases/latest) — `.deb` for Debian/Ubuntu, `.msi` / `.zip` for Windows, `.tar.gz` for macOS and portable Linux. Every asset has a SHA-256 checksum in `SHA256SUMS` (verify with `sha256sum -c SHA256SUMS`).

| Platform | Package | Notes |
| --- | --- | --- |
| Debian/Ubuntu | `opacusr-app_*.deb`, `opacusr-agent_*.deb` | viewer ships a `.desktop` entry + icon; agent ships a systemd **user** unit (`systemctl --user enable --now opacusr-agent`) |
| Windows | `opacusr-*-x64.msi` | installs viewer + agent + server into `Program Files\OpacusR\bin`, Start-menu shortcut, icon embedded |
| macOS / portable | `.tar.gz` per release | unpack and run |
| Android (viewer) | `opacusr-*-android-arm64.apk` | arm64-v8a (Android 7+): download the APK, allow "install from unknown sources" and open it. The phone works as a viewer: same UI, connect by ID or `ip:port` |

Assets are produced automatically on every `v*` tag by [.github/workflows/release.yml](.github/workflows/release.yml) (Linux deb + tar.gz, Windows MSI + zip, macOS tar.gz, Android APK). To build locally: `cargo deb -p opacusr-app -p opacusr-agent` (needs `cargo install cargo-deb`); MSI: see `wix/main.wxs` header; APK: `cargo install cargo-apk` then `cargo apk build -p opacusr-android --release` (needs the Android SDK + NDK).

#### Windows: run the agent as a service

For unattended access that survives reboots, register the built-in Windows service from an elevated prompt:

```bat
opacusr-agent passwd              :: set the unattended password first
opacusr-agent service install     :: registers OpacusRAgent (auto-start)
sc start OpacusRAgent
```

The service is a thin supervisor in session 0: whenever a user is logged on to the console, it spawns a regular `opacusr-agent` **inside that session** (with the user's token, environment and keychain — so the config and the unattended password are the user's own) and stops the instance at logoff, session switch or service stop. Capture and input therefore always run in the interactive session, never in session 0. Other subcommands: `service status`, `service uninstall`. On Linux the systemd user unit plays the same role.

#### macOS: run the agent as a launchd agent

`opacusr-agent service install` registers a per-user **LaunchAgent** (`io.opacusr.agent`) that starts at login and is kept alive by launchd; `service status` / `service uninstall` manage it:

```bash
opacusr-agent passwd              # set the unattended password first
opacusr-agent service install     # writes ~/Library/LaunchAgents/io.opacusr.agent.plist and loads it
opacusr-agent service status
```

The agent already lives in the interactive GUI session, so capture and input work directly — no session-0-style topology is needed. Logs go to `~/Library/Logs/opacusr-agent.log`. On first use macOS asks for **Screen Recording** and **Accessibility** permissions (System Settings → Privacy & Security); grant them once for the binary and the agent keeps working across reboots.

#### Updating

Both binaries check GitHub on startup and show a notice (disable with `OPACUSR_NO_UPDATE_CHECK=1`). The update itself is opt-in:

- **Viewer**: click **Update now** on the yellow banner — the app downloads the release asset for your platform, verifies its SHA-256 against the release's `SHA256SUMS`, swaps the running binary aside (`opacusr.opacusr-old` keeps the previous version for rollback) and asks you to restart.
- **Agent**: `opacusr-agent update` (or `opacusr-agent update --yes` for scripts) — the same download/verify/swap flow.

The checksum is fetched over HTTPS from the same release channel — it protects against corrupted or truncated downloads, but is not a code signature. Portable/tarball installs update in place; deb installs should keep using `apt`/`dpkg` (self-update refuses `/usr`/`/opt` paths), and on Windows the running exe is renamed rather than deleted, so no uninstaller step is needed.

#### Verifying downloads (all OSes)

Every release ships a `SHA256SUMS` file with a checksum per asset. Check your
download before running anything:

- Linux: `sha256sum -c SHA256SUMS` (in the folder with the downloaded files).
- macOS: `shasum -a 256 -c SHA256SUMS` (same).
- Windows (PowerShell): `Get-FileHash -Algorithm SHA256 .\opacusr-<ver>-x64.msi`
  and compare the hash with the matching line in `SHA256SUMS`; or
  `certutil -hashfile opacusr-<ver>-x64.msi SHA256` in cmd.

#### macOS: first launch (Gatekeeper)

Release binaries are **ad-hoc signed**: before packaging, the release workflow
runs `codesign --force --sign -` on each Mach-O. No Apple Developer ID and no
notarization are involved (this is an AGPL project without a paid signing
certificate). A valid signature - even an ad-hoc one - is mandatory on Apple
Silicon: arm64 macOS kills a process whose binary is unsigned or was modified
after signing (e.g. stripped). What remains is the standard one-time Gatekeeper
check on the first launch of a quarantined download: *"opacusr-agent cannot be
opened because the developer cannot be verified."* Any one of these clears it:

```bash
xattr -cr opacusr-*-macos-aarch64/   # clear the quarantine flag on the extracted files
```

- Right-click the binary, choose **Open**, then **Open** in the dialog (the
  bypass is offered only on the first launch).
- Or: System Settings -> **Privacy & Security** -> find the blocked-binary
  notice -> **Open Anyway**.
- Or: run the `xattr -cr` command above; the binary then starts like any
  locally built one.

The signature travels inside the `.tar.gz`; only the quarantine flag that the
browser adds on download triggers the prompt. `sha256sum -c SHA256SUMS` works
as usual.

#### Windows: first launch (SmartScreen)

The MSI and the zip are not Authenticode-signed (no paid code-signing
certificate - this is an AGPL project), so the first run of the installer may
trigger SmartScreen: "Windows protected your PC". That is the expected
behavior for any unsigned download, not a sign of a problem. To proceed:
**More info** -> **Run anyway**. Trust anchors, in order of strength: verify
the `SHA256SUMS` checksum (see above), or build from source -
`cargo build --release`. After the first accepted run Windows remembers the
choice for that file.

### Building

```bash
cargo build --release          # everything
cargo test  --workspace        # 40 tests incl. a full E2E session (H.264 in the loop)
```

Rust 1.75+ (edition 2021). Linux builds need X11 client libraries (`libx11-dev`, `libxi-dev` on Debian/Ubuntu), `libasound2-dev` (audio), and `libpipewire-0.3-dev` + `libspa-0.2-dev` (the PipeWire portal capture for Wayland, part of the default feature set; at runtime only `libpipewire-0.3.so.0` is needed — preinstalled on every desktop distro). NASM is optional (speeds up the bundled OpenH264). Windows capture uses DXGI Desktop Duplication with a GDI fallback (`--capture gdi` to force); macOS uses core-graphics where available (see [docs/platforms.md](docs/platforms.md)).

Optional builds:

```bash
cargo build --release --no-default-features                 # no audio (quick builds on hosts without ALSA headers)
cargo build --release -p opacusr-capture --no-default-features  # no X11/PipeWire capture (stub backend)
```

For the `x86_64-pc-windows-gnu` cross build, `.cargo/config.toml` links
`libgcc`/`libstdc++` statically (no MinGW runtime DLLs needed on the target).
Audio there requires a prebuilt static Opus: set `OPUS_LIB_DIR=<dir>` and
`OPUS_STATIC=1` (audiopus_sys then skips its autogen path).

## Architecture in one minute

```
┌──────────┐  signaling (WS)  ┌────────────┐  signaling (WS)  ┌──────────┐
│  Viewer  │◄────────────────►│  opacusr-  │◄────────────────►│   Host   │
│  (GUI)   │                  │   server   │                  │  (agent) │
│          │   WebRTC data channels (preferred, DTLS)        │          │
│          │◄═══════════════════════════════════════════════►│          │
│          │   TCP direct (LAN) or TCP relay :8081 (fallback)│          │
└──────────┘◄═══════════════════════════════════════════════►└──────────┘
```

- **Signaling** brokers introductions: hosts `Register`, viewers `RequestSession`, both receive each other's SDP/ICE via the server.
- **WebRTC** carries two data channels: `Control` (auth, input, chat, files, terminal) and `Media` (video frames) so a frame burst never delays input.
- **TCP relay** is the fallback: same wire format, multiplexed by 16-byte tickets; the server copies bytes both ways without reading them (they are already E2E-encrypted).
- **Everything above the transport is E2E-encrypted**: Argon2id derives a PSK from the access password, the viewer proves it with an HMAC-SHA256 challenge response, HKDF derives a ChaCha20-Poly1305 session key with counter nonces and replay protection.

Details: [docs/architecture.md](docs/architecture.md) · wire format: [docs/protocol.md](docs/protocol.md) · threat model: [docs/security.md](docs/security.md).

## Workspace layout

| Crate | Purpose |
| --- | --- |
| `opacusr-proto` | Messages, framing, signaling payloads (bincode) |
| `opacusr-crypto` | PSK derivation, challenge-response, session crypto |
| `opacusr-transport` | WebRTC / TCP / relay transports, chunking, secure session, file-transfer engine, signaling client |
| `opacusr-capture` | Screen capture: X11 (RandR multi-monitor), DXGI Desktop Duplication + GDI (Windows), PipeWire portal (Wayland, default feature), test source |
| `opacusr-codec` | JPEG + H.264 (OpenH264) + AV1 (rav1e/rav1d) video codecs behind a `VideoEncoder/Decoder` trait |
| `opacusr-input` | Input injection (enigo), clipboard worker, test doubles |
| `opacusr-server` | axum WebSocket signaling + TCP relay hub |
| `opacusr-agent` | Host daemon: sessions, PTY, audio capture, adaptive quality, ACL, CLI |
| `opacusr-client` | Viewer session state machine (frames, input, audio playback, clipboard) |
| `opacusr-app` | eframe/egui desktop GUI (viewer + host panel) |

## Security notes (short version)

- Passwords are never transmitted; the host verifies an HMAC proof of a per-session nonce.
- Session keys are unique per session (per-session salts); nonce counters prevent replay.
- The relay server never sees plaintext — it forwards sealed frames.
- Config files with credentials are written with mode `0600`.

Read [docs/security.md](docs/security.md) for the full threat model and roadmap items (TURN credentials handling, rate limiting).

## Documentation

| Document | Content |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Crates, data flow, transports, threading model |
| [docs/protocol.md](docs/protocol.md) | Framing, signaling handshake, session handshake, message reference |
| [docs/security.md](docs/security.md) | Crypto design, threat model, known limitations |
| [docs/serverless.md](docs/serverless.md) | Zero-infra networking: connecting without rented servers, automatic path selection |
| [docs/platforms.md](docs/platforms.md) | Per-platform capture/input status and build notes |
| [docs/roadmap.md](docs/roadmap.md) | Planned features: VP9/AV1, audio routing, mobile UI… |
| [docs/comparison.md](docs/comparison.md) | Feature gap analysis vs TeamViewer / AnyDesk, prioritized improvements |

## Contributing

PRs are welcome at [github.com/opacusio/opacusr](https://github.com/opacusio/opacusr). Run `cargo fmt` and `cargo clippy --workspace` before submitting; CI enforces both plus the test suite on Linux, Windows and macOS.

## License

AGPL-3.0 — see [LICENSE](LICENSE). By contributing you agree that your contributions are licensed under the same license.
