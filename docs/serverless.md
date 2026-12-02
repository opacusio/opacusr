# Zero-infra networking: connecting without renting servers

How to use OpacusR without paying for a VPS, and how the clients should
automatically pick the first working path. Status: **phases 1–4 shipped** —
multi-endpoint fan-out, the embedded signaling server in the agent, the
viewer-side endpoint ladder, mDNS discovery and the manual meeting-code
fallback are implemented; everything described here builds on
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

The table lists the automatic ladder. Below it sits the manual L4 rung —
meeting codes (§3C) — for the case where NO signaling endpoint is
reachable at all; the human picks it, the ladder does not probe it.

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

### C. Manual signaling — meeting codes (fully serverless fallback, shipped)

The ultimate no-infra mode, phase 4: no registry, no tunnel, no DNS —
the offer/answer SDPs travel as paste codes carried by hand (messenger,
voice call, photo of the screen). The viewer stays the offerer — the
same role every other path gives it:

1. **Viewer** — the connect card's «Без сервера: код встречи» panel
   (a password is still required — the meeting session authenticates
   with it like every other path) builds the WebRTC offer and shows the
   connect code: `OPCR…`, a few KB of URL-safe base64 (envelope:
   magic + format version + kind + CRC-32 + the SDP JSON; whitespace
   and padding survive a messy copy).
2. **Host** — `opacusr-agent meet` (set/confirm the session password
   when prompted, paste the code): the host answers the offer and
   prints the ANSWER code to carry back. The console then serves the
   session exactly like every other accepted one (same password gate,
   ACL layers, capture).
3. **Viewer** — paste the answer code into the panel → connected.

The host waits up to 10 minutes for the hand-carried answer (the
announced data-channel pumps attach immediately — the viewer's first
handshake frame must never land before them); the password handshake
still authenticates both sides once the transport is up. ICE runs
STUN-only (`ice_urls` config): minted TURN credentials come from a
signaling endpoint's `GET /turn`, which this flow deliberately skips —
symmetric×symmetric NAT pairs need §4's TURN options or the tunnel
approaches above. Exchange the codes (and the password) over a channel
you trust: the codes carry no credentials, but they decide WHO the
session connects to, and the DTLS fingerprint inside them is verified
by the transport itself.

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
4. **Manual signaling codes** — **shipped**: the viewer's connect card
   renders the offer as an `OPCR…` paste code; `opacusr-agent meet`
   accepts it, prints the answer code back and serves the session
   (10-minute wait for the hand-carried answer; password handshake
   unchanged; STUN-only ICE — see §3C for the exact flow and its
   limits). Also unblocks debugging when tunnels/registries are
   broken.

## 6. Security notes

- Signaling rides `wss://` everywhere — through a free tunnel (§7), the
  server's built-in TLS termination with ACME issuance, or a one-command
  Caddy proxy (§8). Plain `ws://` on the internet is a conscious local-only
  choice, not a gap.
- Embedded signaling shrinks the trust surface: no third-party host sees
  peer metadata, and the registry has exactly one peer.
- The password handshake, lockout and rate limits apply unchanged on every
  path (LAN and signaling are separate accept paths — see
  [security.md](security.md) §8.3); TURN credentials stay time-limited
  regardless of where coturn runs.
- Manual codes (phase 4) are shown and accepted only through explicit
  UI/CLI steps (the viewer's «Без сервера: код встречи» panel,
  `opacusr-agent meet`); the envelope is checksum-protected against a
  mangled paste, and the password handshake, lockout and ACL layers
  apply unchanged on this path — the codes decide WHO you reach, the
  password decides WHO gets in. Exchange codes over a trusted channel
  (see §3C).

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

## 8. TLS everywhere (M3): built-in `wss://` — ACME or one-command Caddy

The signaling endpoint should never ride plain `ws://` across the
internet. The server terminates TLS in-process (rustls) — one TLS port
carries every route (`/signal`, `/health`, `/turn`, `/metrics`, `/node`;
`wss://` signaling URLs also derive the right `https://` for `GET /turn`).
Three ways to get there, pick ONE:

**A. The server does ACME itself (Let's Encrypt, zero extra software):**

```bash
opacusr-server --acme-domain wss.example.org --acme-contact admin@example.org
# signaling : wss://0.0.0.0:8080/signal   (TLS terminated in-process)
# health    : https://0.0.0.0:8080/health
# tcp relay : 0.0.0.0:8081                (plain — payloads are E2E-encrypted)
```

- **HTTP-01 challenge**: the CA dials
  `http://wss.example.org:80/.well-known/acme-challenge/…`, so port 80 must
  reach the challenge server (it binds `--acme-http-port`, default 80).
  Behind Docker/NAT: publish port 80 onto the challenge port
  (`docker -p 80:8080` with `--acme-http-port 8080`), or
  `setcap cap_net_bind_service=+ep` for unprivileged binds.
- **First start issues the certificate** (dry-run against
  `--acme-staging` first — no rate limits, untrusted root), later starts
  serve the cache (`--acme-cache`, default `./acme`: `cert.pem`,
  `key.pem`, `cert.json`, `account.json`; the account is bound to the
  issuing directory — staging and production never cross).
- **Renewal is age-based**: a background loop re-issues once the
  certificate is older than 60 days (30 days before the 90-day Let's
  Encrypt lifetime) and hot-swaps the config without dropping live
  connections; failures log and retry on the next tick.
- Clients need nothing new: point both sides at
  `wss://wss.example.org/signal`.

**B. You already have a certificate (or buy one):**

```bash
opacusr-server --tls-cert /etc/ssl/fullchain.pem --tls-key /etc/ssl/privkey.pem
```

The same pair works via env (`OPACUSR_TLS_CERT` / `OPACUSR_TLS_KEY`) —
which the agent's embedded listener (`signal_listen = true`) also reads.
ACME stays out of the agent on purpose: issuance belongs to the
standalone server that faces the internet.

**C. One-command reverse proxy (Caddy terminates TLS for you):**

```bash
# on the server machine — Caddy fetches/rotates the Let's Encrypt cert itself
caddy reverse-proxy --from wss.example.org --to 127.0.0.1:8080
```

Point both sides at `wss://wss.example.org/signal`. The TCP relay port
(8081) stays plain on purpose: relay payloads are app-encrypted E2E (the
server never sees session content), so only the signaling port needs a
proxy. nginx or any other TLS front-end works the same way with its own
ACME setup; Caddy is the zero-config option.

**Verification:** `curl https://wss.example.org/health` must answer
`opacusr-server <version> — peers: N` over TLS; the ACME banner names the
issuance mode (fresh/cached) and the challenge server address.

> **Verified (v0.19.0 WIP):** the ACME flow runs end-to-end against
> Pebble (the Let's Encrypt test server) with real HTTP-01 validation —
> account, order, challenge answers served by the in-process listener,
> finalize, certificate pick-up, cache write and a second run hitting
> the cache (`crates/opacusr-server/tests/acme_pebble.rs`); the TLS
> listener itself is covered by a self-signed `wss://` Register →
> Welcome loopback roundtrip plus the plain-HTTP-must-fail check.

## 9. Admin dashboard (`GET /admin`): live sessions & relay at a glance

The server ships a self-contained operator page — no assets, no build
step, inline CSS/JS (data-free shell; the browser fetches
`GET /admin/snapshot`, a JSON projection of the signaling facts the
server already holds, every 2 s):

- **Peers online** — id, self-reported name, platform, agent/viewer,
  unattended flag, heartbeat freshness, connection age;
- **Live relay pipes** — per-direction byte counters with client-side
  byte rates (the dashboard keys rate deltas on the pipe id);
- **Unpaired relay tickets** — owner, age, which roles dialed in;
- **Counters** — the Prometheus numbers as cards (WS upgrades,
  registrations, tickets, pairs, bytes, TURN mints, rate-limit refusals,
  mesh forwards/errors/links) plus node identity, region and uptime.

Sessions themselves stay invisible on purpose — WebRTC payloads are
E2E-encrypted and never touch the server; the dashboard shows SIGNALING
facts only (who is registered, what flows through the relay fallback).

```bash
opacusr-server                          # dashboard open, like /metrics
export OPACUSR_ADMIN_TOKEN=$(openssl rand -hex 16)
opacusr-server                          # snapshot requires Authorization: Bearer <token>
```

- Without `OPACUSR_ADMIN_TOKEN` the snapshot is open — the same posture
  `/metrics` has always had; the HTML shell itself carries no data in
  either mode.
- With the token set, the page prompts once (kept in localStorage) and
  sends `Authorization: Bearer <token>`; the comparison is
  constant-time (SHA-256 digests on both sides). The 2 s poll sits
  inside the default per-IP limiter budget; snapshot requests count
  toward it like `/turn`.
- The agent's embedded listener (`signal_listen = true`) serves the same
  dashboard on its own port and reads the same env pair.
- Rendering is DOM-text only (`textContent`, never `innerHTML`) —
  peer-supplied display names cannot inject markup into the page.

> **Verified (v0.19.0 WIP):** `crates/opacusr-server/tests/admin_dashboard.rs`
> covers the data-free shell, the token gate (401 without/with a wrong
> token, 200 with the right one, open when unset) and a REAL relay pair
> pumped through the hub while the snapshot is polled — the live pipe
> surfaces with both byte counters above their thresholds and removes
> itself once both sides close.
