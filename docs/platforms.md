# OpacusR Platform Support

Status per platform for **main** (post-0.17.0). The transport, protocol, crypto, server, file-transfer and terminal layers are fully cross-platform Rust; what differs is **screen capture**, **audio capture** and **input injection**.

## Summary

| Platform | Screen capture | Audio | Input injection | Terminal (PTY) | GUI | Overall |
| --- | --- | --- | --- | --- | --- | --- |
| Linux (X11) | ✅ RandR multi-monitor | ✅ mic (cpal/ALSA) | ✅ enigo (X11) | ✅ openpty | ✅ eframe | **Working** |
| Linux (Wayland) | ✅ PipeWire portal (default feature; falls back to X11/XWayland) | ✅ mic | ✅ uinput virtual devices (native Wayland; needs `/dev/uinput` write access) | ✅ | ✅ eframe | **Working** |
| Windows 10/11 | ✅ DXGI Desktop Duplication (auto) with GDI fallback; both multi-monitor | ✅ system sound (WASAPI loopback) | ✅ enigo (SendInput) | ✅ ConPTY | ✅ eframe | **Working** |
| macOS (aarch64) | ✅ CoreGraphics snapshots (multi-monitor, Retina; Screen Recording permission required) | ✅ mic (cpal/CoreAudio) | ✅ enigo (needs Accessibility permission) | ✅ openpty | ✅ eframe | **Working** |
| Android | ✅ MediaProjection (host) | ❌ | ⚠️ host-side via accessibility shim (drag/long-press/swipe-scroll/Back/paste; Android 8+ for drag) | ❌ | ✅ NativeActivity + egui | **Working (viewer + phone-host)** |
| iOS | ❌ | ❌ | ❌ | ❌ | ✅ egui (static shell, needs an Xcode app bundle to run) | **Viewer core — in progress** |
| Headless / VM / CI | ✅ `test-source` synthetic pattern | n/a (feature compiles) | ✅ `NullInjector` | ✅ | n/a | **Working (testing)** |

Every platform compiles the full workspace; capture/input differences are isolated behind traits in `opacusr-capture` and `opacusr-input`, so a missing backend degrades to the deterministic `test-source` / `NullInjector` pair instead of failing the build.

Video codecs are platform-independent too: JPEG (`image` crate), H.264 (vendored Cisco OpenH264, compiled by `cc` on every target) and AV1 (pure-Rust rav1e/rav1d, no C toolchain or asm — portable builds everywhere, including the android NDK and iOS). AV1 is opt-in via `codec = "av1"`; the evaluation numbers and pipeline semantics (windowed encoder, `Ok(None)` warm-up ticks) live in [codecs.md](codecs.md).

## Linux

- **Capture:** `x11rb::connect` + `GetImage` over a RandR monitor rect; monitors are enumerated via RandR `get_monitors` (primary first), switching mid-session is supported. BGRA→RGBA conversion and nearest-neighbor downscale (`resize_nearest`) are applied in-crate. Requires `libx11-dev`, `libxi-dev` and `libasound2-dev` at build time (Debian/Ubuntu names).
- **Wayland:** the xdg-desktop-portal ScreenCast + PipeWire backend ships in the **default feature set** (build-time needs `libpipewire-0.3-dev`, `libspa-0.2-dev`; at runtime only `libpipewire-0.3.so.0` — preinstalled on every desktop distro). A native Wayland session (`WAYLAND_DISPLAY` set) prefers the portal: the consent dialog multi-selects monitors, and every picked monitor becomes its own live PipeWire stream (BGRx/RGBA) — the first streams by default, the rest are selectable mid-session by id (the PipeWire node id) with no renegotiation and no second dialog. Screen names come from a one-shot compositor layout probe (`wl_output` + `xdg-output`, pure-Rust `wayland-client`); on portal denial/unavailability the agent falls back to X11/XWayland with a warning. **DmaBuf zero-copy:** the stream negotiates `dataType = MemPtr | MemFd | DmaBuf` (`SPA_PARAM_Buffers`), and GPU dmabuf planes are imported directly — the fd is mmap'd per frame with the read bracketed by `DMA_BUF_IOCTL_SYNC` (chunk offset/size range-checked against `stride * height`), so compositors can stream straight out of their GPU buffer instead of memcpy'ing every frame into a memfd; compositors that keep the shared-memory path work exactly as before.
- **Wayland cursor:** the portal stream is negotiated with `CursorMode::Metadata`, so the compositor delivers a `spa_meta_cursor` block on every buffer (hotspot position always; an inline bitmap when the shape changes). The capture parses it straight out of the PipeWire buffer metadata with a byte-level reader (`cursor_meta.rs` — C-layout offsets, never trusted: id/size/stride/geometry bounds-checked, 256 KiB cap), converts the compositor bitmap to straight-alpha RGBA (BGRA/RGBA/ARGB/ABGR + the opaque RGBx variants), keeps **per-node** serial/sprites in `PwSessionState` and serves them through `PwCursor` — the overlay reads the *selected* stream's slot, so the pointer never jumps between monitors, and an empty sprite (offset 0) marks the cursor invisible. Without the pipewire feature a native Wayland session reports no cursor at all (XFixes would only see the XWayland pointer, not the real one).
- **Audio:** empty `audio_device` captures the SYSTEM sound with no config — the agent prefers cpal's PulseAudio host (pure-Rust PA protocol client; talks to PulseAudio or PipeWire's pipewire-pulse socket) and records the default output's monitor source ("Monitor of …"), so the viewer hears exactly what the machine plays, TeamViewer-style; hosts without a PA/pw socket fall back to the ALSA host (prefers a `"<sink>.monitor"` source, else the microphone). A non-empty `audio_device` is a case-insensitive substring of the input device's name ("monitor" = a monitor source, anything else = mic/source).
- **Input:** enigo 0.6 over X11 (keys incl. `Numlock`/`PrintScr` on X11, wheel via `scroll(length, Axis)`); macOS lacks enigo variants for Insert/NumLock/PrintScreen — those are reported as unsupported. On a **native Wayland session** the agent instead creates two virtual evdev devices via `/dev/uinput` (absolute pointer + keyboard): the compositor's libinput picks them up like real hardware, so remote mouse, keys, wheel and ASCII text work without any X server. Opening `/dev/uinput` needs write access — the deb ships `usr/lib/udev/rules.d/60-opacusr-uinput.rules` (mode 0660, group `input`, same group the physical input lock already needs; `sudo usermod -aG input $USER` + replug/reboot). Without it the agent falls back to X11/XWayland input with a warning. **Multi-monitor:** compositors map absolute pointers over the whole desktop bounding box, so the session feeds the injector the streamed output's logical geometry from the layout probe — frame pixels are translated output→desktop per click and land on the streamed monitor (matches v0.15.0's single-monitor math when one monitor is present); without a usable layout (no compositor connection) it degrades to the single-monitor mapping. `text()` types printable ASCII (+ `\n`, `\t`) through uinput; everything else (latin1, Unicode up to emoji/CJK, Escape) rides a **virtual-keyboard IME path** (`wayland_ime.rs`): the agent creates a second keyboard via `zwp_virtual_keyboard_v1` and pushes it a self-generated XKB keymap whose custom keycodes (142+, wtype's offsets, numeric keysyms) carry the string's Unicode keysyms, then taps them — one compositor connection per `text()` call, chunks of 100 unique chars per keymap (XKB keycodes stop at 255), pre-validation of both paths before the first tap so a failed IME never leaves a half-typed ASCII prefix. Needs a compositor that exposes the virtual-keyboard manager (wlroots family, KWin); without it the old behavior stays — nothing typed, honest error in the log.
- **Unattended:** run `opacusr-agent run` under the desktop user's session (it must have X access; `XAUTHORITY`/`DISPLAY` must be set). The deb ships a systemd **user** unit: `systemctl --user enable --now opacusr-agent`.

## Windows

- **Capture:** DXGI Desktop Duplication by default (`IDXGIOutputDuplication` + D3D11 staging readback, BGRA→RGBA): frames come straight out of DWM, work with hardware overlays and fullscreen apps, and the last frame is re-served while the desktop is idle. `ACCESS_LOST` (UAC prompt, desktop switch, mode change) triggers an automatic rebuild. Monitors come from the DXGI adapter enumeration; `capture = auto | gdi | dxgi` in `agent.toml` or `--capture` on the CLI — `gdi` uses `EnumDisplayMonitors` + `BitBlt` (works from service sessions, CPU-copied per frame).
- **Audio:** WASAPI shared-mode **loopback** — the viewer hears exactly what the machine plays. The mix format (usually f32 stereo 48 kHz) is converted to mono internally. Empty `audio_device` = the default output; a non-empty value selects the first active render endpoint whose friendly name contains the substring. Device invalidation (default-device change, unplugged sink) auto-recovers: the WASAPI chain is rebuilt on the current device after a 2 s backoff instead of ending the session's audio.
- **Input:** enigo 0.6 `SendInput`.
- **Terminal:** ConPTY through `portable-pty` (PowerShell by default).
- **Config:** `%APPDATA%\opacusr\agent.toml`.
- **Build:** MSVC toolchain; no additional SDK beyond standard Windows libs. CI builds on `windows-latest` (MSVC links the prebuilt opus shipped by `audiopus_sys`). Cross-builds with the GNU toolchain should disable the audio feature: `cargo build --no-default-features`.

## macOS

- **Status: working host AND viewer** (since 0.14.0). The workspace builds (aarch64), GUI runs, PTY works, and the ScreenCaptureKit/CoreGraphics capture ladder streams the screen with the same multi-monitor / Retina guarantees as the other desktop platforms.
- **Capture:** ScreenCaptureKit stream first (`SCStream`, macOS 12.3+; hardware-backed on Apple Silicon, push-based — an idle desktop delivers nothing, so the stream costs nothing on static content), CoreGraphics snapshots as the fallback (`CGDisplayCreateImage` per frame; deprecated by macOS 15 — the ladder keeps older or stubborn setups working). The ObjC glue lives in two small auditable shims (`shim/sck_shim.m` — the SCStream bridge, `shim/cursor_shim.m` — the NSCursor shape bridge; compiled by build.rs on macOS only); the Rust side is pure C FFI, no ObjC runtime calls. Multi-monitor via `CGGetOnlineDisplayList` (the main display is the default; mid-session switching restarts the stream for the new display), Retina-native frames (device pixels), `showsCursor = NO` on both paths — the viewer draws the cursor from the overlay metadata. Honest TCC failure: without the **Screen Recording** permission (`Системные настройки → Конфиденциальность и безопасность → Запись экрана`) both paths fail and the session ends with an explicit hint instead of a black stream; `backend()` reports `macos-sck` or `macos-cg` for the log.
- **Coordinate contract:** captured frames are device pixels, Quartz events are points — `origin()` and cursor overlay positions are global top-left device pixels (converted from the CG bottom-left geometry), and remote mouse input converts back via `opacusr_capture::macos::px_to_pt_global` (per-display scale, mixed-DPI aware).
- **Cursor overlay:** position tracking via `CGEventGetLocation`; the SHAPE is the real system cursor — per-app shapes (I-beam over text, resize at edges, pointing hand, custom app cursors) come from `[NSCursor currentSystemCursor]` through the second ObjC shim (`shim/cursor_shim.m`), rendered at the display-under-cursor's Retina scale, premultiplied → straight alpha on the Rust side, serial bumps only when the rendered pixels actually change. The capture API drops the pointer, so the overlay is the only cursor the viewer sees; visibility is not exposed by the public AppKit API and is always reported as visible.
- **Audio:** `cpal` captures the default input (microphone). System-sound loopback needs macOS 14.6+ (CoreAudio) or a virtual device (BlackHole) selected via `audio_device` — roadmap.
- **Input:** enigo works but requires the `Accessibility` permission for the process (System Settings → Privacy & Security → Accessibility).
- Config: `~/Library/Application Support/opacusr/agent.toml`. CI builds on `macos-latest`.

## Android / iOS

**Android ships**: viewer (chromeless fullscreen, touch layer, soft keyboard + control-keys strip, cursor overlay) AND phone-as-host via MediaProjection (consent dialog + FGS `CaptureService`; a Java shim compiled by CI).

**Phone-host remote input** (Java shims in classes.dex, `InputService.java` + `KeyboardService.java`, driven from `opacusr_input::android_bridge`): two independent opt-ins, each degrades on its own —

- **Gestures + paste**: the user enables "OpacusR" once in **Settings → Accessibility**; the consent dialog says when it is off. Mapping of the desktop protocol onto touch reality:
  - left button down/move/up → a **drag** (one continued `GestureDescription` stroke per move segment, `StrokeDescription.continueStroke`; needs **Android 8+** — on older devices a plain tap fallback covers single clicks);
  - right button → **long press** (the touch equivalent of right click);
  - wheel → a **short swipe** at the last pointer position (protocol positive dy = wheel UP → finger swipes DOWN, mirroring uinput.rs); suppressed while a drag is running;
  - `Escape` → **Back** (`GLOBAL_ACTION_BACK` — editors cannot consume Esc anyway).
- **Keys + text (v2, IME)**: the user selects the silent «OpacusR» keyboard once as the current input method (it renders NO UI; local typing is inert while selected — switch keyboards from quick settings to type locally, the AnyDesk tradeoff). Text rides `InputConnection.commitText` — real Unicode (emoji, CJK) WITHOUT clobbering the clipboard; editing keys (Enter, Tab, Backspace/Delete, arrows, Home/End, PgUp/PgDn, Insert, Space, F1–F12) ride `InputConnection.sendKeyEvent` with SHIFT/CTRL/ALT/META state (Ctrl+C/V/X/A work in editors that handle them). Modifier chords on letters/digits become real key events; punctuation chords stay unsupported (typed punctuation arrives as `text()` anyway); CapsLock/NumLock/PrintScreen/ContextMenu are unsupported. When the keyboard is not selected (or no editor has focus), `text()` falls back to the v1 clipboard + `ACTION_PASTE` path (clobbers the clipboard) and keys report unsupported honestly.

Hover moves without a held button are dropped (touch screens have no hover). The device paths (real gesture dispatch, real IME commits on hardware) are untested in CI — CI proves javac/aapt2/d8 compile the shims and the manifest links; the first live run should be watched. Audio capture is not implemented for phones.

**iOS (viewer core, this release)**: the whole viewer dependency graph compiles for `aarch64-apple-ios` in CI — proto → crypto → transport → codec → capture/input stubs → client → agent → egui app → the new `opacusr-ios` static shell. The WebRTC data-channel stack is **not compiled** for iOS: webrtc 0.14 → webrtc-util 0.12 → nix 0.26 references `libc::sockaddr_ctl`, which exists for macOS but not iOS, so the module is cfg-gated off there (`TransportChoice::Auto` degrades to the TCP relay, `WebRtcOnly` fails closed, an iOS host answers raw offers with an explicit `Reject`). LAN-direct TCP works as-is. The renderer is **wgpu (Metal)**: glutin — the glow backend — has no iOS support, so eframe is per-target (workspace entry `default-features = false`; desktop/Android spell out the glow set). What is still missing for a runnable app: **signing** — CI already builds the app shell (UIKit entry + `libopacusr_ios.a` linked via `native-static-libs`, sanity-checked Mach-O) and packages an unsigned IPA (`opacusr-<version>-ios-unsigned.ipa`, self-sign with a free Personal Team via Xcode / AltStore / Sideloadly — see `ios/README.md`); a TestFlight/App Store build needs a paid Apple Developer account. ReplayKit host capture stays a roadmap item.

**iOS typing (v0.19.0 WIP)**: the session toolbar carries the ⌨ soft-keyboard toggle (driven through `ViewportCommand::IMEAllowed` — egui-winit turns it into winit's `set_ime_allowed`, which is become/resignFirstResponder on the UIKeyInput WinitView; NO Swift involved) and the ⌶ control-keys strip toggle (sticky Ctrl/Alt/Shift/Win, arrows, F1–F12, a–z — what no soft keyboard can produce); while ⌨ is on, keys forward to the remote desktop even without egui focus (`opacusr_app::soft_keyboard` — Android rides its JNI hook, desktop is a no-op; the wire path `Command::TextInput`/`Command::KeyEvent` is shared and unchanged). UI text fields (chat, address, password) summon the keyboard on their own through egui's `output.ime` → egui-winit IME flow — on Android this rides winit's `show_soft_input`. The keyboard floats over the video on iOS (no inset compensation yet); device-level behavior is CI-untestable — the first live run should be watched.

## Privacy mode

Privacy mode (`privacy_mode` in `agent.toml`, `--privacy` on the CLI) keeps
what happens in a remote session off the host's physical screens. Two
mechanisms, picked per session with fail-open degradation:

- **v2 — virtual display (Linux/X11, default `privacy_display = "auto"`)**:
  when the session starts, the agent spawns a dedicated `Xvfb` server (the
  `xvfb` package; `privacy_display = "xvfb:1280x800"` sets the geometry,
  default `1920x1080`) and the WHOLE session runs there — capture
  (`x11rb` on the virtual root), remote input (enigo/XTEST on the virtual
  server) and the cursor overlay (XFixes on the virtual server) all bind
  to the virtual server explicitly (no `DISPLAY` environment juggling, so
  concurrent sessions stay independent). Clipboard sync keeps working
  against the host's real desktop clipboard. The viewer sees and controls
  a separate desktop; the physical
  screens keep showing the user's own desktop and keep taking local input —
  nothing sensitive ever appears on them, and the host can keep working
  while a session is active. A window manager is started best-effort
  (`openbox`, `metacity`, `mutter`, …), falling back to a bare `xterm`;
  without either, the desktop is an empty root window (still streamable
  and controllable). This works from X11 AND Wayland sessions alike (the
  virtual server is independent of the session type), and the Xvfb guard
  is killed with the session — a crashed agent leaves a stale socket file
  at worst, which the next spawn reclaims (the picker only treats servers
  that actually answer as taken). Physical display blanking (v1) is
  skipped while the virtual display serves the session.
- **v1 — display blanking (everywhere else, and the Linux fallback)**:
  when no virtual display is available (no `Xvfb` binary, `privacy_display
  = "off"`, macOS, Windows without an installed virtual-display driver),
  the physical displays are put to sleep while the session runs — a
  bystander sees a dark monitor while the viewer keeps working (Windows
  `SC_MONITORPOWER`, X11 `xset dpms force off`, macOS `pmset
  displaysleepnow`; capture keeps running; wake on session end; user
  activity also wakes it — combine with `lock_input`). Fail-open: when
  the platform cannot blank (Wayland, headless) the session continues
  unblanked with a notice. Both mechanisms are fail-open and crash-safe.
- **Windows**: the opacusr IddCx virtual-display driver (`driver/iddcx/`,
  built and test-signed by the `driver.yml` workflow) puts an "opacusr
  Virtual Display Adapter" monitor into the normal screen list. With
  privacy mode on and `privacy_display != "off"` the agent captures that
  monitor automatically (the adapter description carries the opacusr
  brand; foreign IddCx drivers are NEVER auto-preferred) — the session
  runs on the virtual monitor while the physical screens stay live, and
  v1 blanking stays the fallback when the driver is not installed or the
  monitor is not attached. Foreign IddCx drivers still just appear as
  extra selectable screens; a Windows host without any virtual monitor
  gets v1 blanking as usual. Production attestation signing (EV cert via
  the Hardware Dev Center) is the release-distribution follow-up — the
  test-signed artifact stays CI-only.

## Printing

Printing is a viewer-side OS hand-off; the paper never leaves the viewer's machine.

- **Dispatch (both the v1 frame print and the proto v12 channel):** Linux/macOS — CUPS `lp <file>`; Windows — PowerShell `Start-Process -Verb Print` on the file, which opens the association's print flow (Adobe Reader for PDF, the Photos print dialog for PNG, …). `lp` missing / no printer configured surfaces as an honest error in the UI, never a panic.
- **Proto v12 print channel** (`print_redirect`, spool dir `~/OpacusR-Print` by default): documents dropped into the host's spool dir are offered to the connected viewer and print on ITS local printer after an explicit prompt (the desktop viewer always asks; `auto_accept_print` is an opt-in setting). Documents are assembled to a temp file with the extension preserved (the Windows verb dispatches by association), SHA-256-verified before dispatch, hard-capped at 100 MiB. The spool file is consumed only on a delivered success verdict; every refusal/timeout/disconnect releases it back.
- **Virtual printer feeding the spool** (`opacusr-agent printer install|remove|status`, M1 second half): a machine-wide OS printer `OpacusR-Print` whose jobs land in the spool dir as ordinary documents — the watcher offers them exactly like hand-dropped files, all prompt/claim/verdict semantics unchanged. Nothing ever prints on the host; the "printer" is a one-way feed.
  - **Windows:** the built-in «Microsoft Print To PDF» driver bound to a **Local Port** pointing at `<print_spool_dir>\print-to-opacusr.pdf` — the driver renders every job to PDF and the port writes it into the spool silently (no save dialog; the save dialog only belongs to the `PORTPROMPT:` port). The port list lives in `HKLM\SYSTEM\CurrentControlSet\Control\Print\Monitors\Local Port\Ports`, so install/remove needs an **elevated prompt** and one **Print Spooler restart** (queued jobs on other printers are cancelled — the installer warns in the docs, not by surprise). One helper script (`printer/opacusr-printer.ps1`), driven with `-Action install|remove|status`, idempotent. Caveats: Server SKUs may lack the driver (`Get-PrinterDriver` check fails with an honest error), and the port writes ONE fixed file name — two quick consecutive prints overwrite each other (the watcher's stability check + claim rename keep pickups consistent).
  - **Linux / macOS:** a CUPS backend script `opacusr` (POSIX sh, root:root 0755) installed into `/usr/lib/cups/backend` (Debian/Fedora/Arch) or `/usr/libexec/cups/backend` (macOS), plus a **raw queue** `OpacusR-Print` with device URI `opacusr:` (`lpadmin -p OpacusR-Print -E -v opacusr:` — raw, no PPD, so app-submitted PDFs pass through unfiltered). CUPS runs the backend as root per job; it verifies the magic bytes (`%PDF` / `\x89PNG` — anything else aborts the job with exit 2, so PostScript/raster queues never litter the spool), names the document `job<id>-<epoch>-<title>.pdf|png` (title sanitized to `A-Za-z0-9._-` — no path separators), writes it atomically (temp + rename) and chowns it back to the **printing user** (`~user/OpacusR-Print`; ownership is verified — a spool dir the user cannot write would break the watcher's claim renames, so such a job fails loudly). A custom spool location (`OPACUSR_CONFIG_DIR` setups) is encoded in the device URI: `lpadmin -v opacusr:/some/dir` — CUPS hands the URI to the backend via `DEVICE_URI` and every job goes there. Install/remove needs root (`sudo opacusr-agent printer install`); `printer status` reports backend, queue (`lpstat -v`) and the agent's spool dir. On macOS the backend resolves homes via `dscl` (with the standard `/Users/<user>` fallback); on Linux via `getent`/`/etc/passwd`.
  - **Security:** the host never renders or stores the document beyond the spool pass-through; the CUPS backend runs in CUPS's controlled environment (no user-controlled env reaches it), accepts only the two wire formats, and never deletes anything (consumption stays with the watcher's verdict rules). The Windows helper writes only inside the configured spool dir and the fixed port registry value.

## Headless / CI usage

Both sides can run without any real display or input device:

- Host: `opacusr-agent run --test-source` streams the deterministic synthetic pattern (no X/Win32 needed) — this is exactly what the E2E test does in-process.
- Input: `NullInjector` logs/discards events, keeping the session loop honest without touching a desktop.
- A full viewer↔host session (auth, frames, input, chat, files, terminal) can be exercised on any CI runner; see `crates/opacusr-agent/tests/full_session.rs`.

## Build matrix

| Target | Notes |
| --- | --- |
| `x86_64-unknown-linux-gnu` | primary; X11 dev packages required |
| `aarch64-unknown-linux-gnu` | cross-compiles; same deps on target |
| `x86_64-pc-windows-msvc` | primary Windows target |
| `aarch64-apple-darwin` / `x86_64-apple-darwin` | experimental |
| `aarch64-linux-android` / `aarch64-apple-ios` | Android: full APK; iOS: full viewer graph (no webrtc — TCP relay / LAN direct) |

CI (`.github/workflows/ci.yml`) runs fmt, clippy and the test suite on Linux, Windows and macOS.
