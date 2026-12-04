# OpacusR vs TeamViewer / AnyDesk — feature gap analysis

What the established products have that OpacusR does not, and what is
worth copying. Written 2026-10 against OpacusR v0.4.0 + current main
(zero-infra networking phases 1–2). Vendor feature sets are the publicly
documented ones (TeamViewer Remote / AnyDesk Free–Professional); quotas
and prices change, the structural gaps do not.

Matrix rows refreshed 2026-12 against v0.19.0 WIP: every ❌ that closed
since carries its shipping version; what stayed open stays honest.

The short version: OpacusR already covers the *core* remote-control loop
(streaming, input, files, chat, terminal, unattended access, audio,
clipboard, multi-monitor, adaptive quality) and is **ahead** in openness
(AGPL, self-hosted, no account), security design (documented crypto model,
keychain storage, rate limiting + lockout, time-limited TURN credentials)
and cost (zero-infra mode with automatic endpoint selection). The gaps are
in polish, host-side ergonomics and enterprise niceties.

## Feature matrix

| Feature | TeamViewer | AnyDesk | OpacusR | Where / plan |
| --- | --- | --- | --- | --- |
| Screen streaming + remote input | ✅ | ✅ | ✅ | core (JPEG/H.264/AV1, adaptive quality) |
| Multi-monitor select | ✅ | ✅ | ✅ | shipped (v0.3.0) |
| File transfer | ✅ | ✅ | ✅ | shipped; drag-and-drop into the window + file pickers, both directions (v0.6.0 WIP); folder drops shipped too (v0.19.0 WIP — recursive tree transfer, proto v15 `rel_path`) |
| Chat during session | ✅ | ✅ | ✅ | shipped |
| Remote terminal/PTY | ✅ (PowerShell) | ➖ (TCP tunnel only) | ✅ | shipped (PTY) |
| Clipboard sync | ✅ | ✅ | ✅ | shipped (echo-suppressed) |
| Audio streaming | ✅ | ✅ | ✅ | shipped (WASAPI loopback / cpal, Opus) |
| Unattended access + password | ✅ | ✅ | ✅ | shipped (keychain-stored) |
| **Lock host's physical input** | ✅ | ✅ | ✅ | **shipped (v0.5.0)** — Windows LL hooks swallow physical events (injected remote input passes), Linux evdev grabs; Ctrl+Alt+Del stays available; view-only never locks |
| Session recording | ✅ | ✅ | ✅ | **shipped (v0.6.0 WIP)** — host-side opt-in MP4, viewer REC indicator |
| Two-factor auth (TOTP) for unattended | ✅ | ✅ | ✅ | **shipped (v0.6.0 WIP)** — RFC 6238, lockout-integrated |
| TCP tunneling / port forwarding | ✅ (VPN) | ✅ | ✅ | **shipped (v0.6.0 WIP)** — SSH-style local forwarding, loopback-safe policies |
| Wake-on-LAN / reboot & auto-reconnect | ✅ | ✅ | ➖ | **shipped** — **reboot & auto-reconnect**: the Windows SCM service auto-starts at boot and supervises an agent child in the active console session (v0.10.0), macOS rides a LaunchAgent (RunAtLoad + KeepAlive); the agent re-registers, unattended access resumes; **Wake-on-LAN** (v0.19.0 WIP, proto v17): the session's ⚡ panel asks the connected host to broadcast the magic packet on ITS LAN (six 0xFF + MAC×16, three UDP repeats, optional directed-broadcast address, port 9 default); the MAC lives in the address book (⚡ editor per contact) and the panel quick-picks it. Honest bounds: the target needs Wake-on-LAN enabled in BIOS/UEFI, delivery is best-effort (a sent datagram is not a wake), routed subnets need the directed address, no pre-logon capture (no active console session — nothing to show) |
| Privacy mode (blank host's physical screen) | ✅ | ✅ | ✅ | **shipped (v0.19.0 WIP)** — Linux/X11 per-session Xvfb, the Windows opacusr IddCx virtual-display driver, macOS v1 blanking |
| Remote printing | ✅ | ✅ | ✅ | **shipped (v0.19.0 WIP, both halves)** — proto v12 print channel + the Windows «Microsoft Print To PDF» Local-Port printer + the CUPS backend queue |
| Address book / saved connections | ✅ | ✅ | ✅ | **shipped (v0.6.0 WIP)** |
| Connection history / session log | ✅ | ✅ | ➖ | partial — recent connections ride the address book (v0.6.0 WIP); the agent logs auth events (security.md); no per-session audit log |
| Session stats panel (quality tier, loss) | ✅ | ✅ | ✅ | **shipped (M1 Session UX)** — host-side encode/capture EWMAs, live target fps, lost-frame counter; the «Соединение» transport row (v0.19.0 WIP) |
| Fullscreen/hotkeys, quality presets | ✅ | ✅ | ✅ | **shipped (M1 Session UX)** — F11 + ⛶ drive one fullscreen switch; named presets |
| Remote process/task control | ✅ (sysinfo) | ➖ | ✅ | shipped (v0.19.0 WIP, proto v16 — the «⚙ Процессы» panel: snapshot sorted CPU-descending (pid/name/CPU %/resident memory, cap 400) + two-step-confirmed kill (SIGKILL/TerminateProcess); view-only and mobile hosts refuse gracefully — mobile has no authority over other processes; a snapshot on request, not a live stream) |
| Auto-update (in-app install) | ✅ | ✅ | ✅ | **shipped** — check-on-start (v0.4.0) + the opt-in SHA-256-verified download-and-swap (viewer banner button, `opacusr-agent update`); Authenticode signing remains the last hardening step |
| Mobile client (view/control from phone) | ✅ | ✅ | ✅ | **shipped (M4)** — Android viewer + phone-as-host (APKs on every tag); iOS viewer + ReplayKit host (unsigned IPA; TestFlight = paid account) |
| Multi-viewer observation | ✅ | paid tiers | ✅ | **shipped (M3)** — the `viewers` policy: single / observe (extras forced view-only) / multi=N |
| Whiteboard / annotation | ✅ | ➖ | ❌ | deliberately out of scope (What we will NOT copy below) |
| Voice chat / meetings | ✅ | ➖ | ❌ | likely non-goal (see below) |
| Custom branded clients | ✅ | ✅ | ❌ | likely non-goal (AGPL single binary) |
| LAN auto-discovery (mDNS/Bonjour) | ✅ | ✅ | ✅ | **shipped (serverless phase 3)** — `_opacusr._tcp.local.`, the connect tab lists discovered hosts |
| **Self-hosted signaling + relay** | ➖ (on-prem = enterprise $$) | ✅ (on-prem paid) | ✅ free | shipped |
| **Zero-infra mode (no server at all)** | ❌ | ❌ | ✅ | shipped (embedded signaling + tunnels, docs/serverless.md) |
| **Open source, auditable** | ❌ | ❌ | ✅ AGPL | structural advantage |
| **Documented crypto/threat model** | ❌ | ❌ | ✅ | docs/security.md |

## What we will NOT copy (deliberately)

- Meetings/webinars/whiteboards-as-a-suite — out of scope for a screen
  control tool; the AGPL single-binary simplicity is worth more.
- MDM/monitoring/backup bundles — different product category.
- Account-gated ID routing as the only path — OpacusR's IDs are minted by
  whatever registry you point at (yours, or nobody's in LAN/zero-infra
  mode).

## Prioritized improvement list (input for the roadmap)

**P0 — small, high user-visible value**

1. ~~Lock host input while a viewer is connected~~ — shipped in v0.5.0 (`--lock-input` / GUI checkbox, TeamViewer-style).
2. ~~Address book: saved hosts (name → endpoints + ID), recent connections~~ — shipped in v0.6.0 WIP.
3. ~~Session stats panel + fullscreen hotkeys~~ — shipped (M1 Session UX: one fullscreen switch, named presets, the stats panel with host-side EWMAs + live fps + the lost-frame counter).
4. ~~Drag-and-drop files onto the viewer window~~ — shipped in v0.6.0 WIP (both directions + file pickers; folder drops followed in v0.19.0 WIP — the dropped folder walks into per-file pushes with tree positions, the receiver rebuilds the structure).

**P1 — differentiating security/ops**

5. ~~TOTP second factor for unattended access~~ — shipped in v0.6.0 WIP (RFC 6238, lockout-integrated).
6. ~~Session recording (host-side, opt-in, clearly announced in-session)~~ — shipped in v0.6.0 WIP (host MP4, viewer REC indicator).
7. ~~TCP tunneling over the existing session channel (AnyDesk-style)~~ — shipped in v0.6.0 WIP (SSH-style local forwarding).
8. ~~Reboot-and-reconnect (graceful agent restart; needs Windows service / launchd from M2)~~ — shipped: the Windows SCM service auto-starts at boot and supervises the agent child (v0.10.0), macOS rides the LaunchAgent (RunAtLoad + KeepAlive); the agent re-registers and unattended access resumes. Honest bound: no pre-logon capture (no active console session — nothing to show).
9. ~~Signaling over corporate proxies (HTTP CONNECT/SOCKS5 in the WS client)~~ — shipped in v0.10.0 (SOCKS5 + HTTP CONNECT carrying the signaling WebSocket and the TCP relay, agent `proxy` key + viewer connect form).

**P2 — bigger bets, keep on the roadmap**

10. ~~Privacy mode (Windows dummy display driver; research first)~~ — shipped in v0.19.0 WIP (Linux/X11 Xvfb per session, the Windows opacusr IddCx virtual-display driver, macOS v1 blanking).
11. ~~Remote printing (evaluate effort per OS; possibly CUPS-only first)~~ — shipped in v0.19.0 WIP (proto v12 print channel + Windows PDF Local-Port printer + CUPS backend — no platform left out).
12. ~~Mobile viewer (M4) — the biggest remaining platform gap~~ — shipped (Android viewer + phone-as-host on every release tag; iOS viewer + ReplayKit host as an unsigned IPA; TestFlight waits for the paid Apple Developer account).
13. ~~Auto-update channel with in-app install~~ — shipped (check-on-start since v0.4.0; the opt-in SHA-256-verified download-and-swap completed the channel; Authenticode signing is the last hardening step).

As of the 2026-12 refresh every P0/P1/P2 item above has shipped, and the
folder-drop, process/task-control and Wake-on-LAN leftovers closed too
(all v0.19.0 WIP). What remains from the matrix is only the signing
hardening (Authenticode for the update artifacts, TestFlight/App Store
for iOS — both need paid signing infrastructure). Whiteboards and voice
meetings stay deliberate non-goals.
