# Zero-infra networking: connecting without renting servers

How to use OpacusR without paying for a VPS, and how the clients should
automatically pick the first working path. Status: **phases 1–2 shipped** —
multi-endpoint fan-out, the embedded signaling server in the agent and the
viewer-side endpoint ladder are implemented; phases 3–4 are tracked in
[roadmap.md](roadmap.md). Everything described here builds on
pieces that already ship (LAN mode, WebRTC ICE, the TCP relay fallback,
`GET /turn`); the new work is glue, not new transports.

## 1. Why there is nothing to rent

The signaling server is the only component that needs a *public* address
today, and it does three small jobs: a peer registry (name → online),
relaying offer/answer SDP, and minting TURN credentials. For one agent
(and realistically up to a handful) the registry holds one entry. That job
fits comfortably inside:

1. the agent binary itself (it already embeds the whole transport stack),
2. a free tunnel in front of it, or
3. a mesh VPN address that needs no public exposure at all.

Media never depends on the signaling host in the happy path: WebRTC tries
direct P2P first and only falls back to relay. The relay itself can be the
same free-tunneled host over TCP when TURN is unavailable.

## 2. The connection ladder (automatic path selection)

The viewer probes paths top-down and uses the first one that completes the
session handshake. The winning rung is shown in the session stats panel's
«Соединение» row (the transport snapshot the handshake reports):
«LAN напрямую (addr)» for L0, «WebRTC P2P (прямой/STUN)» for L1,
«WebRTC через TURN» for L2 and «TCP-релей (server)» for L3 — so the user
always knows what is carrying the session. The label is a connect-time
snapshot (read from the nominated ICE pair's candidate types); mid-session
ICE restarts keep it. The connect status line additionally streams the
dialing progress («путь i/N: …»).

| # | Path | Needs | Monthly cost | When it wins |
| --- | --- | --- | --- | --- |
| L0 | LAN direct TCP (`ip:port`, mDNS name) | nothing | 0 | viewer and agent on one network |
| L1 | WebRTC P2P, host + server-reflexive candidates | public STUN (free) | 0 | at least one side has a "good" NAT (no symmetric×symmetric) |
| L2 | WebRTC via TURN | a reachable TURN server | 0¹ | both sides symmetric NAT / UDP blocked |
| L3 | TCP relay through the signaling host | the tunneled agent (below) | 0 | UDP fully blocked, L2 unreachable |

¹ Free options, see §4: coturn on the agent's own router (port-forwarding)
or free-tier managed TURN (verify current quotas before relying on them).

Auto-switch rules:

- **At connect.** `connect = "auto"` (viewer) runs the ladder with short
  per-step budgets (mDNS 2 s, direct TCP 3 s, ICE gathering 8 s) instead of
  today's either/or choice between a 9-digit ID and `ip:port`.
- **Mid-session.** WebRTC already re-negotiates paths with ICE restarts —
  a laptop moving from Ethernet to mobile keeps the session without user
  action. The TCP transport gets a reconnect ladder that retries each
  configured signaling URL in order.
- **On the agent side.** `signaling_urls` becomes a *list*; the agent
  registers on every URL simultaneously, so a flaky free tunnel never takes
  connectivity down — viewers just use whichever endpoint answers.

## 3. Signaling without a rented server

Three ways to give the viewer an address, cheapest first.

### A. Embedded signaling + free tunnel (public, still free)

Run the registry inside the agent (`opacusr-agent serve --signal-listen`,
phase 2) and expose it with a free tunnel:

- **cloudflared** (Cloudflare Tunnel): free, gives TLS (`wss://`) for free,
  which closes the plaintext-signaling caveat from [security.md](security.md)
  §8.5; no port-forwarding on the router. Note: tunnels proxy TCP/WebSocket
  only — fine for signaling, not for TURN media.
- **Tailscale Funnel**: same idea, TCP 443 in; also free on the personal
  plan.

The viewer URL looks like `wss://agent.example.com/signal`; the agent is
the only machine that must be on.

### B. Mesh VPN, nothing public at all (Tailscale / NetBird / self-hosted headscale)

Both machines join the same tailnet (free personal plans cover individual
use). The viewer connects with the LAN mode over the VPN address
(`100.x.y.z:8081`, i.e. plain `ip:port` — L0 again, zero new code), or the
embedded signaling runs on the tailnet address for the full ID-based flow.
No ports are opened anywhere; the tunnel is WireGuard. This is the most
robust option for one person's machines and needs no router changes.

### C. Manual signaling (fully serverless fallback)

The ultimate no-infra mode, phase 4: the agent renders its WebRTC offer as
a short base64 code; the viewer pastes it, answers with its own code back.
No registry, no tunnel, no DNS — "meeting code" style. Clunkier UX, but it
always works from a clean machine and is the reference implementation that
keeps `SignalingClient` swappable behind a trait (already true — the app
talks to sessions, not to the registry).

## 4. TURN without paying

Only the symmetric×symmetric case needs TURN, and L3 (TCP relay) already
covers connectivity-wise what TURN covers, just over TCP through the
tunneled host. Still, for UDP throughput the options are:

1. **coturn on the agent's own router/NAS** — the repo already ships
   `docker/turnserver.conf`; port-forward 3478 + the relay range. Free,
   uses hardware you own. Set `OPACUSR_TURN_SECRET`, clients fetch
   time-limited credentials from `GET /turn` (shipped in v0.4.0).
2. **Managed free-tier TURN** (Cloudflare Calls TURN, Metered, etc.) —
   quotas change; check them before depending on it. Plug the URLs into
   `ice_urls`; no code change.
3. **A one-off cheap VPS as TURN-only** (~$1–2/mo range) is the last resort
   for people whose routers cannot forward ports; signaling stays free.

## 5. Implementation phases

1. **Ladder + multi-URL signaling** — **shipped**: `signaling_urls` in
   `agent.toml` (the agent registers on every endpoint simultaneously, one
   supervised reconnect loop per endpoint with capped backoff — a flapping
   endpoint never takes the others down); the viewer tries its endpoints
   in order (per-endpoint TURN minting, 25 s budget each) and the first
   handshake that completes wins. Every endpoint assigns the agent its own
   ID; `opacusr-agent id` prints all of them.
2. **Embedded signaling in the agent** — **shipped**: `signal_listen = true`
   (or `--signal-listen`) serves the registry, `/health`, `GET /turn` and
   the TCP relay inside the agent process (`signal_listen_port`, relay on
   port +1, same env knobs as the standalone server), and the agent
   registers on the local endpoint like on any other. The tunnel cookbook
   below makes it reachable from outside for free.
3. **mDNS discovery** — **shipped**: agents advertise
   `_opacusr._tcp.local.` (TXT `path`/`proto`, plus `lan` when
   `allow_lan` is on) while
   running (`mdns_advertise`, `--no-mdns` to disable; best-effort — no
   multicast, no problem); the viewer's connect tab lists discovered
   hosts with a Use button that fills the signaling URL, and a direct
   LAN `ip:port` target when the host advertises one and the ID field
   is empty. Foreign protocol versions are filtered out of the list.
4. **Manual signaling codes** — planned: offer/answer paste flow as the L4
   last-resort path; also unblocks debugging when tunnels/registries are
   broken.

## 6. Security notes

- Free tunnels terminate TLS for us: signaling rides `wss://` everywhere,
  which fixes today's "plain ws:// crosses the network unencrypted" caveat
  for internet-facing use.
- Embedded signaling shrinks the trust surface: no third-party host sees
  peer metadata, and the registry has exactly one peer.
- The password handshake, lockout and rate limits apply unchanged on every
  path (LAN and signaling are separate accept paths — see
  [security.md](security.md) §8.3); TURN credentials stay time-limited
  regardless of where coturn runs.
- Manual codes (phase 4) must be shown with the same fingerprint warnings
  as SSH host keys on first use (TOFU is a roadmap item in
  [security.md](security.md) §10).

## 7. Tunnel cookbook (phases 1–2, ready to copy)

The agent serves everything itself; the tunnel only has to carry HTTPS
(`wss://` signaling + `GET /turn`). Media does NOT ride the tunnel —
WebRTC connects peer-to-peer (or via TURN, §4).

**Cloudflare Tunnel (free, no account for quick tunnels):**

```bash
# on the agent machine — prints a https://<something>.trycloudflare.com URL
cloudflared tunnel --url http://localhost:8080
```

Put that URL (with `wss://` instead of `https://`) into both sides:

```toml
# agent.toml
signal_listen = true
signal_listen_port = 8080
signaling_urls = ["wss://<something>.trycloudflare.com/signal"]
```

The viewer enters the same URL in its endpoint list (GUI settings or
`signaling_urls`) and connects by the agent's ID shown for that endpoint.
Named tunnels (free Cloudflare account) give a stable hostname instead of
the per-run random one.

> **Verified (v0.5.0):** `opacusr-agent run --signal-listen --demo` behind a
> quick tunnel answers `GET /health` through the public URL with
> `opacusr-server 0.5.0 — peers: 1`. Two practical notes: the first request
> after the tunnel prints its URL can take a few seconds while the edge
> connection registers, and on networks where outbound UDP is blocked add
> `--protocol http2` (default QUIC over UDP/7844 then stalls; http2 rides TCP).

**Tailscale (free personal plan, nothing public):**

```bash
# on the agent machine, after `tailscale up`
tailscale serve --bg 8080   # https://<machine>.<tailnet>.ts.net → localhost:8080
```

Point `signaling_urls` at `wss://<machine>.<tailnet>.ts.net/signal` on both
sides. Traffic never leaves the tailnet; `tailscale funnel 8080` makes it
public if ever needed. The LAN mode (`ip:port`) also works over the
100.x.y.z addresses with zero extra setup.

**Verification:** `curl https://<tunnel>/health` must answer
`opacusr-server <version> — peers: N`; `opacusr-agent id` lists one ID per
endpoint; the session stats panel's «Соединение» row names the ladder rung
that won (see §2).
