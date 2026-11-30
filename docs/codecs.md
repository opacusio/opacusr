# Video codecs in OpacusR — VP9/AV1 evaluation (M1)

The roadmap asked for a **VP9/AV1 evaluation behind the existing codec
traits** ("web-optimized fallback for slow links"). This document records
the evaluation, the numbers behind it, and what shipped.

## What shipped

- `CodecId::Av1` (appended to the protocol enum — bincode discriminants of
  the older variants are unchanged) with a full encoder/decoder pair in
  `opacusr-codec` behind the existing `VideoEncoder` / `VideoDecoder`
  traits: **rav1e 0.8** (pure-Rust AV1 encoder) + **rav1d 1.1** (pure-Rust
  port of the dav1d decoder). No C toolchain, no nasm — the portable scalar
  builds compile on every release target including android/ios.
- Feature `av1` in `opacusr-codec`, **on by default** (so every release
  binary and CI leg builds and tests it), but the *choice* is opt-in:
  `codec = "av1"` in `agent.toml`. `codec = "auto"` still resolves to
  H.264 — the default stream behaviour does not change.
- `VideoEncoder::encode` now returns `Result<Option<Vec<u8>>>`: a pipelined
  encoder may answer `Ok(None)` while its internal window fills (see
  below). JPEG and H.264 never do; the host session skips the wire frame
  silently for `Ok(None)`.

## Why AV1 and not VP9

- **No usable VP9 encoder exists for this build matrix.** libvpx needs a
  per-platform C build (configure/make; MSVC + android NDK + iOS cross
  builds are a permanent maintenance burden — the project already carries
  exactly one vendored C dependency, openh264, and it ships as a tarball
  with a plain `cc` build). There is no pure-Rust VP9 encoder.
- AV1 via rav1e/rav1d is pure Rust, MSRV-friendly, and compiles everywhere
  the workspace builds. "Web-optimized" holds for AV1 too: browsers decode
  AV1 natively (WebCodecs/MSE), so a future web viewer can consume these
  streams without transcoding.

## Pipeline semantics (different from H.264 — read before using)

rav1e is a *windowed* encoder: packets leave only once the frame queue
holds `keyframe_lookahead_distance + 1` entries (3 with `low_latency`)
plus the temporal-RDO window. We pin `rdo_lookahead_frames = 1` (the
smallest rav1e accepts; measured bytes were identical to the larger
preset windows on screen content). Consequences:

- after every construction or quality/size rebuild the first **~3-4
  `encode()` calls return `Ok(None)`** — the host skips those capture
  ticks (no wire traffic, no recorder input) and the stream resumes with
  a fresh keyframe;
- steady state is 1:1 (one packet per captured frame), but the packet
  content **trails the capture by ~3-4 frames** (the window depth). At
  30 fps that is ~130 ms; at the adaptive controller's 8 fps tier it is
  ~500 ms. H.264/JPEG have no such pipeline delay;
- a forced keyframe every 120 frames (same contract as H.264) and on
  every rebuild; the first emitted packet of a stream is always a
  keyframe, so a viewer that joins (or resumes display) never sees a
  dependency it cannot resolve;
- the decoder (rav1d) runs with `n_threads = 1`: deterministic realtime
  decode with zero frame delay (multi-threaded dav1d buffers frames),
  and it trusts the decoded picture dimensions like the JPEG decoder —
  a packet that trails a resize renders the old size for a frame or two.

## Measured numbers

Synthetic 1280×720 screen-content sequence (desktop gradient + two "text
windows" + drifting cursor + two full repaints at frames 10/20), release
build, sandbox x86-64 CPU, rav1e/rav1d **without asm** (portable build =
what release binaries ship). "avgdiff" is the mean per-byte RGBA error
against the best-matching source frame (0 = visually lossless).

Changing content (30 frames, repaints included):

| codec                 | bytes/frame | encode ms/f | decode ms/f | avgdiff |
|-----------------------|-------------|-------------|-------------|---------|
| JPEG q85              | 172 472     | 18.2        | 4.6         | 0       |
| JPEG q55              | 110 153     | 16.6        | 3.4         | 1       |
| JPEG q25              | 78 624      | 16.3        | 3.1         | 3       |
| H.264 q85 (4.8 Mbps)  | 11 879      | 21.2        | 2.0         | 0       |
| H.264 q55 (3.3 Mbps)  | 11 347      | 19.0        | 1.9         | 0       |
| H.264 q25 (1.8 Mbps)  | 9 577       | 13.3        | 1.7         | 0       |
| AV1 sp10 q85          | 15 226      | 198.5       | 13.7        | 5       |
| AV1 sp10 q55          | 8 434       | 191.7       | 13.5        | 5       |
| AV1 sp10 q25          | 3 398       | 220.6       | 27.0        | 7       |
| AV1 sp6 q55           | 6 668       | 579.5       | 13.3        | 5       |
| AV1 sp4 q55           | 4 915       | 1124.4      | 12.2        | 5       |

Fully static screen (30 identical frames):

| codec                 | bytes/frame | encode ms/f | decode ms/f |
|-----------------------|-------------|-------------|-------------|
| JPEG q55              | 91 894      | 16.3        | 4.2         |
| H.264 q55             | 1 915       | 20.4        | 1.1         |
| AV1 sp10 q55          | 1 327       | 105.3       | 9.1         |
| AV1 sp10 q25          | 583         | 103.4       | 10.0        |

## Reading the numbers

- **Compression**: on changing screen content AV1 is 26 % smaller than
  H.264 at the mid-quality point (8.4 KB vs 11.3 KB per frame) and ~3×
  smaller at the low end (3.4 KB vs 9.6 KB); on static screens the gap
  narrows because H.264's screen-content mode already collapses still
  regions (1.9 KB/frame). The low-quality AV1 tier (~27 kbit/s at 8 fps
  for q25) is the standout: usable video where H.264 needs ~115 kbit/s.
- **Encode cost is the blocker**: rav1e spends 100-220 ms per 720p frame
  (speed 10, no asm) — **~10× H.264**. The adaptive controller's 8 fps
  tier budgets 125 ms/frame at 720p, so AV1 misses the tier it was meant
  for unless the session also scales down (the `scale_percent` path cuts
  cost ~4× at 50 %). speed 6/4 are file-encoder territory (0.6-1.1 s per
  frame) and not usable realtime.
- **Decode is cheap enough everywhere**: 9-27 ms per 720p frame,
  single-threaded.

## Verdict / guidance

- Default stays **H.264** (`codec = "auto"`): same visual result, ~10×
  cheaper to encode, zero pipeline latency.
- `codec = "av1"` is worth enabling when the link, not the host CPU, is
  the bottleneck: low-fps tiers on bandwidth-starved paths, scaled-down
  windows (≤ ~960×540 where a frame encodes in ≤ 100 ms), or sessions
  where repaint bursts dominate (AV1's 3× low-bitrate win over H.264).
- Not suitable for fluid 720p+ video-in-window sessions on modest CPUs.
- When a faster encoder becomes linkable from cargo (SVT-AV1 bindings, or
  nasm-based rav1e asm builds in CI), only `av1.rs` changes — the wire
  format, the config surface and the traits are already in place.

## Methodology notes

- rav1e 0.8.1 / rav1d 1.1.0 from crates.io; the rav1d API used is the
  dav1d C-API mirror (the Rust-native API does not exist in the 1.x line
  yet) — the unsafe surface is confined to `Av1Decoder` in
  `crates/opacusr-codec/src/av1.rs`.
- openh264 ran in its ScreenContentRealTime bitrate mode with the same
  quality→bps heuristic the agent uses (see `h264.rs`); AV1 ran in
  constant-Q mode keyed off the same quality scale. Bitrate mode needs a
  few seconds to settle, so treat the H.264 byte counts as
  first-seconds-of-session numbers.
- Numbers were produced by a throwaway benchmark on the dev sandbox CPU;
  the shipped code carries round-trip, warm-up, rebuild and garbage-input
  tests instead of the benchmark itself.

## H.264 incremental/region encode (M1 item 5, proto v11)

The H.264 default now skips work the screen does not need: the host diffs
consecutive captured frames on a 32×32 block grid (pure row-slice
comparison, no noise threshold — capture pipelines are deterministic and
the hardware cursor rides separate `CursorShape`/`CursorPos` messages) and
picks per tick:

1. **identical** — no encoder call, no wire frame, no seq advance;
2. **small change** (bounding box ≤ `region_max_percent`, default 25 % of
   the picture) — only that box is encoded, through a *second* H.264
   context, into a `VideoFrame` with `region: Some(FrameRect)` (proto v11);
   the viewer composites it over its picture through a *second decoder*
   context (full frames and patches alternate resolutions on the wire, and
   one shared context would reinitialize on every switch);
3. **everything else** (first frame, big change, the 10 s re-baseline
   beat, MP4 recording, a patch-encode error) — a full frame, exactly as
   before.

Measured on the dev sandbox (release build, 1280×720, openh264
ScreenContentRealTime at quality 70, no-asm):

| scenario | CPU per tick | wire bytes per tick |
| --- | --- | --- |
| idle screen, full-frame encode (old behavior) | 24.7 ms | 77 B |
| idle screen, incremental (diff only) | **0.2 ms** | 0 B |
| one 32×32 region moving, full-frame encode | 24.7 ms | 77 B |
| same, incremental (diff + patch) | **1.0 ms** | 117 B |
| fully animated screen | 16.0 ms | 2479 B |

The win is CPU, not bytes — a screen-content-tuned full encoder already
compresses static P-frames to almost nothing; what it cannot avoid is
running the whole 1280×720 pipeline for them. The incremental path costs
~0.2 ms of diff on an idle desktop (~100× less work per tick) and ~1 ms
while a small region keeps changing (~25×); the animated case falls back
to full frames by the coverage cap. `incremental_encode = false` restores
the old behavior wholesale.
