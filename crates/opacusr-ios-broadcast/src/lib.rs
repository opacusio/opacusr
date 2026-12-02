//! OpacusR ReplayKit broadcast host: the staticlib the iOS upload
//! extension links (`libopacusr_ios_broadcast.a`).
//!
//! The phone-as-host flow (see opacusr-capture::replaykit for the frame
//! path):
//!
//! 1. The user starts a screen broadcast from Control Center and picks
//!    «OpacusR»; the system spawns the upload extension process
//!    (`ios/Broadcast/SampleHandler.swift` in the Xcode bundle).
//! 2. The handler reads the config JSON the app mirrored into the
//!    shared App-Group `UserDefaults` and calls
//!    [`opacusr_broadcast_start`] — the OpacusR agent service
//!    (registration, password gate, session accept, H.264/JPEG streaming
//!    over the TCP relay / LAN direct) runs on a dedicated thread inside
//!    the extension.
//! 3. Every video sample is pushed through [`opacusr_broadcast_push_video`]
//!    into the shared slot; the session pulls at the configured fps.
//!    Audio samples are ignored (the agent is built without the audio
//!    feature on iOS).
//! 4. [`opacusr_broadcast_stop`] (from `broadcastFinished` / crashes /
//!    the app killing the broadcast) shuts the service down and clears
//!    the frame slot; an in-flight session closes with an honest capture
//!    error.
//!
//! Consent: starting a broadcast IS the consent — the system dialog the
//! user approved covers every session that follows while it is live.
//! The consent closure therefore auto-admits viewers as VIEW-ONLY (iOS
//! cannot inject remote input; the roadmap keeps «input bridging where
//! iOS allows» open) — the password gate still applies on the wire.
//!
//! The FFI entry module compiles on EVERY platform (same discipline as
//! `opacusr-capture::replaykit` and `android_projection.rs`): desktop
//! `cargo clippy/test` type-checks the iOS wiring permanently, so an
//! iOS-only type error can never surface for the first time in the CI
//! mobile job. On non-iOS targets the exported C symbols just sit in
//! the local staticlib, unused.

mod entry {
    use opacusr_agent::broadcast::BroadcastSpec;
    use opacusr_agent::service::{AgentEvent, AgentService, SessionDecision};
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};

    /// Exit codes surfaced to the Swift side (logged verbatim there).
    const OK: c_int = 0;
    const ERR_NULL_ARG: c_int = 1;
    const ERR_BAD_JSON: c_int = 2;
    const ERR_ALREADY_RUNNING: c_int = 3;
    const ERR_NO_PASSWORD: c_int = 4;
    const ERR_SPAWN: c_int = 5;

    /// One live broadcast service: the shutdown channel plus the worker
    /// thread handle. Replaced on every start; taken by stop.
    struct Handle {
        shutdown: tokio::sync::watch::Sender<bool>,
    }

    static HANDLE: Mutex<Option<Handle>> = Mutex::new(None);
    /// Last human-readable failure — surfaced through the status JSON.
    static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

    fn record_error(msg: &str) {
        if let Ok(mut guard) = LAST_ERROR.lock() {
            *guard = msg.replace('\n', " ");
        }
    }

    fn status_doc() -> String {
        let running = HANDLE.lock().map(|g| g.is_some()).unwrap_or(false);
        let frames = opacusr_capture::replaykit::frame_seq();
        let size = opacusr_capture::replaykit::last_frame_size();
        let err = LAST_ERROR.lock().map(|g| g.clone()).unwrap_or_default();
        let (w, h) = size.unwrap_or((0, 0));
        format!(
            r#"{{"running":{running},"broadcast_active":{},"frames":{frames},"w":{w},"h":{h},"last_error":"{}"}}"#,
            opacusr_capture::replaykit::is_active(),
            err.replace('"', "'"),
        )
    }

    /// Start the broadcast host service. `config_json` is the mirrored
    /// [`BroadcastSpec`] document (opacusr-agent::broadcast). Returns one of the
    /// `ERR_*` codes; 0 = the service is registering (the first viewer
    /// connects through the normal session flow).
    ///
    /// SAFETY: `config_json` must be a valid NUL-terminated UTF-8 C
    /// string (Swift passes the UserDefaults string it read).
    #[no_mangle]
    #[allow(clippy::not_unsafe_ptr_arg_deref)] // exported C symbol: the ABI mandates raw-pointer params (null-checked below)
    pub extern "C" fn opacusr_broadcast_start(config_json: *const c_char) -> c_int {
        if HANDLE.lock().map(|g| g.is_some()).unwrap_or(true) {
            tracing::warn!(target: "opacusr", "broadcast: start refused — already running");
            return ERR_ALREADY_RUNNING;
        }
        if config_json.is_null() {
            record_error("start: config JSON pointer is null");
            return ERR_NULL_ARG;
        }
        let raw = unsafe { CStr::from_ptr(config_json) };
        let json = match raw.to_str() {
            Ok(s) => s,
            Err(e) => {
                record_error(&format!("start: config JSON is not UTF-8: {e}"));
                return ERR_BAD_JSON;
            }
        };
        let spec = match BroadcastSpec::parse(json) {
            Ok(s) => s,
            Err(e) => {
                record_error(&format!("start: {e}"));
                return ERR_BAD_JSON;
            }
        };
        if let Err(e) = spec.validate() {
            record_error(&format!("start: {e}"));
            return ERR_NO_PASSWORD;
        }
        let cfg = spec.to_agent_config();

        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let unattended = cfg.is_unattended();

        let spawned = std::thread::Builder::new()
            .name("opacusr-broadcast".into())
            .spawn(move || {
                // A current-thread runtime keeps the extension's footprint
                // small (the service is one registration + one session).
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        record_error(&format!("runtime: {e}"));
                        return;
                    }
                };
                // Notices go to the os_log-backed tracing subscriber; the
                // channel MUST still be drained or an unbounded queue
                // grows with every event.
                let drain = tokio::task::spawn_blocking(move || {
                    while let Some(ev) = events_rx.blocking_recv() {
                        match ev {
                            AgentEvent::Notice(n) => {
                                tracing::info!(target: "opacusr", "host notice: {n}")
                            }
                            other => tracing::debug!(target: "opacusr", "host event: {other:?}"),
                        }
                    }
                });
                let svc = AgentService {
                    cfg,
                    events: events_tx,
                    demo: false,
                    unattended,
                    my_id: Arc::new(AtomicU64::new(0)),
                    mdns: None,
                    census: Arc::default(),
                };
                // Broadcast started = consent given (the system dialog the
                // user approved). Viewers are admitted VIEW-ONLY: iOS has
                // no input injector; the session is a one-way screen
                // source until the input-bridging roadmap item lands.
                let consent = |_id: opacusr_proto::PeerId,
                               _name: &str,
                               _platform: opacusr_proto::Platform|
                 -> SessionDecision { SessionDecision::ViewOnly };
                let _ = rt.block_on(svc.run(consent, shutdown_rx));
                drain.abort();
                tracing::info!(target: "opacusr", "broadcast host service stopped");
            });

        match spawned {
            Ok(_join) => {
                if let Ok(mut guard) = HANDLE.lock() {
                    *guard = Some(Handle {
                        shutdown: shutdown_tx,
                    });
                }
                // Frames may already be queued (ReplayKit delivers the
                // first samples before this call returns); flip the gate
                // so the capture backend hands them out.
                opacusr_capture::replaykit::mark_started();
                tracing::info!(target: "opacusr", "broadcast host started");
                OK
            }
            Err(e) => {
                record_error(&format!("spawn: {e}"));
                ERR_SPAWN
            }
        }
    }

    /// Push one BGRA video sample (ReplayKit's pixel format). Called per
    /// `processSampleBuffer` on the system's sample thread.
    ///
    /// SAFETY: `data` must point at `len` readable bytes (the locked
    /// CVPixelBuffer plane).
    #[no_mangle]
    #[allow(clippy::not_unsafe_ptr_arg_deref)] // exported C symbol: the ABI mandates raw-pointer params (null-checked below)
    pub extern "C" fn opacusr_broadcast_push_video(
        data: *const u8,
        len: usize,
        width: c_int,
        height: c_int,
        bytes_per_row: c_int,
    ) -> c_int {
        if data.is_null() {
            return ERR_NULL_ARG;
        }
        if width <= 0 || height <= 0 || bytes_per_row <= 0 {
            record_error("push: non-positive geometry");
            return ERR_BAD_JSON; // geometry misuse — closest honest bucket
        }
        let slice = unsafe { std::slice::from_raw_parts(data, len) };
        match opacusr_capture::replaykit::push_bgra(
            slice,
            bytes_per_row as usize,
            width as u32,
            height as u32,
        ) {
            Ok(()) => OK,
            Err(e) => {
                record_error(&format!("push: {e}"));
                ERR_BAD_JSON
            }
        }
    }

    /// Stop the host service (user ended the broadcast / the system tore
    /// it down). Safe to call from any thread, idempotent.
    #[no_mangle]
    pub extern "C" fn opacusr_broadcast_stop() {
        let handle = HANDLE.lock().ok().and_then(|mut g| g.take());
        opacusr_capture::replaykit::mark_stopped();
        if let Some(h) = handle {
            let _ = h.shutdown.send(true);
            // No join on purpose: `broadcastFinished` runs on the system's
            // teardown path and must not block; the runtime unwinds on its
            // own thread within the watch-tick grace period.
        }
        tracing::info!(target: "opacusr", "broadcast stop signalled");
    }

    /// Diagnostics JSON for the Swift-side log:
    /// `{"running":…,"broadcast_active":…,"frames":…,"w":…,"h":…,"last_error":"…"}`
    ///
    /// The returned pointer lives in a static and is valid until the next
    /// call from ANY thread — the Swift side copies it into a String
    /// immediately (String(cString:)).
    #[no_mangle]
    pub extern "C" fn opacusr_broadcast_status_json() -> *const c_char {
        // One leaked byte per process lifetime is cheaper than racing
        // readers against a mutex-backed buffer they must copy anyway.
        let leaked: &'static CString = Box::leak(Box::new(
            CString::new(status_doc()).unwrap_or_else(|_| CString::default()),
        ));
        leaked.as_ptr()
    }
}

pub use entry::{
    opacusr_broadcast_push_video, opacusr_broadcast_start, opacusr_broadcast_status_json,
    opacusr_broadcast_stop,
};
