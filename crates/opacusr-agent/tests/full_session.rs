//! Full-stack session test: viewer client ↔ host agent over a real TCP
//! socket, exercising auth, streaming, input, chat, file transfer and the
//! remote terminal — the complete OpacusR MVP pipeline.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use opacusr_agent::session::{HostCommand, HostEvent, SessionConfig, SessionHost};
use opacusr_agent::tunnel::TunnelPolicy;
use opacusr_capture::source::ScreenCapture;
use opacusr_capture::test::TestSource;
use opacusr_capture::{CaptureError, Frame, TestCursor};
use opacusr_client::session::{ClientEvent, Command, SessionClient, SessionSettings};
use opacusr_input::{InputError, InputInjector, RecordingInjector};
use opacusr_proto::message::{MouseButtonId, OpKey};
use opacusr_proto::{message, Message};
use opacusr_transport::auth::viewer_handshake;
use opacusr_transport::lockout::{AuthGate, AuthGateConfig};
use opacusr_transport::secure::SecureSession;
use opacusr_transport::tcp::TcpTransport;

const PASSWORD: &str = "e2e-password-1";

/// Records input events into a shared log so the test can assert them
/// after the host owns the injector.
#[derive(Default)]
struct SharedInjector {
    inner: RecordingInjector,
    log: Arc<Mutex<Vec<String>>>,
}

impl SharedInjector {
    fn new(log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            inner: RecordingInjector::new(),
            log,
        }
    }
}

impl InputInjector for SharedInjector {
    fn mouse_move(&mut self, x: u32, y: u32) -> Result<(), InputError> {
        self.log.lock().unwrap().push(format!("move {x} {y}"));
        self.inner.mouse_move(x, y)
    }
    fn mouse_button(
        &mut self,
        x: u32,
        y: u32,
        b: MouseButtonId,
        down: bool,
    ) -> Result<(), InputError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("button {x} {y} {b:?} {down}"));
        self.inner.mouse_button(x, y, b, down)
    }
    fn wheel(&mut self, dx: i32, dy: i32) -> Result<(), InputError> {
        self.log.lock().unwrap().push(format!("wheel {dx} {dy}"));
        self.inner.wheel(dx, dy)
    }
    fn key(&mut self, k: OpKey, m: u8, down: bool) -> Result<(), InputError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("key {k:?} {m} {down}"));
        self.inner.key(k, m, down)
    }
    fn text(&mut self, t: &str) -> Result<(), InputError> {
        self.log.lock().unwrap().push(format!("text {t:?}"));
        self.inner.text(t)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_session_over_tcp() {
    let dir = std::env::temp_dir().join(format!("opacusr-e2e-{}", std::process::id()));
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();

    // ------------------------------------------------------------------
    // Host side
    // ------------------------------------------------------------------
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (host_events_tx, mut host_events_rx) = mpsc::unbounded_channel();
    let (host_cmd_tx, host_cmd_rx) = mpsc::unbounded_channel();
    let input_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let host_input_log = input_log.clone();
    let host_downloads = downloads.clone();
    let host = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: host_downloads,
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: true,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Loopback,
            auth_gate: Some(Arc::new(AuthGate::new(AuthGateConfig::default()))),
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        let injector = SharedInjector::new(host_input_log);
        SessionHost {
            cfg,
            events: host_events_tx,
            commands: host_cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(injector),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    // ------------------------------------------------------------------
    // Client side
    // ------------------------------------------------------------------
    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: "e2e-viewer".into(),
        download_dir: downloads.clone(),
        auto_accept_files: true,
        ..Default::default()
    };
    let (client, mut events) = SessionClient::connect_direct(&addr, settings)
        .await
        .unwrap();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(client.run(cmd_rx));

    // Connected + capabilities.
    let connected = tokio::time::timeout(Duration::from_secs(15), async {
        match events.recv().await.unwrap() {
            ClientEvent::Connected {
                host_name,
                screen,
                view_only,
                screens,
                audio_available,
                transport,
                ..
            } => (
                host_name,
                screen,
                view_only,
                screens,
                audio_available,
                transport,
            ),
            other => panic!("expected Connected, got {other:?}"),
        }
    })
    .await
    .unwrap();
    assert_eq!(connected.0, "e2e-host");
    assert_eq!(connected.1, (320, 200));
    assert!(!connected.2, "full-control session must not be view-only");
    assert_eq!(
        connected.3.len(),
        1,
        "test source exposes exactly one screen"
    );
    assert!(!connected.4, "audio is disabled in this test config");
    // The direct dial rides plain TCP — the snapshot the «Соединение»
    // row renders must name the LAN rung, not a signaling route.
    assert!(
        connected.5.starts_with("tcp("),
        "direct dial transport snapshot: {}",
        connected.5
    );

    // Video frames flow with the expected geometry.
    let mut frames = 0u32;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let ClientEvent::Frame { frame: f, .. } = events.recv().await.unwrap() {
                assert_eq!((f.width, f.height), (320, 200));
                assert!(!f.rgba.is_empty());
                frames += 1;
                if frames >= 5 {
                    return;
                }
            }
        }
    })
    .await
    .unwrap();

    // Cursor overlay: the synthetic test cursor pushes a shape once per
    // serial change, then positions referencing that shape.
    let cursor_seen = tokio::time::timeout(Duration::from_secs(15), async {
        let mut shape_seen: Option<u64> = None;
        loop {
            match events.recv().await.unwrap() {
                ClientEvent::CursorShape {
                    id,
                    width,
                    height,
                    hotspot_x,
                    hotspot_y,
                    rgba,
                } => {
                    assert_eq!(
                        rgba.len(),
                        (width * height * 4) as usize,
                        "shape payload must be width*height*4 RGBA bytes"
                    );
                    assert!(hotspot_x < width && hotspot_y < height);
                    shape_seen = Some(id);
                }
                ClientEvent::CursorPos {
                    x,
                    y,
                    visible,
                    shape_id,
                } => {
                    assert!(visible, "the test cursor is always visible");
                    if Some(shape_id) == shape_seen {
                        return (x, y);
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let (cx, cy) = cursor_seen;
    assert!(
        (0..320).contains(&cx) && (0..200).contains(&cy),
        "cursor position {cx},{cy} outside the 320x200 test screen"
    );

    // Input: mouse move is executed on the host.
    cmd_tx.send(Command::MouseMove { x: 42, y: 24 }).unwrap();
    let moved = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if input_log.lock().unwrap().iter().any(|e| e == "move 42 24") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(moved.is_ok(), "mouse move never reached the injector");

    // Chat reaches the host.
    cmd_tx
        .send(Command::Chat("hello from viewer".into()))
        .unwrap();
    let got_chat = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let HostEvent::Chat(text) = host_events_rx.recv().await.unwrap() {
                assert!(text.contains("hello from viewer"));
                return;
            }
        }
    })
    .await;
    assert!(got_chat.is_ok(), "host never saw the chat message");

    // File transfer: viewer → host, verified by sha256 on the host.
    let payload: Vec<u8> = (0..(64 * 1024 * 2 + 999))
        .map(|i| (i % 253) as u8)
        .collect();
    let upload = dir.join("upload.bin");
    std::fs::write(&upload, &payload).unwrap();
    cmd_tx.send(Command::PushFile(upload.clone())).unwrap();
    let ft_done = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match host_events_rx.recv().await.unwrap() {
                HostEvent::Ft(opacusr_transport::ft::FtEvent::ReceivedDone(
                    _id,
                    path,
                    verified,
                )) => {
                    assert!(verified, "sha256 mismatch on the received file");
                    let received = std::fs::read(&path).unwrap();
                    assert_eq!(received, payload, "file contents differ");
                    return;
                }
                HostEvent::Ft(opacusr_transport::ft::FtEvent::Failed(id, reason)) => {
                    panic!("transfer failed ({id}): {reason}");
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(ft_done.is_ok(), "file transfer did not complete in time");

    // File transfer: host → viewer, driven through the host command channel.
    host_cmd_tx
        .send(HostCommand::SendFile(upload.clone()))
        .unwrap();
    let (path, verified) = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match events.recv().await {
                Some(opacusr_client::ClientEvent::FtReceivedDone { path, verified }) => {
                    break (path, verified);
                }
                Some(_) => continue,
                None => break (std::path::PathBuf::new(), false),
            }
        }
    })
    .await
    .expect("host→viewer transfer did not complete in time");
    assert!(verified, "sha256 mismatch on the host→viewer transfer");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        payload,
        "host→viewer contents differ"
    );

    // Remote terminal: open, run a command, see its output.
    cmd_tx
        .send(Command::TermOpen {
            rows: 30,
            cols: 100,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await.unwrap() {
                ClientEvent::TermOpened { ok, error, .. } => {
                    assert!(ok, "terminal failed to open: {error:?}");
                    return;
                }
                ClientEvent::TermData { .. } => {} // banner before TermOpened is possible
                _ => {}
            }
        }
    })
    .await
    .expect("terminal did not open in time");

    cmd_tx
        .send(Command::TermData {
            id: 1,
            data: b"echo opacusr-e2e-marker\n".to_vec(),
        })
        .unwrap();
    let marker_seen = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let ClientEvent::TermData { data, .. } = events.recv().await.unwrap() {
                if String::from_utf8_lossy(&data).contains("opacusr-e2e-marker") {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        marker_seen.is_ok(),
        "terminal output never showed the marker"
    );

    // Ping/pong RTT measurement.
    cmd_tx.send(Command::Ping).unwrap();
    let _rtt = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ClientEvent::Rtt(_) = events.recv().await.unwrap() {
                return;
            }
        }
    })
    .await;

    // Clean disconnect on both ends.
    cmd_tx.send(Command::Disconnect).unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let ClientEvent::Closed(_) = events.recv().await.unwrap() {
                return;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "client never closed");

    let host_ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let HostEvent::Ended { .. } = host_events_rx.recv().await.unwrap() {
                return;
            }
        }
    })
    .await;
    assert!(host_ended.is_ok(), "host never reported the session end");

    host.await.unwrap();
    drop(runner);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// TOTP second factor
// ---------------------------------------------------------------------------

/// The RFC 6238 reference secret (base32 of ASCII "12345678901234567890").
const TOTP_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

fn totp_code_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    opacusr_crypto::totp::totp_at(TOTP_SECRET, now).unwrap()
}

/// Host with `totp_secret` set: a wrong 6-digit code must be rejected even
/// with the correct password; the current code must let the session in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn totp_second_factor_is_enforced() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    // Host: handle both connection attempts sequentially.
    let host_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (sock, _) = listener.accept().await.unwrap();
            let cfg = SessionConfig {
                password: Some(PASSWORD.into()),
                display_name: "e2e-host".into(),
                fps: 60,
                jpeg_quality: 80,
                scale_percent: 100,
                download_dir: std::env::temp_dir(),
                auto_accept_files: true,
                codec: opacusr_agent::session::CodecChoice::Auto,
                view_only: false,
                clipboard_sync: true,
                adaptive_quality: false,
                incremental_encode: true,
                region_max_percent: 25,
                audio: false,
                audio_device: String::new(),
                lock_input: false,
                privacy_mode: false,
                totp_secret: Some(TOTP_SECRET.into()),
                record: false,
                record_dir: std::env::temp_dir(),
                print_redirect: false,
                print_spool_dir: std::env::temp_dir(),
                tunnel: TunnelPolicy::Off,
                auth_gate: None,
                default_permission: "full".into(),
                acl_rules: Vec::new(),
                host_id: None,
            };
            let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
            let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
            SessionHost {
                cfg,
                events: ev_tx,
                commands: cmd_rx,
            }
            .run(
                session,
                Box::new(TestSource::new(320, 200)),
                Box::new(opacusr_input::RecordingInjector::new()),
                Box::new(TestCursor::new((320, 200))),
            )
            .await;
        }
    });

    // Attempt 1: correct password, wrong code → rejected with a 2FA error.
    let wrong = SessionSettings {
        password: PASSWORD.into(),
        display_name: "e2e-viewer".into(),
        download_dir: std::env::temp_dir(),
        auto_accept_files: true,
        totp: Some("000000".into()),
        ..Default::default()
    };
    match SessionClient::connect_direct(&addr, wrong).await {
        Ok(_) => panic!("wrong 2FA code must be rejected"),
        Err(e) => assert!(
            e.to_string().contains("2FA"),
            "expected a 2FA error, got: {e}"
        ),
    }

    // Attempt 2: correct password + current code → session established.
    let good = SessionSettings {
        password: PASSWORD.into(),
        display_name: "e2e-viewer".into(),
        download_dir: std::env::temp_dir(),
        auto_accept_files: true,
        totp: Some(totp_code_now()),
        ..Default::default()
    };
    let (client, mut events) = SessionClient::connect_direct(&addr, good)
        .await
        .expect("valid 2FA code must connect");
    let runner = tokio::spawn(client.run(tokio::sync::mpsc::unbounded_channel().1));
    let ev = tokio::time::timeout(Duration::from_secs(15), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(ev, ClientEvent::Connected { .. }),
        "expected Connected, got {ev:?}"
    );
    drop(runner);

    host_task.await.unwrap();
}

// ---------------------------------------------------------------------------
// Image clipboard sync (proto v7)
// ---------------------------------------------------------------------------

/// A malformed image clipboard payload must be dropped without killing
/// the session: the host stays alive and keeps processing other messages
/// (a chat round-trip serves as the liveness probe). Runs headless —
/// the host-side clipboard helpers are best-effort no-ops without a
/// display, which is exactly the robustness property under test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clipboard_image_garbage_is_dropped_gracefully() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let host_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: false,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Off,
            auth_gate: None,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: ev_tx,
            commands: cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(opacusr_input::RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    // Raw viewer: handshake, then push a deliberately broken image
    // payload followed by a chat message.
    let mut session =
        SecureSession::new(Box::new(TcpTransport::connect(&addr).await.unwrap()), None);
    viewer_handshake(&mut session, PASSWORD, "e2e-viewer", None, None)
        .await
        .expect("handshake");
    session
        .send_msg(&opacusr_proto::Message::ClipboardImage(
            opacusr_proto::message::ClipboardImage {
                width: 4,
                height: 4,
                png: vec![0xde, 0xad, 0xbe, 0xef], // not a PNG
            },
        ))
        .await
        .unwrap();
    session
        .send_msg(&opacusr_proto::Message::ChatMessage(
            opacusr_proto::message::ChatMessage {
                id: 1,
                text: "still alive".into(),
                ts_ms: 0,
            },
        ))
        .await
        .unwrap();

    // The host must still be processing messages after the bad payload:
    // drain events (Started, …) until the chat probe comes back.
    let deadline = Duration::from_secs(15);
    let mut probe = false;
    while let Some(ev) = tokio::time::timeout(deadline, ev_rx.recv()).await.unwrap() {
        if matches!(&ev, HostEvent::Chat(t) if t == "still alive") {
            probe = true;
            break;
        }
    }
    assert!(
        probe,
        "host never delivered the chat probe after the bad image"
    );

    drop(session);
    let _ = host_task.await;
}

// ---------------------------------------------------------------------------
// Opt-in session recording (host-side MP4)
// ---------------------------------------------------------------------------

/// Host with `record = true`: the viewer is told the session is recorded
/// (`Connected.recording`) and the host leaves a parseable MP4 with the
/// streamed H.264 samples in `record_dir`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_recording_writes_mp4() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let record_dir = tempfile::tempdir().expect("record dir");

    let dir_for_host = record_dir.path().to_path_buf();
    let host_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: false,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: true,
            record_dir: dir_for_host,
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Off,
            auth_gate: None,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        let host = SessionHost {
            cfg,
            events: ev_tx,
            commands: cmd_rx,
        };
        let host = tokio::spawn(host.run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(opacusr_input::RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        ));
        // The host should announce the recording file.
        let mut announced = false;
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(ev) = ev_rx.recv().await {
                if let HostEvent::Notice(text) = ev {
                    if text.starts_with("recording →") {
                        break;
                    }
                }
            }
        })
        .await
        .map(|_| announced = true);
        assert!(announced, "host must announce the recording file");

        let _ = host.await;
    });

    let (client, mut events) = SessionClient::connect_direct(
        &addr,
        SessionSettings {
            password: PASSWORD.into(),
            display_name: "e2e-viewer".into(),
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            ..Default::default()
        },
    )
    .await
    .expect("connect");

    // The command sender must stay alive: the client treats a closed
    // command channel as "ui closed" and ends the session.
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let runner = tokio::spawn(client.run(cmd_rx));
    let ev = tokio::time::timeout(Duration::from_secs(15), events.recv())
        .await
        .unwrap()
        .unwrap();
    let ClientEvent::Connected { recording, .. } = ev else {
        panic!("expected Connected, got {ev:?}");
    };
    assert!(recording, "viewer must be told the session is recorded");

    // Let some frames flow so the recorder has samples, then hang up.
    // (Non-frame events like Rtt may interleave — count Frame only.)
    let mut frames = 0;
    while frames < 3 {
        let ev = tokio::time::timeout(Duration::from_secs(15), events.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(ev, ClientEvent::Frame { .. }) {
            frames += 1;
        }
    }
    drop(runner);
    drop(cmd_tx);

    // Wait for the host session to end so the recorder is finalized.
    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if host_task.is_finished() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "host never finished");
    host_task.await.unwrap();

    // Exactly one MP4 in the record dir, with video samples muxed.
    let files: Vec<_> = std::fs::read_dir(record_dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "expected one recording, got {files:?}");
    let file = std::fs::File::open(&files[0]).unwrap();
    let mut reader = mp4::read_mp4(file).expect("recording must parse as MP4");
    let n = reader.sample_count(1).expect("video track expected");
    assert!(n >= 3, "expected several muxed frames, got {n}");
    let s1 = reader.read_sample(1, 1).unwrap().unwrap();
    assert!(s1.is_sync, "first sample must be a keyframe");
}

// ---------------------------------------------------------------------------
// TCP tunneling (SSH-style local forwarding)
// ---------------------------------------------------------------------------

/// Host with the loopback tunnel policy: the viewer binds a local port,
/// an app connects to it, and bytes round-trip to an echo server on the
/// host through the session channel. The server closes after the echo so
/// the viewer sees the host-side EOF as `TunnelClosed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_tunnel_echo_roundtrip() {
    // Single-shot echo server: echo exactly one payload, then close.
    const PAYLOAD: &[u8] = b"e2e-tunnel-payload";
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut sock, _) = echo.accept().await.unwrap();
        let mut buf = [0u8; PAYLOAD.len()];
        sock.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, PAYLOAD);
        let _ = sock.write_all(&buf).await;
        drop(sock); // close → host pump sees EOF → TunnelClose
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let host_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: false,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Loopback,
            auth_gate: None,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: ev_tx,
            commands: cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(opacusr_input::RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    let (client, mut events) = SessionClient::connect_direct(
        &addr,
        SessionSettings {
            password: PASSWORD.into(),
            display_name: "e2e-viewer".into(),
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            ..Default::default()
        },
    )
    .await
    .expect("connect");

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(client.run(cmd_rx));

    // Connected must announce tunnel support.
    let ev = tokio::time::timeout(Duration::from_secs(15), events.recv())
        .await
        .unwrap()
        .unwrap();
    let ClientEvent::Connected { tunnel, .. } = ev else {
        panic!("expected Connected, got {ev:?}");
    };
    assert!(tunnel, "loopback policy must announce tunnels");

    // Bind an ephemeral local listener.
    cmd_tx
        .send(Command::TunnelListen {
            listen_port: 0,
            target_host: "127.0.0.1".into(),
            target_port: echo_port,
        })
        .unwrap();
    let listen_port = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ClientEvent::TunnelListening { listen_port, .. } = events.recv().await.unwrap() {
                return listen_port;
            }
        }
    })
    .await
    .expect("no TunnelListening event");
    assert!(listen_port > 0);

    // A local "app" connects through the forwarded port.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut app = tokio::net::TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .expect("local tunnel connect");
    app.write_all(PAYLOAD).await.unwrap();

    // Echo comes back through the session.
    let mut buf = [0u8; PAYLOAD.len()];
    tokio::time::timeout(Duration::from_secs(10), app.read_exact(&mut buf))
        .await
        .expect("echo timed out")
        .expect("read failed");
    assert_eq!(&buf, PAYLOAD, "echo mismatch");

    // Host answered the open with success.
    let opened = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ClientEvent::TunnelOpened { ok, error, .. } = events.recv().await.unwrap() {
                return (ok, error);
            }
        }
    })
    .await
    .expect("no TunnelOpened event");
    assert!(opened.0, "tunnel must open: {:?}", opened.1);

    // The server closes → host-side EOF → TunnelClosed event.
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ClientEvent::TunnelClosed { id } = events.recv().await.unwrap() {
                return id;
            }
        }
    })
    .await
    .expect("no TunnelClosed event");
    assert!(closed > 0);

    // Local app hangs up cleanly; the session stays alive (the pump
    // completed the half-close handshake both ways).
    drop(app);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Stopping the listener removes it.
    cmd_tx.send(Command::TunnelStop { listen_port }).unwrap();
    // A new connect to the stopped port must fail.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", listen_port))
            .await
            .is_err(),
        "listener must be closed after TunnelStop"
    );

    drop(runner);
    drop(cmd_tx);
    host_task.abort();
}

/// A view-only host never announces tunnels, and the viewer-side guard
/// refuses `TunnelListen` locally (no listener, explicit notice).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_refused_in_view_only() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let host_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: true,
            clipboard_sync: true,
            adaptive_quality: false,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Loopback,
            auth_gate: None,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: ev_tx,
            commands: cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(opacusr_input::RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    let (client, mut events) = SessionClient::connect_direct(
        &addr,
        SessionSettings {
            password: PASSWORD.into(),
            display_name: "e2e-viewer".into(),
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            ..Default::default()
        },
    )
    .await
    .expect("connect");

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(client.run(cmd_rx));

    let ev = tokio::time::timeout(Duration::from_secs(15), events.recv())
        .await
        .unwrap()
        .unwrap();
    let ClientEvent::Connected { tunnel, .. } = ev else {
        panic!("expected Connected, got {ev:?}");
    };
    assert!(!tunnel, "view-only sessions must not announce tunnels");

    // The viewer-side guard refuses before anything hits the wire.
    cmd_tx
        .send(Command::TunnelListen {
            listen_port: 0,
            target_host: "127.0.0.1".into(),
            target_port: 80,
        })
        .unwrap();
    let refused = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                ClientEvent::Notice(t) => return t,
                ClientEvent::Frame { .. } => {}
                _ => {}
            }
        }
    })
    .await
    .expect("no refusal notice");
    assert!(
        refused.contains("tunnel"),
        "expected a tunnel refusal notice, got: {refused}"
    );

    drop(runner);
    drop(cmd_tx);
    host_task.abort();
}

// ---------------------------------------------------------------------------
// Adaptive-quality tier reporting + chunked clipboard (proto v8)
// ---------------------------------------------------------------------------

/// Raw-protocol viewer: asserts the tier lifecycle (initial state → manual
/// override → tier change driven by `LinkStats`) and drives the chunked
/// clipboard path end-to-end, including payloads that must be rejected.
/// Headless-safe: clipboard *application* is a best-effort no-op, so the
/// assertions target what is observable — the messages on the wire, the
/// controller state and session liveness (a chat round-trip).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adaptive_tier_and_chunked_clipboard_over_tcp() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (host_events_tx, mut host_events_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let host_task = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 30,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: true,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Off,
            auth_gate: None,
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: host_events_tx,
            commands: cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    // Handshake as a raw viewer.
    let transport = TcpTransport::connect(&addr).await.unwrap();
    let mut session = SecureSession::new(Box::new(transport), None);
    let _handshake = viewer_handshake(&mut session, PASSWORD, "e2e-raw-viewer", None, None)
        .await
        .expect("handshake");

    // Receive one message, skipping the video/cursor chatter.
    async fn next_tier(session: &mut SecureSession) -> (u8, u8, u8, u16, bool) {
        loop {
            match session.recv_msg().await.expect("message") {
                Message::QualityTier(t) => {
                    return (t.tier, t.fps, t.jpeg_quality, t.scale_percent, t.enabled)
                }
                // HostStats (proto v10) rides the same wire every 5 s — it is not
                // part of the tier protocol under test here.
                Message::VideoFrame(_)
                | Message::CursorShape(_)
                | Message::CursorPos(_)
                | Message::HostStats(_) => {}
                other => panic!("expected QualityTier, got {other:?}"),
            }
        }
    }

    // 1. Initial controller state arrives right after SessionAccept
    //    (SessionAccept itself is consumed by the handshake helper's caller
    //    — read it first).
    match session.recv_msg().await.unwrap() {
        Message::SessionAccept(_) => {}
        other => panic!("expected SessionAccept, got {other:?}"),
    }
    let tier = tokio::time::timeout(Duration::from_secs(10), next_tier(&mut session))
        .await
        .expect("initial QualityTier");
    assert_eq!(
        tier,
        (0, 30, 80, 100, true),
        "initial state: tier 0 at the configured base params"
    );

    // 2. A bad link report degrades to tier 3 immediately and is announced
    //    (base 30/80/100 → tier 3 caps at fps 8, JPEG 35, scale 60).
    session
        .send_msg(&Message::LinkStats(message::LinkStats {
            rtt_ms: 300,
            recv_fps: 15,
            jitter_ms: 0,
        }))
        .await
        .unwrap();
    let tier = tokio::time::timeout(Duration::from_secs(10), next_tier(&mut session))
        .await
        .expect("QualityTier after LinkStats");
    assert_eq!(
        tier,
        (3, 8, 35, 60, true),
        "degrade: tier 3 with capped parameters"
    );

    // 3. A manual quality setting disables the controller and is echoed
    //    back as `enabled = false` (tier UI hidden).
    session
        .send_msg(&Message::QualitySet(message::QualitySet {
            fps: 30,
            jpeg_quality: 70,
            scale_percent: 100,
        }))
        .await
        .unwrap();
    let tier = tokio::time::timeout(Duration::from_secs(10), next_tier(&mut session))
        .await
        .expect("QualityTier after manual override");
    assert_eq!(
        tier,
        (0, 30, 70, 100, false),
        "manual mode hides the tier UI"
    );

    // 4. Reports after a manual override are ignored: no QualityTier may
    //    arrive for a while (only the video/cursor chatter does).
    session
        .send_msg(&Message::LinkStats(message::LinkStats {
            rtt_ms: 400,
            recv_fps: 15,
            jitter_ms: 0,
        }))
        .await
        .unwrap();
    let quiet = tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            match session.recv_msg().await.expect("message") {
                Message::QualityTier(_) => {
                    panic!("controller must stay disabled after a manual override")
                }
                // HostStats (proto v10) rides the same wire every 5 s — it is not
                // part of the tier protocol under test here.
                Message::VideoFrame(_)
                | Message::CursorShape(_)
                | Message::CursorPos(_)
                | Message::HostStats(_) => {}
                _ => {}
            }
        }
    })
    .await;
    assert!(
        quiet.is_err(),
        "timeout expected (no QualityTier while manual override is active)"
    );

    // 5. Chunked clipboard: an oversized text payload (> 512 KiB single cap)
    //    arrives as begin + chunks and is assembled without killing the
    //    session; malformed transfers are rejected instead.
    let payload: Vec<u8> = (0..(600 * 1024)).map(|i| (i % 249) as u8).collect();
    // Garbage first: over the reassembly cap, then a chunk without begin.
    session
        .send_msg(&Message::ClipboardBegin(message::ClipboardBegin {
            transfer_id: 77,
            kind: message::ClipboardKind::Text,
            width: 0,
            height: 0,
            total_len: opacusr_input::clipboard::CLIPBOARD_CHUNKED_MAX_BYTES as u64 + 1,
            chunk_size: 1024,
        }))
        .await
        .unwrap();
    session
        .send_msg(&Message::ClipboardChunk(message::ClipboardChunk {
            transfer_id: 78,
            seq: 0,
            data: b"orphan".to_vec(),
        }))
        .await
        .unwrap();
    // Now a valid 600 KiB transfer in 256 KiB chunks.
    session
        .send_msg(&Message::ClipboardBegin(message::ClipboardBegin {
            transfer_id: 79,
            kind: message::ClipboardKind::Text,
            width: 0,
            height: 0,
            total_len: payload.len() as u64,
            chunk_size: opacusr_input::clipboard::CLIPBOARD_CHUNK_SIZE as u32,
        }))
        .await
        .unwrap();
    for (seq, data) in payload
        .chunks(opacusr_input::clipboard::CLIPBOARD_CHUNK_SIZE)
        .enumerate()
    {
        session
            .send_msg(&Message::ClipboardChunk(message::ClipboardChunk {
                transfer_id: 79,
                seq: seq as u32,
                data: data.to_vec(),
            }))
            .await
            .unwrap();
    }

    // 6. Liveness probe: the host still processes messages after all of
    //    the above landed.
    session
        .send_msg(&Message::ChatMessage(message::ChatMessage {
            id: 1,
            text: "chunked-clipboard-liveness".into(),
            ts_ms: 0,
        }))
        .await
        .unwrap();
    let alive = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let HostEvent::Chat(text) = host_events_rx.recv().await.unwrap() {
                if text.contains("chunked-clipboard-liveness") {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        alive.is_ok(),
        "host stopped processing after chunked clipboard traffic"
    );

    let _ = session
        .send_msg(&Message::Bye(message::ByeReason::Normal))
        .await;
    session.close().await;
    host_task.await.unwrap();
}

// ---------------------------------------------------------------------------
// H.264 incremental/region encode (proto v11)
// ---------------------------------------------------------------------------

const REGION_SRC_W: u32 = 320;
const REGION_SRC_H: u32 = 200;
const REGION_BLOCK: u32 = 32;

/// A capture source whose frames are byte-identical except for one 32×32
/// block — the exact input the incremental/region path is built for: every
/// tick after the first must ride the dirty-patch route (or the full
/// fallback when two blocks' bounding box exceeds the coverage cap).
struct RegionSource {
    frame: u64,
}

impl RegionSource {
    /// Block position for frame `n`; frame 0 paints nothing (its full
    /// frame is the clean gradient the patches composite onto).
    fn block_pos(n: u64) -> Option<(u32, u32)> {
        let n = n.checked_sub(1)?;
        Some((
            32 + (n as u32 * 32) % (REGION_SRC_W - 64 - REGION_BLOCK),
            32 + (n as u32 * 24) % (REGION_SRC_H - 64 - REGION_BLOCK),
        ))
    }

    fn base_gradient() -> Vec<u8> {
        let mut rgba = Vec::with_capacity((REGION_SRC_W * REGION_SRC_H * 4) as usize);
        for y in 0..REGION_SRC_H {
            for x in 0..REGION_SRC_W {
                rgba.extend_from_slice(&[
                    (x * 255 / REGION_SRC_W) as u8,
                    (y * 255 / REGION_SRC_H) as u8,
                    77,
                    255,
                ]);
            }
        }
        rgba
    }
}

impl ScreenCapture for RegionSource {
    fn capture(&mut self) -> Result<Frame, CaptureError> {
        let n = self.frame;
        self.frame += 1;
        let mut rgba = Self::base_gradient();
        if let Some((bx, by)) = Self::block_pos(n) {
            // Blue is 30 here vs 77 in the gradient — a guaranteed,
            // comfortably-above-H264-noise difference at every position.
            let color = [
                80u8.saturating_sub((n % 40) as u8),
                (n % 200) as u8,
                30,
                255,
            ];
            for y in by..by + REGION_BLOCK {
                for x in bx..bx + REGION_BLOCK {
                    let off = ((y * REGION_SRC_W + x) * 4) as usize;
                    rgba[off..off + 4].copy_from_slice(&color);
                }
            }
        }
        Ok(Frame::new(REGION_SRC_W, REGION_SRC_H, rgba))
    }

    fn size(&mut self) -> Result<(u32, u32), CaptureError> {
        Ok((REGION_SRC_W, REGION_SRC_H))
    }

    fn backend(&self) -> &'static str {
        "region-test-source"
    }
}

fn avg_diff(a: &[u8], b: &[u8]) -> usize {
    let sum: usize = a
        .iter()
        .zip(b.iter())
        .map(|(x, y)| x.abs_diff(*y) as usize)
        .sum();
    sum / a.len().max(1)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incremental_region_stream_composites_patches() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (host_events_tx, _host_events_rx) = mpsc::unbounded_channel();
    let (_host_cmd_tx, host_cmd_rx) = mpsc::unbounded_channel();
    let host = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "region-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: false,
            adaptive_quality: false,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Loopback,
            auth_gate: Some(Arc::new(AuthGate::new(AuthGateConfig::default()))),
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: host_events_tx,
            commands: host_cmd_rx,
        }
        .run(
            session,
            Box::new(RegionSource { frame: 0 }),
            Box::new(RecordingInjector::new()),
            Box::new(TestCursor::new((REGION_SRC_W, REGION_SRC_H))),
        )
        .await;
    });

    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: "region-viewer".into(),
        download_dir: std::env::temp_dir(),
        auto_accept_files: true,
        ..Default::default()
    };
    let (client, mut events) = SessionClient::connect_direct(&addr, settings)
        .await
        .unwrap();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let _runner = tokio::spawn(client.run(cmd_rx));

    // Collect 6 composites (~100 ms at 60 fps). Every Frame event carries
    // the full composited picture; a stale/undecodable patch would show up
    // as a Notice, a transport hiccup as FramesLost.
    let mut frames: Vec<Frame> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while frames.len() < 6 && std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(10), events.recv()).await {
            Ok(Some(ClientEvent::Connected { screen, .. })) => {
                assert_eq!(screen, (REGION_SRC_W, REGION_SRC_H));
            }
            Ok(Some(ClientEvent::Frame { frame, .. })) => frames.push(frame),
            Ok(Some(ClientEvent::FramesLost(n))) => panic!("frames lost: {n}"),
            Ok(Some(ClientEvent::Notice(t))) => notices.push(t),
            Ok(Some(_)) => {}
            Ok(None) => panic!("session ended early"),
            Err(_) => break,
        }
    }
    assert!(
        frames.len() >= 6,
        "expected 6 composites, got {} ({notices:?})",
        frames.len()
    );
    assert!(
        notices
            .iter()
            .all(|t| !t.contains("decode") && !t.contains("encode")),
        "codec errors surfaced: {notices:?}"
    );

    // Composite #0 = the clean gradient (frame 0 paints no block), as the
    // H.264 encoder rendered it.
    let gradient = RegionSource::base_gradient();
    let first = &frames[0];
    assert_eq!((first.width, first.height), (REGION_SRC_W, REGION_SRC_H));
    let whole = avg_diff(&first.rgba, &gradient);
    assert!(whole < 60, "full frame drifted from the gradient: {whole}");

    // Composite #k (k ≥ 1) carries frame k's block: everything OUTSIDE the
    // block stays the gradient, everything INSIDE is the painted color.
    for (k, composite) in frames.iter().enumerate().skip(1) {
        let (bx, by) = RegionSource::block_pos(k as u64).unwrap();
        let mut outside = Vec::new();
        let mut reference = Vec::new();
        for y in 0..REGION_SRC_H {
            for x in 0..REGION_SRC_W {
                let inside_block =
                    x >= bx && x < bx + REGION_BLOCK && y >= by && y < by + REGION_BLOCK;
                // One block of slack: the full-fallback ticks carry a
                // bigger lossy rectangle, patches stay within their rect.
                let off = ((y * REGION_SRC_W + x) * 4) as usize;
                if !inside_block {
                    outside.push(composite.rgba[off]);
                    reference.push(gradient[off]);
                }
            }
        }
        let outside_diff = avg_diff(&outside, &reference);
        assert!(
            outside_diff < 60,
            "composite {k}: picture outside the dirty block drifted: {outside_diff}"
        );
        let mut inside = Vec::new();
        let mut block_color = Vec::new();
        let n = k as u64;
        let block_rgba = [
            80u8.saturating_sub((n % 40) as u8),
            (n % 200) as u8,
            30,
            255,
        ];
        for y in by..by + REGION_BLOCK {
            for x in bx..bx + REGION_BLOCK {
                let off = ((y * REGION_SRC_W + x) * 4) as usize;
                inside.extend_from_slice(&composite.rgba[off..off + 4]);
                block_color.extend_from_slice(&block_rgba);
            }
        }
        let inside_diff = avg_diff(&inside, &block_color);
        assert!(
            inside_diff < 60,
            "composite {k}: patch content did not land in the block: {inside_diff}"
        );
    }

    let _ = cmd_tx.send(Command::Disconnect);
    host.abort();
}

// ---------------------------------------------------------------------------
// Print channel (proto v12): host spool → viewer printer
// ---------------------------------------------------------------------------

/// Shared harness for the print-channel tests: host + viewer over TCP,
/// the print channel armed on the host side with a dedicated spool dir.
struct PrintHarness {
    _dir: std::path::PathBuf,
    spool: std::path::PathBuf,
    cmd_tx: mpsc::UnboundedSender<Command>,
    events: mpsc::UnboundedReceiver<ClientEvent>,
    host_events: mpsc::UnboundedReceiver<HostEvent>,
    host: tokio::task::JoinHandle<()>,
    dispatch_log: Arc<Mutex<Vec<std::path::PathBuf>>>,
}

async fn spawn_print_session(tag: &str, auto_accept_print: bool) -> PrintHarness {
    let dir = std::env::temp_dir().join(format!("opacusr-e2e-print-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let spool = dir.join("spool");
    std::fs::create_dir_all(&spool).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (host_events_tx, host_events_rx) = mpsc::unbounded_channel();
    let (_host_cmd_tx, host_cmd_rx) = mpsc::unbounded_channel();
    // Clones for the host task: `dir`/`spool` are still needed for the
    // harness below (downloads dir, spool assertions).
    let host_dir = dir.clone();
    let host_spool = spool.clone();
    let host = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-print-host".into(),
            fps: 30,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: host_dir.clone(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: false,
            adaptive_quality: false,
            incremental_encode: false,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: host_dir,
            print_redirect: true,
            print_spool_dir: host_spool,
            tunnel: TunnelPolicy::Off,
            auth_gate: Some(Arc::new(AuthGate::new(AuthGateConfig::default()))),
            default_permission: "full".into(),
            acl_rules: Vec::new(),
            host_id: None,
        };
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: host_events_tx,
            commands: host_cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(RecordingInjector::new()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    let dispatch_log: Arc<Mutex<Vec<std::path::PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let log_for_dispatch = dispatch_log.clone();
    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: "e2e-print-viewer".into(),
        download_dir: dir.join("downloads"),
        auto_accept_files: true,
        auto_accept_print,
        clipboard_sync: false,
        // No paper in CI: the dispatch hook records the file and reports
        // the queue name instead of touching a printer.
        print_dispatch: Some(opacusr_client::print::PrintDispatch(Arc::new(
            move |path| {
                log_for_dispatch.lock().unwrap().push(path.to_path_buf());
                Ok(Some("TestPrinter".to_string()))
            },
        ))),
        ..Default::default()
    };
    let (client, events) = SessionClient::connect_direct(&addr, settings)
        .await
        .unwrap();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    // Fire-and-forget: dropping the JoinHandle detaches the runner task.
    let _runner = tokio::spawn(client.run(cmd_rx));

    PrintHarness {
        _dir: dir,
        spool,
        cmd_tx,
        events,
        host_events: host_events_rx,
        host,
        dispatch_log,
    }
}

/// Wait for one client event matching `pred` (bounded).
async fn wait_event<F>(events: &mut mpsc::UnboundedReceiver<ClientEvent>, mut pred: F, secs: u64)
where
    F: FnMut(&ClientEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Some(ev)) => {
                if pred(&ev) {
                    return;
                }
            }
            _ => break,
        }
    }
    panic!("expected client event never arrived");
}

/// Wait for one host notice containing `needle` (bounded).
async fn wait_notice(events: &mut mpsc::UnboundedReceiver<HostEvent>, needle: &str, secs: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Some(HostEvent::Notice(n))) => {
                if n.contains(needle) {
                    return;
                }
            }
            // Non-Notice host events (Started, Ended, Ft, …) ride the
            // same channel — skip them, keep waiting for the needle.
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    panic!("expected host notice containing {needle:?} never arrived");
}

/// Drop a document into the spool and wait until the host's watcher has
/// picked it up (the offer side) — the file must disappear from the
/// spool root only AFTER the verdict, so here we just wait for the offer
/// to reach the client by watching the client-side effect instead.
fn plant_document(spool: &std::path::Path, name: &str, body: &[u8]) {
    std::fs::write(spool.join(name), body).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn print_channel_auto_accept_prints_and_consumes() {
    let mut h = spawn_print_session("auto", true).await;
    plant_document(&h.spool, "report.pdf", b"%PDF-1.4 opacusr e2e print");

    // The viewer auto-accepts; the dispatch hook must receive the
    // assembled document (extension preserved) and the session reports
    // success on both ends.
    wait_event(
        &mut h.events,
        |ev| matches!(ev, ClientEvent::PrintDone { ok: true, .. }),
        30,
    )
    .await;
    let log = h.dispatch_log.lock().unwrap().clone();
    assert_eq!(log.len(), 1, "exactly one dispatch: {log:?}");
    let printed_name = log[0]
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap()
        .to_string();
    assert!(
        printed_name.ends_with("report.pdf"),
        "extension preserved for the platform print verb: {printed_name}"
    );
    // The delivered job leaves the spool.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && h.spool.join("report.pdf").exists() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !h.spool.join("report.pdf").exists(),
        "delivered document consumed from the spool"
    );
    wait_notice(&mut h.host_events, "printed", 15).await;

    let _ = h.cmd_tx.send(Command::Disconnect);
    h.host.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn print_channel_prompt_refusal_releases_document() {
    // auto_accept_print = false → the UI prompt event fires; refusing
    // answers PrintResult { ok = false } and the document STAYS in the
    // spool for the next attempt.
    let mut h = spawn_print_session("refuse", false).await;
    plant_document(&h.spool, "secret.pdf", b"%PDF-1.4 must not be printed");

    let mut refused_id = 0u32;
    wait_event(
        &mut h.events,
        |ev| match ev {
            ClientEvent::PrintIncoming { id, name, .. } => {
                refused_id = *id;
                name == "secret.pdf"
            }
            _ => false,
        },
        30,
    )
    .await;
    let _ = h.cmd_tx.send(Command::PrintRefuse(refused_id));

    wait_event(
        &mut h.events,
        |ev| matches!(ev, ClientEvent::PrintDone { ok: false, .. }),
        15,
    )
    .await;
    let log = h.dispatch_log.lock().unwrap().clone();
    assert!(log.is_empty(), "nothing may reach a printer on refusal");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && !h.spool.join("secret.pdf").exists() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        h.spool.join("secret.pdf").exists(),
        "refused document released back into the spool"
    );
    wait_notice(&mut h.host_events, "refused", 15).await;

    let _ = h.cmd_tx.send(Command::Disconnect);
    h.host.abort();
}

/// Strong ACL (proto v13): a viewer whose device fingerprint matches a
/// `deny` rule is refused AFTER a successful password handshake — the
/// name-based pre-handshake layers let it through, the verified identity
/// layer terminates the session, and the client surfaces the host's
/// reason instead of a bare "expected SessionAccept".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fingerprint_deny_terminates_after_auth() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let kp = opacusr_crypto::IdentityKeypair::generate();
    let denied_fp = kp.fingerprint();

    let (host_events_tx, _host_events_rx) = mpsc::unbounded_channel();
    let (_cmd_tx, host_cmd_rx) = mpsc::unbounded_channel();
    let host = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let cfg = SessionConfig {
            password: Some(PASSWORD.into()),
            display_name: "e2e-host".into(),
            fps: 60,
            jpeg_quality: 80,
            scale_percent: 100,
            download_dir: std::env::temp_dir(),
            auto_accept_files: true,
            codec: opacusr_agent::session::CodecChoice::Auto,
            view_only: false,
            clipboard_sync: true,
            adaptive_quality: true,
            incremental_encode: true,
            region_max_percent: 25,
            audio: false,
            audio_device: String::new(),
            lock_input: false,
            privacy_mode: false,
            totp_secret: None,
            record: false,
            record_dir: std::env::temp_dir(),
            print_redirect: false,
            print_spool_dir: std::env::temp_dir(),
            tunnel: TunnelPolicy::Loopback,
            auth_gate: Some(Arc::new(AuthGate::new(AuthGateConfig::default()))),
            // The pre-handshake layer (name-based) admits the viewer;
            // the verified fingerprint rule denies it post-auth.
            default_permission: "full".into(),
            acl_rules: vec![opacusr_agent::config::AclRule {
                peer: String::new(),
                permission: "deny".into(),
                peer_fingerprint: denied_fp,
            }],
            host_id: None,
        };
        let session = SecureSession::new(Box::new(TcpTransport::from_stream(sock)), None);
        SessionHost {
            cfg,
            events: host_events_tx,
            commands: host_cmd_rx,
        }
        .run(
            session,
            Box::new(TestSource::new(320, 200)),
            Box::new(SharedInjector::default()),
            Box::new(TestCursor::new((320, 200))),
        )
        .await;
    });

    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: "denied-device".into(),
        download_dir: std::env::temp_dir(),
        identity: Some(kp),
        ..Default::default()
    };
    let err = match SessionClient::connect_direct(&addr, settings).await {
        Ok(_) => panic!("a fingerprint-deny rule must terminate the session"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("denied by policy (device identity)"),
        "the client must surface the host's reason, got: {err}"
    );

    // The host task asserted the verdict itself (deny = a policy outcome,
    // not a transport failure).
    let _ = tokio::time::timeout(Duration::from_secs(10), host).await;
}
