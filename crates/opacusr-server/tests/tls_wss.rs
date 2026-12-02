//! TLS termination over a real [`serve`] loopback: a self-signed
//! certificate, a `wss://` upgrade on `/signal`, a full Register →
//! Welcome roundtrip — and proof that plain HTTP against the TLS port
//! gets no response (the handshake must reject it, not half-serve).

use std::sync::Arc;

use opacusr_proto::signal::{Register, SignalMessage};
use opacusr_proto::Platform;
use opacusr_server::tls::{TlsHandle, TlsListener};
use opacusr_server::AppState;

fn self_signed_for_127_0_0_1(
    dir: &std::path::Path,
) -> (TlsHandle, rustls::pki_types::CertificateDer<'static>) {
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
        .expect("self-signed cert");
    let cert_pem = cert.cert.pem();
    let key_pem = cert.key_pair.serialize_pem();
    let cp = dir.join("cert.pem");
    let kp = dir.join("key.pem");
    std::fs::write(&cp, &cert_pem).unwrap();
    std::fs::write(&kp, &key_pem).unwrap();
    (
        TlsHandle::from_pem_files(&cp, &kp).expect("valid pair"),
        cert.cert.der().clone(),
    )
}

#[tokio::test]
async fn serve_tls_upgrades_wss_and_roundtrips_register() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, cert_der) = self_signed_for_127_0_0_1(dir.path());

    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = http.local_addr().unwrap();
    let tls_listener = TlsListener::new(http, handle);
    let task = tokio::spawn(async move {
        opacusr_server::serve_tls(relay, Arc::new(AppState::new(0)), tls_listener)
            .await
            .unwrap();
    });

    // Trust exactly this self-signed certificate: rustls client config
    // with our cert as the only root.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der).expect("root add");
    let client_cfg = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    let connector = tokio_tungstenite::Connector::Rustls(client_cfg);

    let url = format!("wss://{addr}/signal");
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let request = url.clone().into_client_request().expect("wss request");
    let (mut ws, _resp) =
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
            .await
            .expect("wss handshake against the TLS listener");

    let reg = SignalMessage::Register(Register {
        platform: Platform::Linux,
        display_name: "tls-test".into(),
        is_agent: false,
        unattended: false,
        requested_id: None,
        key_fp: None,
    });
    let bytes = opacusr_proto::framing::encode_signal(&reg).expect("encode");
    use futures::SinkExt;
    ws.send(tokio_tungstenite::tungstenite::Message::Binary(
        bytes.into(),
    ))
    .await
    .expect("send register");

    use futures::StreamExt;
    let mut ws = ws;
    let mut welcome = None;
    while let Some(frame) = ws.next().await {
        if let tokio_tungstenite::tungstenite::Message::Binary(b) = frame.expect("frame") {
            match opacusr_proto::framing::decode_signal(&b) {
                Ok(SignalMessage::Welcome(w)) => {
                    welcome = Some(w);
                    break;
                }
                Ok(_) => continue,
                Err(e) => panic!("bad frame from TLS server: {e}"),
            }
        }
    }
    let welcome = welcome.expect("Welcome over wss");
    assert!(welcome.id > 0, "minted a peer id over TLS");
    assert!(!welcome.server_version.is_empty());

    // Plain HTTP against the TLS port: the rustls handshake rejects it,
    // so the socket closes without serving any HTTP response.
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    sock.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let n = sock.read_to_end(&mut buf).await.unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        !text.contains("HTTP/1.1"),
        "plain HTTP must not be served on the TLS port, got: {text}"
    );

    task.abort();
}
