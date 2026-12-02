# OpacusR Wire Protocol (v1)

All multi-byte integers are little-endian. Everything above the transport is encoded with `bincode` 2.x (the `bincode::serde` layer over plain serde types, `config::standard()` — varint-encoded integers, enum variant tags as varints). Since proto v9 the byte format is bincode 2.x; bincode 1.x payloads (fixed-width integers, proto ≤ v8) are **not** wire-compatible — peers exchange `proto_version` in the handshake and refuse a mismatch before decoding any payload. This document covers: stream framing, the signaling exchange, the session handshake and the full message reference. Implementations live in `opacusr-proto` and `opacusr-transport`.

## 1. Stream framing

Every frame on a transport (WebRTC data channel, TCP stream, relay leg) is:

```
┌──────────┬───────────────┬──────────────────┐
│ channel  │ payload len   │ payload (bincode │
│ u8       │ u32 (LE)      │ Message)         │
│ 1 byte   │ 4 bytes       │ len bytes        │
└──────────┴───────────────┴──────────────────┘
```

`channel` is `0 = Control`, `1 = Media` (see below). A `FrameDecoder` accumulator handles partial reads on TCP; on WebRTC each datagram already contains exactly one frame.

### Channels

| Tag | Name | Carries |
| --- | --- | --- |
| 0 | Control | auth, input, chat, file transfer, terminal, session control |
| 1 | Media | `VideoFrame` only |

The split exists so a burst of frames can never delay input or file acks. On WebRTC these are two SCTP channels with fixed IDs; on TCP the tag demultiplexes.

## 2. Signaling protocol

Transport: WebSocket to `ws://<server>:8080/signal`. Payloads are bincode `SignalMessage`s. The server is stateless with respect to sessions — it only relays opaque payloads.

```
Host                                Server                    Viewer
────┘ Register {name}               ──►  ┌ registry
◄──  Welcome {peer_id, tick}        ┄┄┘  │
                                    ◄────────────── RequestSession {target}
SessionIncoming {from, name}        ──►  host
└─ accepts
PeerPayload::WebrtcSdp (offer)      ──►  ──►  relay to viewer
PeerPayload::WebrtcSdp (answer)     ◄──  ◄──  relay back
PeerPayload::WebrtcIce (candidates) ◄──►  ◄─►  both ways
     ┌──── ICE succeeded ────┐
     │ direct WebRTC session │
     └───────────────────────┘
     ┌──── ICE failed ───────┐
Viewer RelayUse {ticket:[0;16], port:0} ──►  «please allocate»
host  RelayAlloc              ──►  server mints RelayTicket
                                   {ticket, port, host} (v14:
                                   host = the minting node's relay)
host  RelayUse {ticket, port, host} ◄──  ──►  echoed to the viewer
both connect to the minting node's relay at host:port
(host empty = same host as the signaling endpoint, single node)
preamble: [ticket:16][role:1]  (role 0 = host, 1 = viewer)
     └───────────────────────┘
```

Errors surface as `SessionFailed {reason}`; a peer going offline is `PeerGone`.

Heartbeats keep the registry entry alive; the server prunes lapsed hosts.

## 3. Session handshake (inside a transport connection)

Once two peers have a raw transport (WebRTC channel, LAN TCP, or relay leg), all frames are bincode `Message`s. The handshake:

```
Viewer                              Host
────┘ Hello {proto_version, app_version, platform, display_name, is_agent=false}
                                    ◄──  Hello {…, is_agent=true}
AuthChallenge {salt:16, nonce:16, kdf: KdfParams}   ◄──
     Argon2id(password, salt) → PSK
     proof = HMAC-SHA256(PSK, nonce ‖ salt)
AuthResponse {proof: 32}            ──►
     host recomputes; mismatch → AuthResult{ok:false} + close
AuthResult {ok, session_salt:16}    ◄──
     session_key = HKDF-SHA256(PSK, salt=session_salt, info="opacusr-session-v1") → 32
     every following frame is ChaCha20-Poly1305 sealed (SecureSession)
SessionAccept {screen_w, screen_h, view_only, screens[], audio_available}  ◄──   capabilities of the host
```

`proto_version` must match; otherwise the peer rejects with a descriptive `AuthResult`/`SessionReject`. Authentication is always initiated by the viewer toward the host's access password (interactive *and* unattended). See [security.md](security.md) for parameter choices (Argon2id memory/iterations, nonce discipline, replay window).

## 4. Message reference

Serialized with bincode over the framed channels. Grouped by purpose:

### Session control

| Message | Direction | Fields (essentials) | Notes |
| --- | --- | --- | --- |
| `Hello` | both | `proto_version`, `app_version`, `platform`, `display_name`, `is_agent` | first frame both ways |
| `AuthChallenge` | host→viewer | `salt:16`, `nonce:16`, `kdf: KdfParams` | per-session randomness |
| `AuthResponse` | viewer→host | `proof:32` | HMAC over `nonce‖salt` |
| `AuthResult` | host→viewer | `ok`, `error`, `session_salt:16` | salt keys the session |
| `SessionAccept` | host→viewer | `screen_w`, `screen_h`, `codec`, `fps_hint`, `view_only`, `screens: Vec<ScreenInfo>`, `audio_available` | capabilities; `screens` lists selectable monitors (id, name, w×h, active) |
| `SessionReject` | host→viewer | reason | busy / rejected |
| `QualitySet` | viewer→host | jpeg quality, scale | live quality control; disables adaptive quality for the session |
| `LinkStats` | viewer→host | `rtt_ms`, `recv_fps` | sent on every pong; feeds the adaptive-quality controller |
| `SelectScreen` | viewer→host | `id` | switch the streamed monitor (ids from `SessionAccept.screens`) |
| `AudioControl` | viewer→host | `enable` | start/stop the audio stream |
| `Pause(bool)` | viewer→host | — | pause/resume stream |
| `Ping(u64)` / `Pong(u64)` | both | monotonic counter | RTT + liveness |
| `Bye(ByeReason)` | both | reason | clean disconnect |

### Video

| Message | Fields | Notes |
| --- | --- | --- |
| `VideoFrame` | `seq:u64`, `width`, `height`, `keyframe:bool`, `codec: CodecId`, `data`, `region: Option<FrameRect>` (v11) | Media channel; `CodecId::Jpeg`, `CodecId::H264` (v0.2+) or `CodecId::Av1` (v10; opt-in `codec = "av1"` — the variant was appended, so older discriminants are stable, and the strict proto-version handshake keeps pre-v10 peers from ever receiving it). `region == None` is the full-frame contract (JPEG/AV1 always); `Some(rect)` means `data` carries ONLY that rectangle of the picture (H.264 incremental encode, v11) and the viewer composites it over the previous frame — `width`/`height` still describe the whole stream |

### Audio (v0.3+)

Fixed wire format: **Opus, 48 kHz mono, 20 ms frames (960 samples), VoIP bitrate** (`opacusr_proto::audio`).

| Message | Direction | Fields | Notes |
| --- | --- | --- | --- |
| `AudioControl` | viewer→host | `enable` | start/stop; only honoured when `SessionAccept.audio_available` |
| `AudioFrame` | host→viewer | `seq:u32`, `data` | Media channel; viewer applies a small prebuffer, silence on underrun |

### Input

| Message | Fields | Notes |
| --- | --- | --- |
| `MouseMove` | absolute x/y in remote-screen pixels | viewer scales from widget size |
| `MouseButton` | button, down/up | left/right/middle |
| `MouseWheel` | delta, axis | horizontal + vertical |
| `KeyEvent` | key code, down/up | enigo key codes |
| `TextInput` | UTF-8 text | used by chat-driven typing and mobile |
| `ClipboardText` | text | clipboard sync both ways (≤512 KiB, echo-suppressed on both sides) |

### Chat

| Message | Fields |
| --- | --- |
| `ChatMessage` | sender name, text, timestamp |

### File transfer

Initiated by either side with `FtOffer`. Chunks flow strictly from sender to receiver; acks flow back on the Control channel.

```
sender                              receiver
────┘ FtOffer {id, name, size, chunk_size, sha256:32}  ──►
◄──  FtAccept {id, offset}        (offset enables resume)
FtChunk {id, seq, data≤64KiB}   ──►   (sliding window ≤ 8 in flight)
◄──  FtAck {id, acked_seq}        cumulative: everything ≤ acked_seq is durably written
FtChunk …                        ──►
◄──  FtComplete {id, ok, hash}    receiver verifies SHA-256
     (either side may abort: FtCancel {id, reason})
```

Out-of-order chunks are buffered (`BTreeMap` by seq) and written in FIFO order; a gap stalls acks (TCP/WebRTC channels are reliable, so this is a safety net, not a loss-recovery mechanism).

### Terminal

| Message | Direction | Fields |
| --- | --- | --- |
| `TermOpen` | viewer→host | requested cols/rows |
| `TermOpened` | host→viewer | ok/err |
| `TermData` | both | raw PTY bytes (viewer keystrokes → host; host output → viewer) |
| `TermResize` | viewer→host | cols, rows |
| `TermClose` | both | — |

The host runs the shell via `portable-pty` (ConPTY on Windows, openpty elsewhere); output is pumped through an unbounded channel so a chatty process cannot block the session loop.

### TCP tunnel (v0.6+, proto v5)

SSH-style local forwarding: the viewer binds `127.0.0.1:<local port>`; every local connection becomes a `TunnelOpen` on the Control channel, and the host connects to the target.

| Message | Direction | Fields |
| --- | --- | --- |
| `TunnelOpen` | viewer→host | id, target host, port |
| `TunnelOpened` | host→viewer | id, ok/err |
| `TunnelData` | both | id, raw bytes |
| `TunnelClose` | both | id |

The host gates every open by its `tunnel` policy: `off` refuses everything, `loopback` (default) requires the target to resolve to a loopback address, `any` is unrestricted. View-only sessions never announce or accept tunnels (`SessionAccept.tunnel`). Closing follows a TCP-style half-close: the side that finishes first sends `TunnelClose`, the peer keeps draining until its own EOF arrives (pump tasks stay alive until both halves are done).

### Remote cursor (v0.6+, proto v6)

Screen capture APIs drop the pointer, so the host polls it separately (Win32 `GetCursorInfo`/`GetIconInfo`, X11 XFixes; unavailable under native Wayland) and streams it as its own overlay: `CursorShape` carries the bitmap once per appearance change (arrow → caret → resize…), `CursorPos` carries the hotspot position — both on the Control channel. Positions are in native streamed-screen pixels (the same space as `SessionAccept.screen_w/h`), possibly outside the frame when the pointer sits on a monitor that is not being streamed; viewers then hide the overlay. Hosts without a cursor backend simply never send these messages.

| Message | Direction | Fields |
| --- | --- | --- |
| `CursorShape` | host→viewer | id (shape serial), width, height, hotspot x/y, RGBA bytes |
| `CursorPos` | host→viewer | x, y (hotspot, i32), visible, shape id |

### Printing (0.19.0 WIP, proto v12)

Host-side print redirect: printable documents (`.pdf`, `.png`) dropped into the host's print-spool directory are offered to the connected viewer and, after its explicit accept, printed on the **viewer's** local printer (CUPS `lp` / the Windows print verb — the same OS hand-off as the v1 frame print). View-only sessions get the channel too — printing pushes TO the viewer and touches nothing on the host.

```
host (spool watcher)                     viewer
────┘ PrintOffer {id, name, format, size, chunk_size, sha256:32} ──►
                       (user decides — nothing prints until then)
◄──  PrintAccept {id}            chunks stream right after
PrintChunk {id, seq, data≤64KiB} ──►   strict order, no ack window
PrintChunk …                     ──►   viewer reassembles + verifies SHA-256
◄──  PrintResult {id, ok, printer, error}   final verdict, exactly one
     (either side may abort: PrintCancel {id, reason})
```

The transport is reliable + ordered, so chunks need no ack window: out-of-order or oversized chunks are protocol bugs and abort the job. Documents are hard-capped at 100 MiB on both sides; a viewer busy with another print job (jobs are strictly serial) or facing an oversized offer answers `PrintResult { ok = false }` immediately. The host consumes the spool file ONLY on a delivered `ok = true` verdict — every refusal, timeout (120 s for the accept, 600 s for the print result) or disconnect releases the file back into the spool for the next attempt. The viewer never prints without its user's explicit prompt answer unless the session was configured with `auto_accept_print` (opt-in — a print job is a physical side effect: paper).

| Message | Direction | Fields |
| --- | --- | --- |
| `PrintOffer` | host→viewer | id, name (bare file name), format (`Pdf`/`Png`), size, chunk_size, sha256 |
| `PrintAccept` | viewer→host | id |
| `PrintChunk` | host→viewer | id, seq (0-based, strict order), data ≤ 64 KiB |
| `PrintResult` | viewer→host | id, ok, printer (queue name when known), error |
| `PrintCancel` | both | id, reason |

## 5. Versioning

- `proto_version` (u32) in `Hello` must match exactly for now; incompatible bumps will be accompanied by a negotiated fallback in a future release.
- The framed format (`[channel][len][payload]`) is stable; new `Message` variants must be appended to the enum to keep bincode discriminants compatible within a minor version.
- proto v9 (0.11.0): the payload codec moved from bincode 1.x to bincode 2.x `config::standard()` (varint integers). The framing, the handshake shape and all `Message`/`SignalMessage` types are unchanged; only the byte encoding of payloads differs. The single source of the configuration is `opacusr_proto::framing::bincode_config()`. The mDNS TXT `proto` record (LAN discovery) carries the same number, so mismatched peers are filtered out before anyone dials.
- proto v11 (0.19.0 WIP): `VideoFrame` gained a trailing `region: Option<FrameRect>` — the dirty-region patch of the H.264 incremental/region encode. When set, `data` carries only that rectangle (`width`/`height` stay the stream size) and the viewer composites it over the previous picture; identical ticks send nothing at all. The struct layout change is why the version bumps — pre-v11 peers would misparse every frame; the strict handshake keeps mixed pairs apart (bincode discriminants of existing `Message` variants are untouched).
- proto v12 (0.19.0 WIP): five new `Message` variants for the print channel (`PrintOffer`/`PrintAccept`/`PrintChunk`/`PrintResult`/`PrintCancel`) plus the `PrintFormat` document-format tag. All variants are appended, so the bincode discriminants of every earlier message stay stable; the version bump keeps pre-v12 peers (who could not decode the new variants) from ever receiving them.
- proto v13 (0.19.0 WIP): the session handshake `AuthResponse` gained `identity_pub`/`identity_sig` — the viewer's challenge-signed Ed25519 device identity, verified post-handshake and exposed as a SHA-256 fingerprint for the strong `peer_fingerprint` ACL rules (see security.md). The struct-widening bump keeps mixed pairs apart — bincode reads struct fields positionally, so an old encoder's shorter `AuthResponse` would misparse.
- proto v14 (0.19.0 WIP): `RelayTicket` and `PeerPayload::RelayUse` gained a trailing `host` string — the public address of the node that minted the relay ticket. A ticket only exists on the node that allocated it, so in a multi-node deployment the other peer must dial THAT node's relay, not its own signaling endpoint's host (empty = derive from the signaling endpoint, single-node legacy). The bump keeps pre-v14 peers from the new field layout; bincode is not tolerant of struct widening.
