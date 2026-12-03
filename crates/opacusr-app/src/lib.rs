//! OpacusR desktop GUI (egui): connect to a host, view and control the
//! remote screen, chat, transfer files, open a remote terminal — and run
//! the host agent with unattended password / consent dialogs.

/// Android system-bar insets (status/navigation bars render over the
/// NativeActivity's edge-to-edge window; see the module docs).
pub mod android_insets;
/// Runtime system-UI hooks into the Android glue: landscape while a
/// session is live, immersive fullscreen, soft keyboard. Desktop: the
/// calls are no-ops (see the module docs).
pub mod android_sysui;
pub mod app;
pub mod branding;
pub mod contacts;
pub mod discovery;
pub mod home;
pub mod host_panel;
/// Experimental decentralized mode (embedded libp2p node). Desktop and
/// Android: the libp2p stack adds no new native build on Android —
/// aws-lc-rs/ring are already in the APK graph via opacusr-transport
/// (webrtc/dtls → rustls). iOS is out: the app is not built for iOS.
#[cfg(not(target_os = "ios"))]
pub mod p2p;
pub mod print;
#[cfg(windows)]
pub mod service_ctl;
pub mod settings;
#[cfg(windows)]
pub mod single_instance;
/// The platform-neutral soft-keyboard switch for touch platforms
/// (Android JNI hook / iOS ViewportCommand::IMEAllowed; see the module
/// docs). Compiled on ALL targets so desktop builds type-check it.
pub mod soft_keyboard;
pub mod theme;
#[cfg(any(windows, target_os = "macos"))]
pub mod tray;
pub mod update_banner;
pub mod view;

pub use app::App;

use egui::Context;

/// egui 0.35: panels (`Panel`, `CentralPanel`) are shown inside a `Ui`
/// instead of directly on the `Context`. Most of our UI functions still
/// take the `Context` (they mix panels with windows, input and painting),
/// so this recreates the root Ui eframe builds for `App::ui` — background
/// layer, viewport rect — and panels laid out through it stack and reserve
/// space exactly like the pre-0.35 `panel.show(ctx, …)` path.
pub fn root_ui(ctx: &Context) -> egui::Ui {
    egui::Ui::new(
        ctx.clone(),
        egui::Id::new((ctx.viewport_id(), "opacusr_root_ui")),
        egui::UiBuilder::new()
            .layer_id(egui::LayerId::background())
            .max_rect(ctx.viewport_rect()),
    )
}

/// Apply the Rev-3 design system (Carlito fonts + dark violet theme)
/// and CJK-capable fallback fonts so Russian/Chinese text renders even
/// on minimal systems (best effort — system fonts are usually fine).
pub fn install_fonts(cc: &eframe::CreationContext<'_>) {
    theme::install(&cc.egui_ctx);
}

/// Poll a tokio unbounded receiver without blocking the UI thread.
pub trait TryPoll<T> {
    fn poll_all(&mut self, f: impl FnMut(T));
}

impl<T> TryPoll<T> for tokio::sync::mpsc::UnboundedReceiver<T> {
    fn poll_all(&mut self, mut f: impl FnMut(T)) {
        while let Ok(item) = self.try_recv() {
            f(item);
        }
    }
}

/// Helper used by panels: mono-ish label.
pub fn hint(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).weak().small()));
}

/// Native single-file picker. Desktop only: Android/iOS have no
/// XDG file dialog — the caller gets `None` there (file picking is a
/// desktop-session feature).
pub fn pick_file() -> Option<std::path::PathBuf> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return rfd::FileDialog::new().pick_file();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return None;
}

/// Native multi-file picker (viewer → host upload).
pub fn pick_files() -> Option<Vec<std::path::PathBuf>> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return rfd::FileDialog::new().pick_files();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return None;
}

/// Native folder picker (downloads folder in the settings drawer).
pub fn pick_folder() -> Option<std::path::PathBuf> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return rfd::FileDialog::new().pick_folder();
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return None;
}

/// Shared context handle for spawning tokio work from the UI thread.
pub type Runtime = tokio::runtime::Runtime;

pub fn spawn_runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Convenience: run an async future on the app runtime from the UI thread.
pub fn rt_send<R: Send + 'static>(
    rt: &Runtime,
    fut: impl std::future::Future<Output = R> + Send + 'static,
) -> tokio::sync::oneshot::Receiver<R> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    rt.spawn(async move {
        let value = fut.await;
        let _ = tx.send(value);
    });
    rx
}

#[allow(dead_code)]
fn touch(ctx: &Context) {
    ctx.request_repaint();
}
