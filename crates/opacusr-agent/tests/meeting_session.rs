//! Full-stack meeting-code session test (zero-infra networking Phase
//! 4): viewer client ↔ host agent with NO signaling server at all — the
//! offer/answer SDPs travel through the meeting-code envelope "by
//! hand" (here: through channel pairs the test controls, exactly where
//! the operator's messenger would be). Guards the whole Phase 4
//! pipeline: the paste envelope on both sides, the host's long wait for
//! the hand-carried answer, and the standard password handshake over
//! the resulting WebRTC transport.

use std::time::Duration;

use tokio::sync::mpsc;

use opacusr_agent::config::AgentConfig;
use opacusr_agent::service::run_meeting;
use opacusr_client::session::{ClientEvent, Command, SessionClient, SessionSettings};
use opacusr_transport::webrtc::WebRtcConfig;

const PASSWORD: &str = "e2e-meeting-password";

#[tokio::test]
async fn full_session_over_meeting_codes() {
    // ICE/DTLS diagnostics surface on stderr (the agent binary
    // initializes tracing in main(); tests must do it themselves).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("debug,webrtc=debug"))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    // Isolated config dir: the session writes host state (lockout,
    // print spool dir) and must not touch the developer's or CI
    // runner's real data. Each tests/*.rs file is its own binary, so
    // the env var does not race the other e2e suites.
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("OPACUSR_CONFIG_DIR", tmp.path());

    // Viewer, phase 1: build the offer code (peer connection + channels
    // + ICE gathering inside `create_meeting_offer`). Host candidates
    // only — both peers are this machine, and CI runners may have no
    // outbound UDP for STUN.
    let settings = SessionSettings {
        password: PASSWORD.into(),
        display_name: "e2e-viewer".into(),
        webrtc: WebRtcConfig::default(),
        ..Default::default()
    };
    let offer = tokio::time::timeout(
        Duration::from_secs(30),
        SessionClient::create_meeting_offer(&settings),
    )
    .await
    .expect("offer creation timed out")
    .expect("offer creation failed");

    // Host side: `run_meeting` accepts the pasted offer code and hands
    // the answer code back on `answer_tx` — the operator's messenger in
    // real life, a channel here. The meeting host needs no signaling
    // config at all (the demo capture keeps the test deterministic).
    let cfg = AgentConfig {
        name: "e2e-meeting-host".into(),
        password: Some(PASSWORD.into()),
        mdns_advertise: false,
        beacon_advertise: false,
        ..Default::default()
    };
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let (answer_tx, mut answer_rx) = mpsc::unbounded_channel::<String>();
    let offer_code = offer.code().to_string();
    let host =
        tokio::spawn(async move { run_meeting(cfg, true, &offer_code, answer_tx, ev_tx).await });

    // The answer code — "carried back" to the viewer. On the wire it
    // must be the real envelope: the same base64 the GUI panel would
    // paste.
    let answer = tokio::time::timeout(Duration::from_secs(30), answer_rx.recv())
        .await
        .expect("host answer timed out")
        .expect("host dropped the answer channel");
    assert!(answer.starts_with("T1BDUg"), "answer envelope: {answer}");

    // Viewer, phase 2: apply the answer and run the password handshake.
    let (client, mut events) =
        tokio::time::timeout(Duration::from_secs(40), offer.complete(&answer, settings))
            .await
            .expect("meeting connect timed out")
            .expect("meeting connect failed");

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    tokio::spawn(client.run(cmd_rx));

    // Connected (with the transport snapshot) → first frame → prove
    // the media channel really works over the meeting-code session.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let (mut connected, mut got_frame) = (false, false);
    loop {
        if connected && got_frame {
            break;
        }
        let ev = tokio::time::timeout_at(deadline, events.recv()).await;
        match ev {
            Ok(Some(ClientEvent::Connected { transport, .. })) => {
                connected = true;
                assert!(
                    transport.starts_with("webrtc("),
                    "meeting transport snapshot: {transport}"
                );
            }
            Ok(Some(ClientEvent::Frame { .. })) => got_frame = true,
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed (connected={connected})"),
            Err(_) => {
                panic!(
                    "timeout waiting over meeting codes (connected={connected}, frame={got_frame})"
                )
            }
        }
    }

    // Clean shutdown from the viewer side; `run_meeting` must observe
    // SessionEnded and return cleanly (the CLI process exits then).
    let _ = cmd_tx.send(Command::Disconnect);
    match tokio::time::timeout(Duration::from_secs(30), host).await {
        Ok(Ok(Ok(()))) => {}
        other => panic!("run_meeting did not end cleanly: {other:?}"),
    }
    // Sanity: the host pipeline reported the session lifecycle.
    // (Notices are best-effort; SessionEnded is the one contract.)
    let mut saw_session_end = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if matches!(ev, opacusr_agent::service::AgentEvent::SessionEnded { .. }) {
            saw_session_end = true;
        }
    }
    assert!(saw_session_end, "host never reported SessionEnded");
}
