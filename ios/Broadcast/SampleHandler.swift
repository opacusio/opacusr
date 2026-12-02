import Foundation
import ReplayKit

/// ReplayKit broadcast upload handler — the phone-as-host entry point.
///
/// The whole OpacusR host session (server registration, password gate,
/// session accept, JPEG/H.264 streaming over the TCP relay / LAN
/// direct) runs inside THIS extension process through
/// `libopacusr_ios_broadcast.a` — the C FFI declared in `broadcast.h`
/// and implemented in crates/opacusr-ios-broadcast. The app process
/// only mirrors the host settings into the shared App-Group
/// `UserDefaults` (the extension cannot read the app container).
///
/// Consent: starting the broadcast IS the consent — the system dialog
/// the user approved covers every session that follows while it is
/// live. The Rust side admits viewers view-only (iOS has no input
/// injection; «input bridging where iOS allows» is a separate roadmap
/// item).
///
/// Audio samples are ignored: the agent is built without the audio
/// feature on iOS (the vendored Opus is not wired for that target).
@objc(SampleHandler)
class SampleHandler: RPBroadcastSampleHandler {

    private static let appGroupSuite = "group.io.opacusr.app"
    private static let configKey = "opacusr.broadcast.config"

    /// Set once `opacusr_broadcast_start` returned 0 — guards the sample
    /// pump (the system may still deliver samples during teardown).
    private var running = false

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        let defaults = UserDefaults(suiteName: Self.appGroupSuite)
        guard let json = defaults?.string(forKey: Self.configKey),
              !json.isEmpty else {
            NSLog("opacusr-broadcast: no host config in the app group — the OpacusR app was never set up")
            self.failLaunch(
                "Нет настроек хоста: откройте приложение OpacusR и задайте пароль хоста, затем начните трансляцию заново"
            )
            return
        }

        let rc = json.withCString { ptr in opacusr_broadcast_start(ptr) }
        if rc == 0 {
            self.running = true
            NSLog("opacusr-broadcast: host service started (status: %@)",
                  Self.statusString())
        } else {
            // Exit codes mirror the Rust constants (ERR_NULL_ARG=1 …
            // ERR_SPAWN=5); 4 = no access password configured.
            let reason: String
            switch rc {
            case 4:
                reason = "Не задан пароль хоста (минимум 4 символа) — настройте доступ в приложении OpacusR"
            case 3:
                reason = "Трансляция уже запущена"
            case 2:
                reason = "Конфигурация повреждена — откройте приложение OpacusR и пересохраните настройки"
            default:
                reason = "Не удалось запустить хост-сервис (код \(rc)): \(Self.statusString())"
            }
            NSLog("opacusr-broadcast: start failed rc=%d — %@", rc, reason)
            self.failLaunch(reason)
        }
    }

    override func processSampleBuffer(
        _ sampleBuffer: CMSampleBuffer,
        with sampleBufferType: RPSampleBufferType
    ) {
        guard sampleBufferType == .video else { return } // audio: not wired (agent without audio on iOS)
        guard self.running else { return }
        guard let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            NSLog("opacusr-broadcast: sample without a pixel buffer")
            return
        }

        let width = CVPixelBufferGetWidth(pixelBuffer)
        let height = CVPixelBufferGetHeight(pixelBuffer)
        let bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer)

        CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else {
            NSLog("opacusr-broadcast: pixel buffer without a base address")
            return
        }

        // BGRA rows (ReplayKit's pixel format), stride may be padded —
        // the Rust side handles both (swizzle → RGBA, per-row stride).
        let bytes = base.assumingMemoryBound(to: UInt8.self)
        let rc = opacusr_broadcast_push_video(
            bytes,
            bytesPerRow * height,
            Int32(width),
            Int32(height),
            Int32(bytesPerRow)
        )
        if rc != 0 {
            NSLog("opacusr-broadcast: push failed rc=%d — %@", rc, Self.statusString())
        }
    }

    override func broadcastFinished() {
        if self.running {
            self.running = false
            opacusr_broadcast_stop()
            NSLog("opacusr-broadcast: broadcast finished (status: %@)", Self.statusString())
        }
    }

    /// Status JSON from the Rust side for the os_log line (copies the
    /// static buffer immediately per the FFI contract).
    private static func statusString() -> String {
        guard let ptr = opacusr_broadcast_status_json() else { return "?" }
        return String(cString: ptr)
    }

    /// Honest teardown with a user-visible reason (the system shows it
    /// in the screen-recording UI).
    private func failLaunch(_ reason: String) {
        self.finishBroadcastWithError(NSError(
            domain: "io.opacusr.broadcast",
            code: 2,
            userInfo: [NSLocalizedDescriptionKey: reason]
        ))
    }
}
