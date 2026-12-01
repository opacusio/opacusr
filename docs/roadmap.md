# OpacusR Roadmap

Where OpacusR is heading. Items are grouped by milestone; security items from [security.md](security.md) §10 are folded in where they belong.

## Done

- **v0.1.0** — WebRTC + TCP/relay transports, JPEG streaming, remote input, file transfer, chat, PTY terminal, unattended access, self-hosted signaling/relay, Docker Compose (server + coturn), CI on three OSes.
- **v0.2.0** — H.264 codec (Cisco OpenH264, screen-content tuned, JPEG fallback, `codec` config), unattended password in the OS keychain (Windows Credential Manager / macOS Keychain / Linux Secret Service, 0600-file fallback), packaging: deb (agent + viewer with systemd unit and .desktop), Windows MSI (WiX), release pipeline producing tar.gz/zip/deb/msi on every `v*` tag.
- **v0.3.0** — clipboard sync (both directions, echo-suppressed), view-only mode + ACL policy, adaptive quality (RTT/FPS tiers with hysteresis), DXGI Desktop Duplication (Windows) and PipeWire portal capture (Wayland, experimental), multi-monitor selection, audio streaming (WASAPI loopback on Windows, cpal mic on Linux/macOS, Opus 48 kHz mono).
- **v0.4.0** — startup update check, Wayland fail-fast error, macOS ad-hoc codesign + Gatekeeper first-launch docs, download verification docs (SHA256SUMS + SmartScreen), server hardening: per-IP rate limits, peer/relay-ticket caps, time-limited TURN credentials (`GET /turn`), agent-side auth lockout (sliding-window failure counter with escalating lockout), zero-infra networking design ([serverless.md](serverless.md)).

- **v0.5.0 (unreleased)** — zero-infra networking phases 1–2 shipped: agent `signaling_urls` fan-out, embedded signaling (`--signal-listen`: registry + relay + `/turn` in the agent), viewer `connect = "auto"` endpoint ladder; **host physical-input lock** (`--lock-input` / GUI checkbox, TeamViewer-style: Windows LL hooks swallow physical events while injected remote input passes, Linux evdev grabs, Ctrl+Alt+Del stays available, view-only sessions never lock, fail-open, crash-safe); `--no-default-features` builds for hosts without audio dev headers.

## M1 — Media & experience (next)

- ~~**Audio polish**: Linux system-sound capture without manual device picking (PipeWire monitor), Windows per-device selection, viewer-side volume/mute, WASAPI loopback auto-recovery after default-device changes~~ **done (v0.19.0 WIP)** — an empty `audio_device` on Linux/BSD streams the default sink's "Monitor of …" source through cpal's PulseAudio host (system sound without any picking; hosts without a PA/pw socket fall back to the ALSA `<sink>.monitor` preference, else mic); Windows loops back the first active render endpoint whose friendly name contains `audio_device` (IMMDeviceEnumerator + property store; empty = default output); device invalidation (default-device change, unplugged sink, driver hiccup) rebuilds the capture chain on the CURRENT device after a 2 s backoff, so a mid-session device switch keeps the stream alive; the viewer's session sidebar carries a Громкость slider + 🔇 next to 🔊 (compact toolbar: 🔇 only) — viewer-local gain/mute (`Command::AudioVolume`/`AudioMute`, no wire traffic), values kept before the player exists and applied at first-packet player creation. Shipped in 8ecc53b (+ CI-shape fixes → 1a4985c).
- **Wayland hardening**: ~~promote the PipeWire backend to default after field testing~~ **done** — the portal backend rides in the default feature set next to X11 (one linux artifact, deb `Depends: libpipewire-0.3-0`, CI workspace leg compiles wayland.rs); ~~multi-monitor portal dialogs~~ **done** — the consent dialog multi-selects monitors, each becomes a live selectable stream (node-id screens), and uinput input is per-output mapped through a wl_output + xdg-output layout probe; ~~Wayland IME (Unicode text)~~ **done** — non-ASCII `text()` rides a wtype-style virtual keyboard (`zwp_virtual_keyboard_v1`) with a self-generated XKB keymap carrying the string's Unicode keysyms; ~~DmaBuf zero-copy path~~ **done** — `SPA_PARAM_Buffers` advertises `MemPtr | MemFd | DmaBuf` and dmabuf planes are mmap-imported with `DMA_BUF_IOCTL_SYNC`-bracketed reads (no compositor-side memfd copy).
- **Cursor rendering**: ~~compositor cursor overlay (DXGI pointer shapes / X11 cursor events) so remote viewers always see the pointer~~ **done (v0.6.0 WIP)** — separate `CursorShape`/`CursorPos` messages (Win32 `GetCursorInfo`/`GetIconInfo`, X11 XFixes, macOS real per-app NSCursor shapes); **the native-Wayland follow-up is done too** — the portal stream is negotiated with `CursorMode::Metadata`, the `spa_meta_cursor` block is parsed straight from the PipeWire buffers (byte-level reader `cursor_meta.rs`, per-node serial/sprites in `PwSessionState`, `PwCursor` reads the selected stream's slot so the overlay never jumps between monitors; compositor bitmaps are converted to straight-alpha RGBA; v0.18.0).
- ~~**Session UX**: fullscreen hotkeys, quality presets, session stats panel (tier, encode time, packet loss)~~ **done** — F11 and the ⛶ buttons drive ONE fullscreen switch (chrome-less + native OS fullscreen on desktop, immersive bars on Android); named quality presets (Auto / Best / Balanced / Frugal / Text) in the desktop toolbar combo and as touch buttons in the Android call menu + fullscreen quickbar, with `AdaptiveQuality` (proto v10) re-enabling the host's adaptive controller after a manual setting instead of killing it for the session; the stats panel gained host-side encode/capture EWMAs + the live target fps (`HostStats`, 5 s reports) and a lost-frame counter from `VideoFrame.seq` gaps.
- ~~**VP9/AV1 evaluation** behind the existing codec traits (web-optimized fallback for slow links)~~ **done** — `CodecId::Av1` rides the `VideoEncoder`/`VideoDecoder` traits via the pure-Rust rav1e/rav1d pair (feature `av1` on by default, choice opt-in via `codec = "av1"`); VP9 rejected (no encoder that builds across our five targets without a new C dependency). The pipelined encoder skips ~3-4 capture ticks per (re)build (`Ok(None)`) and trails the capture by the window depth; numbers and guidance in [codecs.md](codecs.md) — default stays H.264 (AV1 encodes ~10× slower at 720p for 26-70 % fewer bytes), the mode targets bandwidth-starved low-fps/scaled-down sessions.
- ~~**H.264 incremental/region encode** for lower CPU on static screens (dirty-rect driven)~~ **done** — the host diffs consecutive frames on a 32×32 block grid (pure memcmp, ~1 ms at 720p): a pixel-identical screen sends NOTHING (no encoder call, no wire traffic, no seq), small changes stream as region patches — a second H.264 context, proto v11 `VideoFrame.region`, the viewer composites patches over its picture — and big changes, the 10 s re-baseline beat and MP4 recording always take the full-frame path. Config: `incremental_encode` (default on), `region_max_percent` (25 %). Numbers in [codecs.md](codecs.md).
- ~~**Privacy mode (virtual display)**~~ **done (v0.19.0 WIP)** — the session can run on a dedicated virtual display: on Linux/X11 the agent spawns a private `Xvfb` server per session and binds capture (`x11rb`), remote input (enigo/XTEST via `Settings::x11_display`) and the cursor overlay (XFixes) to it explicitly — the viewer sees and controls a separate desktop while the physical screens keep showing the user's own (works from X11 and Wayland sessions alike); without Xvfb (`privacy_display = off`/missing binary) or on macOS the v1 display-blanking path stays; on Windows the opacusr IddCx driver below takes the session.
- ~~**Windows IddCx virtual-display driver**~~ **done (v0.19.0 WIP)** — the opacusr driver ships in-repo (`driver/iddcx/`, vendored from the Microsoft IddSample, MIT): one OpacusR-branded virtual monitor with a generated checksum-verified EDID (1920x1080@60, "OpacusR VDD"), a persistent `--persist` devnode mode, the `driver.yml` CI workflow (EWDK build → DriverVer stamp → ephemeral self-signed cert → signed dll/cat → the `opacusrvdd-testsigned-x64` artifact; UMDF-only — no test-signing boot mode needed) and the agent-side auto-preference: privacy mode on Windows captures the opacusr monitor automatically (brand-scoped adapter-description matcher — foreign IddCx drivers are never auto-preferred), v1 blanking stays the fallback. Production attestation signing (EV cert via the Hardware Dev Center) is the release-distribution follow-up; the test-signed artifact stays CI-only.
- ~~**Printing** — large epic: redirect remote documents to the viewer's local printers (virtual printer per platform + a print channel in the protocol)~~ **done (v0.19.0 WIP, both halves)** — proto v12 print channel: the host's print spool (`print_spool_dir`, default `~/OpacusR-Print`) offers `.pdf`/`.png` documents to the connected viewer, which prints them on ITS local printer after an explicit per-job prompt (SHA-256-verified before dispatch, 100 MiB cap, view-only sessions included, spool file consumed only on a delivered success verdict). Second half — the per-platform virtual printers that feed the spool automatically (`opacusr-agent printer install|remove|status`): Windows — the built-in «Microsoft Print To PDF» driver on a Local Port writing `<spool>\print-to-opacusr.pdf` (elevated install, one spooler restart); Linux/macOS — a CUPS backend script + raw queue `opacusr:` that verifies PDF/PNG magic, lands `job<id>-<epoch>-<title>` atomically and chowns it back to the printing user (custom spool via `opacusr:/some/dir` device-URI paths). The v1 frame print stays.

## M2 — Trust & accounts

- ~~**Strong ACL identities**: per-viewer keys / device fingerprints so rules do not depend on self-reported names (today the password is the real gate, see security.md)~~ **done (v0.19.0 WIP, proto v13)** — every viewer desktop build carries a persistent Ed25519 device keypair (`viewer_identity.key` next to `agent.toml`) and signs the per-session auth challenge with it; the host verifies the signature after the password verdict and matches `acl_rules[].peer_fingerprint` against the derived SHA-256 fingerprint post-handshake, where `deny` terminates the authenticated session and `view-only` forces the mode — a name rule can never widen a proven identity's rule, and a wrong identity signature is an auth failure fed into the lockout limiter. Name rules keep deciding pre-handshake as the fallback layer (viewers without an identity, mobile embeds).
- ~~**Agent-side** auth rate limiting & lockout~~ **done (v0.4.0)** — per-path sliding-window counter with escalating lockout (security.md §8.3). Optional TOFU/pinned host fingerprints in the viewer remains.
- ~~**Automatic per-session TURN credential fetch** in clients~~ **done (v0.4.0)** — both sides fetch `GET /turn` at session setup and cache by TTL; server-side minting shipped earlier.
- ~~**Windows service**~~ **done** — `opacusr-agent service
  install/uninstall/status` registers an auto-start SCM service that
  supervises a per-session agent child in the active console session
  (session-0 isolation never touches capture/input).
- ~~**macOS launchd**~~ **done** — `service install` registers
  a per-user LaunchAgent (`io.opacusr.agent`, RunAtLoad + KeepAlive);
  the agent already lives in the interactive session, TCC grants are
  one-time per binary.

## Zero-infra networking (no rented servers)

Design in [serverless.md](serverless.md); goal: a working connection with **0 ₽/mo** of rented infrastructure, with the clients automatically switching to the first path that works.

- ~~**Path ladder** (viewer `connect = "auto"`): LAN direct → P2P/STUN → TURN → TCP relay, with the active mode shown in the UI~~ **done (v0.5.0 ladder; v0.19.0 WIP mode display)** — the ladder shipped with Phase 1: direct-LAN targets (remembered sessions, UDP beacons, mDNS `id` TXT) dial first, then live LAN signaling endpoints, the configured endpoints and the own server; every signaling route mints its own TURN credentials from that endpoint's `GET /turn`, and `TransportChoice::Auto` falls back from WebRTC to the TCP relay inside the route (per-route notices «путь i/N: …» stream into the status line while dialing). The winning rung is now visible: the session stats panel has a «Соединение» row fed by the handshake's `Connected.transport` snapshot (`Transport::describe()` → `tcp(addr)` / `webrtc(dtls,p2p)` / `webrtc(dtls,turn)` / `relay(server)`, the webrtc suffix read from the nominated ICE pair's candidate types at connect; mid-session ICE restarts keep the connect-time label).
- ~~**Phase 1**: `signaling_urls` list on the agent (fan-out registration), viewer auto-connect ladder~~ **done** — supervised per-endpoint reconnect loops; the viewer tries endpoints in order with per-endpoint TURN minting.
- ~~**Phase 2**: embedded signaling listener in the agent + tunnel cookbook (cloudflared / Tailscale Funnel)~~ **done** — `signal_listen = true` serves registry + relay + `/turn` in the agent; cookbook in [serverless.md](serverless.md) §7.
- ~~**Phase 3**: mDNS discovery (`hostname.local`) for LAN addresses~~ **done** — agents advertise `_opacusr._tcp.local.` (best-effort, `mdns_advertise` / `--no-mdns`); the connect tab lists discovered hosts and fills the URL (and the LAN target) on Use; the `lan` TXT carries the direct-LAN port when `allow_lan` is set. See [serverless.md](serverless.md) §5.
- **Phase 4**: manual offer/answer "meeting codes" as the fully serverless fallback.

## M3 — Scale & operations

- **Server v2**: multi-node signaling with a shared registry (Redis/Postgres), horizontal relay scaling, connection routing by region.
- **TLS everywhere by default**: built-in `wss://` with ACME, or documented single-command reverse-proxy setup (Caddy).
- **Metrics & admin UI**: ~~Prometheus endpoint on the server~~ **done** (`GET /metrics`, text exposition 0.0.4: upgrades, registrations, peers, relay tickets/pairs/pipes/bytes, TURN mints, rate limits, build info); session/relay dashboards remain.
- **Meeting-style features**: multi-viewer observation of one host (viewer count policies), ~~session recording (opt-in, host-side)~~ (done, v0.6.0 WIP).
- ~~**Auto-update**~~ **done** — check-on-start + in-app notice since v0.4.0; the opt-in, SHA-256-verified download-and-swap (viewer banner button + `opacusr-agent update`) completes the channel. Authenticode signing remains the last hardening step.

## M4 — Mobile & embed

- **Android**: MediaProjection capture, touch-input mapping, FFI bindings for `SessionClient`, published APKs; remote input (accessibility gestures + IME keyboard for real text/keys).
- **iOS**: ReplayKit broadcast capture, input bridging where iOS allows, TestFlight builds. *(In progress: the full viewer dependency graph — transport/codec/client/agent/app — compiles for `aarch64-apple-ios` with WebRTC cfg-gated off (TCP relay / LAN direct); `opacusr-ios` static shell exposes `opacusr_ios_run()`; next: the Xcode app bundle, then ReplayKit capture.)*
- **Remote keyboard/text input polish** for touch (soft keyboard over `TextInput`).

## Gap analysis (vs TeamViewer / AnyDesk)

Full matrix in [comparison.md](comparison.md). Top of the list:

- **P0**: ~~lock host input during a session~~ (done, v0.5.0); ~~address book + recent connections~~ (done, v0.6.0 WIP); ~~drag-and-drop files~~ (done: both directions + file pickers; folder drops → P1); session stats panel and fullscreen hotkeys (M1).
- **P1**: ~~TOTP second factor for unattended access~~ (done, v0.6.0 WIP — RFC 6238, lockout-integrated); ~~opt-in session recording~~ (done, v0.6.0 WIP — host-side MP4, viewer REC indicator); ~~TCP tunneling over the session channel~~ (done, v0.6.0 WIP — SSH-style local forwarding with loopback-safe policies); reboot-and-reconnect (needs service mode); proxy support for signaling.
- **P2**: privacy mode (dummy display driver — research); remote printing (evaluate); mobile viewer (M4); in-app auto-update install.

## Always

- Keep the E2E test green on every new transport/codec.
- Keep the relay unable to read session content.
- Keep self-hosting simple: one binary + one compose file must remain enough.
- AGPL-3.0 stays.

## Non-goals

- Vendor cloud as the default signaling path (a public relay may be *offered* later, but self-hosting remains first-class).
- Closed-source components or SDKs that would compromise AGPL compliance.
- Sneaking telemetry into clients — diagnostics are opt-in and documented.
