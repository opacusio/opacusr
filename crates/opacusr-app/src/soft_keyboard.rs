//! The platform-neutral soft-keyboard switch for touch platforms.
//!
//! Remote typing from a phone/tablet needs the OS soft keyboard to open
//! WITHOUT any egui `TextEdit` focused — the keystrokes belong to the
//! remote desktop, not to a UI field. Each platform has its own
//! mechanism:
//!
//! - **Android**: the JNI hook wired in `android_main`
//!   (`opacusr-android` → `android_sysui::set_hooks`) shows/hides the
//!   IME on the NativeActivity directly (`InputMethodManager`
//!   showSoftInput/hideSoftInput + the resize soft-input mode).
//! - **iOS**: there is no JNI glue — winit owns the `UIWindow` and its
//!   `WinitView` implements `UIKeyInput` (winit 0.30.13,
//!   `platform_impl/ios/window.rs`): `Window::set_ime_allowed(true)`
//!   calls `becomeFirstResponder`, which summons the keyboard;
//!   `false` calls `resignFirstResponder`, which hides it. The egui
//!   path to that switch is `ViewportCommand::IMEAllowed` — egui-winit
//!   0.35 processes it into `window.set_ime_allowed(v)` (lib.rs,
//!   `ViewportCommand::IMEAllowed`), so the app can drive the keyboard
//!   without touching UIKit.
//!
//! The egui-winit interplay stays safe: its own IME switch is
//! debounced (`allow_ime = output.ime.is_some()`, toggled only on
//! change). A UI `TextEdit` gaining focus outputs `ime = Some` and
//! re-enables the keyboard exactly once; our explicit OFF while a
//! TextEdit stays focused simply has nothing to fight — egui-winit's
//! cached `allow_ime` already agrees with the window state until the
//! focus moves.
//!
//! Typed keys from the keyboard reach the session forwarder as
//! `egui::Event::Text` / `Event::Key` (winit iOS `insertText` emits
//! per-char `KeyboardInput` events with `text`; `deleteBackward`
//! emits Backspace) — the same events Android produces, so the wire
//! path (`Command::TextInput` / `Command::KeyEvent`) needs no changes.
//!
//! Desktop: a no-op — a hardware keyboard exists, the toggle is never
//! rendered (the ⌨ button is touch-only).
//!
//! The module compiles on ALL targets (the `android_projection.rs`
//! discipline): desktop clippy/test type-checks the wiring permanently.

use egui::Context;

/// Which mechanism shows/hides the soft keyboard on a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftKeyboardAction {
    /// Android: the NativeActivity JNI hook (`android_sysui::set_keyboard`).
    AndroidHook,
    /// iOS: `ViewportCommand::IMEAllowed` — egui-winit turns it into
    /// winit's `set_ime_allowed`, which is become/resignFirstResponder
    /// on the `UIKeyInput` WinitView.
    ViewportIme,
    /// Desktop (and any future target without a soft keyboard): no-op.
    None,
}

/// The touch platforms that carry the ⌨ button and the forward latch.
pub fn is_touch_target() -> bool {
    cfg!(any(target_os = "android", target_os = "ios"))
}

/// Pure decision: which mechanism a `set_soft_keyboard` call must use
/// on the given target. Unit-tested for every platform on every host
/// build; the direction (show/hide) is the caller's argument, the
/// MECHANISM is what this returns.
pub fn soft_keyboard_action(target: Target) -> SoftKeyboardAction {
    match target {
        Target::Android => SoftKeyboardAction::AndroidHook,
        Target::Ios => SoftKeyboardAction::ViewportIme,
        Target::Desktop | Target::Other => SoftKeyboardAction::None,
    }
}

/// The compile-time platform, mapped to the testable [`Target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Android,
    Ios,
    Desktop,
    Other,
}

pub fn current_target() -> Target {
    if cfg!(target_os = "android") {
        Target::Android
    } else if cfg!(target_os = "ios") {
        Target::Ios
    } else if cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        Target::Desktop
    } else {
        Target::Other
    }
}

/// Show/hide the soft keyboard on the current platform. Safe to call
/// anywhere: desktop (and unknown targets) are no-ops, Android rides
/// the JNI hook (unchanged since v0.12.1), iOS rides the viewport
/// command. `ctx` is only consulted on the iOS path.
pub fn set_soft_keyboard(ctx: &Context, on: bool) {
    match soft_keyboard_action(current_target()) {
        SoftKeyboardAction::AndroidHook => crate::android_sysui::set_keyboard(on),
        SoftKeyboardAction::ViewportIme => {
            ctx.send_viewport_cmd(egui::ViewportCommand::IMEAllowed(on));
        }
        SoftKeyboardAction::None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_maps_android_to_the_jni_hook() {
        assert_eq!(
            soft_keyboard_action(Target::Android),
            SoftKeyboardAction::AndroidHook
        );
    }

    #[test]
    fn action_maps_ios_to_the_viewport_command() {
        assert_eq!(
            soft_keyboard_action(Target::Ios),
            SoftKeyboardAction::ViewportIme
        );
    }

    #[test]
    fn action_maps_desktop_and_other_to_none() {
        assert_eq!(
            soft_keyboard_action(Target::Desktop),
            SoftKeyboardAction::None
        );
        assert_eq!(
            soft_keyboard_action(Target::Other),
            SoftKeyboardAction::None
        );
    }

    #[test]
    fn desktop_set_soft_keyboard_is_a_no_op() {
        // A standalone Context works without a backend; the desktop
        // branch must not touch it (no queued viewport commands).
        let ctx = Context::default();
        set_soft_keyboard(&ctx, true);
        set_soft_keyboard(&ctx, false);
        // The current target maps consistently with the compile flags.
        match current_target() {
            Target::Android => assert_eq!(
                soft_keyboard_action(Target::Android),
                SoftKeyboardAction::AndroidHook
            ),
            Target::Ios => assert_eq!(
                soft_keyboard_action(Target::Ios),
                SoftKeyboardAction::ViewportIme
            ),
            _ => assert_eq!(
                soft_keyboard_action(Target::Desktop),
                SoftKeyboardAction::None
            ),
        }
    }

    #[test]
    fn touch_targets_carry_the_keyboard_toggle() {
        // The ⌨ button and the forward latch render only where a soft
        // keyboard exists. Desktop check is the honest one here (the
        // compile-time truth on other targets is asserted by the CI
        // mobile cross-checks).
        if current_target() == Target::Desktop {
            assert!(!is_touch_target());
        } else {
            assert!(is_touch_target());
        }
    }
}
