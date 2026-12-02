# OpacusR iOS app bundle

A real Xcode app bundle (viewer app + ReplayKit broadcast upload
extension) built by CI from the XcodeGen spec `ios/project.yml`: the
Rust static libraries (`crates/opacusr-ios` → `libopacusr_ios.a`,
`crates/opacusr-ios-broadcast` → `libopacusr_ios_broadcast.a`) linked
with the Swift glue into `OpacusR.app` (embedding
`OpacusRBroadcast.appex`), packaged as
`opacusr-<version>-ios-unsigned.ipa`.

## What is verified in CI

`cargo check --target aarch64-apple-ios` only type-checks. The build
step (`scripts/build_ios_app.sh`) does the real thing on `macos-latest`:

1. Builds both static libs with `cargo rustc … --print
   native-static-libs` — the canonical framework/library list needed to
   link each archive (Metal, UIKit, Security, CoreGraphics, ...). That
   list is written into the GENERATED xcconfigs (`ios/gen/`), so it
   tracks every wgpu/winit/objc2 bump automatically.
2. `xcodegen generate` turns `ios/project.yml` into
   `ios/OpacusR.xcodeproj` (two targets, the embedded extension, the
   asset catalog, the schemes).
3. `xcodebuild -sdk iphoneos` builds the app + extension unsigned
   (CODE_SIGNING_ALLOWED=NO) — real plists, entitlements, icon.
4. Sanity: `plutil -lint`, arm64 Mach-O, iOS SDK linkage, the
   `_opacusr_ios_run` symbol in the app binary and
   `_opacusr_broadcast_start` in the extension binary.
5. Package `Payload/OpacusR.app` → unsigned IPA.

## The two targets

| Target | Library | Runs |
| --- | --- | --- |
| `OpacusR` (application, `io.opacusr.app`) | `libopacusr_ios.a` (egui/wgpu viewer stack) | the phone as a VIEWER: connect by partner ID (TCP relay) or `ip:port` (LAN direct), watch the shared screen |
| `OpacusRBroadcast` (broadcast upload extension, `io.opacusr.app.broadcast`) | `libopacusr_ios_broadcast.a` (agent graph: signaling, TCP relay, encoding — NO egui/wgpu, upload extensions live under a tight memory budget) | the phone as a HOST: ReplayKit screen broadcast (see below) |

The extension runs the whole host session in its own process: it reads
the host config the app mirrored into the shared App-Group
`UserDefaults` (`group.io.opacusr.app`, key `opacusr.broadcast.config`)
and drives `libopacusr_ios_broadcast.a` through the C FFI
(`opacusr_broadcast_start` / `_push_video` / `_stop` /
`_status_json`). Frames flow from ReplayKit (`CMSampleBuffer` BGRA
rows) through `opacusr-capture::replaykit` (swizzle → RGBA) into the
normal session pipeline; the system broadcast dialog IS the consent and
viewers are admitted view-only (iOS has no input injection — the
«input bridging where iOS allows» roadmap item is separate). Audio
samples are ignored (the agent builds without the audio feature on
iOS).

### Phone-as-host flow

1. In the app: set the host password (the host tab saves it into
   `agent.toml`; on iOS the OS keychain is unavailable, so the password
   lives in the 0600 config file) and — for remote viewing over the
   internet — the signaling server URL. Without a server the phone
   still advertises on the LAN (beacon + mDNS + direct TCP).
2. Start a screen broadcast from Control Center (long-press the screen
   recording button) and pick **OpacusR**. The extension starts the
   host service; the phone registers under its partner ID.
3. A viewer connects to that ID as usual; the phone streams its screen.
   Missing settings (no password, no config) fail the broadcast with a
   user-visible reason instead of a dead stream.

## Why unsigned

There is no Apple Developer certificate in CI (a paid account is
required for code signing; TestFlight/App Store later). An unsigned IPA
cannot be installed as-is — self-sign it first:

- **Xcode (free Personal Team):** open the IPA's `Payload/OpacusR.app`
  in Xcode via an empty project, or `codesign` with your identity and
  an updated `CFBundleIdentifier` (Personal Teams may not use
  `io.opacusr.*` — re-sign BOTH targets and update the App Group id in
  both entitlements files and in the Swift constants
  (`appGroupSuite`), they must match).
- **AltStore / Sideloadly / TrollStore:** point them at the IPA; they
  re-sign automatically with your Apple ID (group/bundle-id caveats as
  above).
- **TestFlight/App Store:** needs a paid account — signing identity +
  provisioning profile in CI secrets, `DEVELOPMENT_TEAM` in
  `ios/project.yml`, and App Store screenshots/metadata. The project is
  already TestFlight-shaped (icon, entitlements, encryption-exemption
  key).

## Files

| Path | Purpose |
| --- | --- |
| `project.yml` | XcodeGen spec: both targets, bundle ids, entitlements, icon, scheme. |
| `App/AppDelegate.swift` | UIKit entry: hands the main thread to `opacusr_ios_run()` via `DispatchQueue.main.async` (blocking `didFinishLaunchingWithOptions` would deadlock — winit needs the run loop first) and mirrors the host config into the App Group every 5 s from a background loop. |
| `App/bridging.h` | C declarations of the app-side FFI (`opacusr_ios_run`, `opacusr_ios_host_config_json`). |
| `App/Info.plist.in` | App manifest template; `@VERSION@` comes from `Cargo.toml` (or `$VERSION`). Minimum iOS 13.0, no storyboard — winit owns the window. |
| `Broadcast/SampleHandler.swift` | `RCBroadcastSampleHandler`: reads the mirrored config, starts/stops the Rust host service, pumps BGRA video samples into it, fails honestly (user-visible reason) when the setup is missing. |
| `Broadcast/broadcast.h` | C declarations of the broadcast FFI (`opacusr_broadcast_*`). |
| `Broadcast/Info.plist.in` | Extension manifest (NSExtensionPointIdentifier `com.apple.broadcast-services-upload`, principal class `SampleHandler`). |
| `entitlements/*.entitlements` | Shared App Group `group.io.opacusr.app` for both targets. |
| `Assets.xcassets` | App icon (single-size 1024). |
| `scripts/build_ios_app.sh` | The whole pipeline above; used by CI (`ci.yml` debug, `release.yml` release). |
| `gen/` + `OpacusR.xcodeproj` | GENERATED at build time (native link flags, processed plists, the project) — never committed. |

## Building locally

```sh
brew install xcodegen
rustup target add aarch64-apple-ios
bash scripts/build_ios_app.sh                 # debug profile, unsigned IPA
PROFILE=release bash scripts/build_ios_app.sh # release profile
```

The two Rust libraries rebuild only when needed (cargo caching); the
Xcode project is regenerated from `project.yml` on every run.
