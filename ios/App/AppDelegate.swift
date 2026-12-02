import UIKit

/// Minimal UIKit entry for the OpacusR iOS app shell.
///
/// The Rust side (crates/opacusr-ios) exports `opacusr_ios_run` — an
/// `extern "C"` function that sets up tracing/config and calls
/// `eframe::run_native` (egui/winit). winit's iOS backend drives the
/// main CFRunLoop from there for the rest of the process lifetime, so
/// the hand-off must happen on the MAIN thread.
///
/// Hand-off timing: blocking `didFinishLaunchingWithOptions` would keep
/// UIKit from starting the run loop at all, so the call is queued with
/// `DispatchQueue.main.async` — it executes inside the first run-loop
/// iteration after launch returns, and never comes back (by design).
///
/// Config mirror: the ReplayKit upload extension runs in a SEPARATE
/// process and cannot read this app container, so the host settings
/// (agent.toml, edited in the egui UI) are mirrored into the shared
/// App-Group `UserDefaults` — `opacusr_ios_host_config_json` reads the
/// config on the Rust side, a background loop writes it into the app
/// group every few seconds (the main thread never leaves the egui run
/// loop). The extension reads the JSON at `broadcastStarted`.
///
/// No storyboard / scene manifest on purpose: winit creates and owns
/// its own UIWindow; Swift only boots the process.
@main
class AppDelegate: UIResponder, UIApplicationDelegate {
    private static let appGroupSuite = "group.io.opacusr.app"
    private static let configKey = "opacusr.broadcast.config"

    func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]?
    ) -> Bool {
        Self.mirrorHostConfig()
        Self.startConfigMirrorLoop()
        DispatchQueue.main.async {
            opacusr_ios_run()
        }
        return true
    }

    /// Background mirror loop: keeps the App-Group copy in sync while
    /// the user edits settings in the UI. Utility QoS — negligible cost,
    /// suspends with the app.
    private static func startConfigMirrorLoop() {
        DispatchQueue.global(qos: .utility).async {
            while true {
                Thread.sleep(forTimeInterval: 5)
                mirrorHostConfig()
            }
        }
    }

    /// Read the host config through the Rust FFI and write it into the
    /// shared app group. Safe to call from any thread.
    private static func mirrorHostConfig() {
        let ptr = opacusr_ios_host_config_json()
        guard let ptr = ptr else { return }
        // Copy immediately per the FFI contract (the buffer belongs to
        // the Rust side and is replaced on the next call).
        let json = String(cString: ptr)
        UserDefaults(suiteName: appGroupSuite)?.set(json, forKey: configKey)
    }
}
