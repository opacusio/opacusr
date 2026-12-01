//! WebRTC transport (webrtc-rs): two SCTP data channels ("control",
//! "media") inside one DTLS-protected peer connection.
//!
//! The viewer (offerer) creates both channels and ships the offer; the host
//! (answerer) captures the incoming channels via `on_data_channel`.
//! Signaling is non-trickle: each side waits for ICE gathering to complete
//! and ships the full SDP through the OpacusR signaling server. Trickle ICE
//! is on the roadmap (see docs/roadmap.md).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::mpsc;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice::candidate::CandidateType;
use webrtc::ice_transport::ice_gathering_state::RTCIceGatheringState;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::stats::{ICECandidateStats, StatsReportType};

use opacusr_proto::Channel;

use crate::chunk::{Chunker, Reassembler};
use crate::{Result, Transport, TransportError};

// Types downstream crates hold between connection phases. The meeting
// code flow (zero-infra Phase 4) keeps the viewer's offer-side peer
// connection + channels alive while the answer code travels by hand —
// opacusr-client stores them without a direct webrtc dependency.
pub use webrtc::data_channel::RTCDataChannel;
pub use webrtc::peer_connection::RTCPeerConnection;

/// One STUN/TURN server entry.
#[derive(Debug, Clone, Default)]
pub struct IceServerConfig {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

impl IceServerConfig {
    pub fn stun(urls: &[&str]) -> Self {
        Self {
            urls: urls.iter().map(|s| s.to_string()).collect(),
            username: None,
            credential: None,
        }
    }

    pub fn turn(urls: &[&str], username: &str, credential: &str) -> Self {
        Self {
            urls: urls.iter().map(|s| s.to_string()).collect(),
            username: Some(username.to_string()),
            credential: Some(credential.to_string()),
        }
    }
}

/// WebRTC endpoint configuration.
#[derive(Debug, Clone, Default)]
pub struct WebRtcConfig {
    pub ice_servers: Vec<IceServerConfig>,
}

/// Which ICE path actually carries the session — derived from the
/// candidate types of the NOMINATED pair (the one packets flow on):
/// both sides local/reflexive (host, srflx, prflx) = direct P2P
/// (hole-punched, STUN-assisted), any side relay = TURN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IcePath {
    /// Stats said nothing (pair or candidate types missing) — shown as
    /// plain «WebRTC» rather than a wrong claim.
    #[default]
    Unknown,
    /// Direct peer-to-peer UDP (host/STUN candidates on both sides).
    P2p,
    /// At least one side rides a TURN relay (symmetric NAT, UDP
    /// blocked) — the L2 rung of the zero-infra ladder.
    Turn,
}

/// Pure classifier over (local id, remote id) of every nominated pair
/// plus the id → candidate-type map: `Turn` wins if ANY nominated pair
/// relays (there is exactly one in practice; honesty first).
fn classify_ice_path<'a>(
    nominated_pairs: impl Iterator<Item = &'a (String, String)>,
    candidate_types: &HashMap<String, CandidateType>,
) -> IcePath {
    let mut result = IcePath::Unknown;
    for (local_id, remote_id) in nominated_pairs {
        let local_relay = candidate_types.get(local_id) == Some(&CandidateType::Relay);
        let remote_relay = candidate_types.get(remote_id) == Some(&CandidateType::Relay);
        if local_relay || remote_relay {
            return IcePath::Turn;
        }
        // Both types known and neither relays → direct P2P; a pair with
        // unknown types keeps the verdict Unknown unless a later pair
        // proves otherwise.
        if candidate_types.contains_key(local_id) && candidate_types.contains_key(remote_id) {
            result = IcePath::P2p;
        }
    }
    result
}

/// One-shot snapshot right after the connection came up. `describe()`
/// is sync while `get_stats()` is async, so the answer to «which path
/// won» is captured here and carried by the transport (mid-session ICE
/// restarts keep the original label — the UI shows how the session was
/// established, not a live meter).
async fn detect_ice_path(pc: &Arc<RTCPeerConnection>) -> IcePath {
    let report = pc.get_stats().await;
    let mut nominated: Vec<(String, String)> = Vec::new();
    let mut candidate_types: HashMap<String, CandidateType> = HashMap::new();
    for entry in report.reports.values() {
        match entry {
            StatsReportType::CandidatePair(p) => {
                if p.nominated {
                    nominated.push((p.local_candidate_id.clone(), p.remote_candidate_id.clone()));
                }
            }
            StatsReportType::LocalCandidate(ICECandidateStats {
                candidate_type, id, ..
            })
            | StatsReportType::RemoteCandidate(ICECandidateStats {
                candidate_type, id, ..
            }) => {
                candidate_types.insert(id.clone(), *candidate_type);
            }
            _ => {}
        }
    }
    classify_ice_path(nominated.iter(), &candidate_types)
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const GATHER_TIMEOUT: Duration = Duration::from_secs(5);
const CHANNELS_TIMEOUT: Duration = Duration::from_secs(5);

/// Create a peer connection with the given ICE configuration.
pub async fn new_peer_connection(cfg: &WebRtcConfig) -> Result<Arc<RTCPeerConnection>> {
    crate::ensure_rustls_crypto_provider();
    let api = APIBuilder::new().build();
    let rtc = RTCConfiguration {
        ice_servers: cfg
            .ice_servers
            .iter()
            .map(|s| RTCIceServer {
                urls: s.urls.clone(),
                username: s.username.clone().unwrap_or_default(),
                credential: s.credential.clone().unwrap_or_default(),
            })
            .collect(),
        ..Default::default()
    };
    let pc = api
        .new_peer_connection(rtc)
        .await
        .map_err(|e| TransportError::WebRtc(format!("new peer connection: {e}")))?;
    Ok(Arc::new(pc))
}

/// Offerer: create the two channels ("control", "media") with default
/// (reliable, ordered) options.
pub async fn create_channels(
    pc: &Arc<RTCPeerConnection>,
) -> Result<(Arc<RTCDataChannel>, Arc<RTCDataChannel>)> {
    let control = pc
        .create_data_channel("control", None)
        .await
        .map_err(|e| TransportError::WebRtc(format!("control channel: {e}")))?;
    let media = pc
        .create_data_channel("media", None)
        .await
        .map_err(|e| TransportError::WebRtc(format!("media channel: {e}")))?;
    Ok((control, media))
}

/// Offerer: create the offer and wait for ICE gathering, return the full
/// SDP (JSON-serialized `RTCSessionDescription`).
pub async fn make_offer(pc: &Arc<RTCPeerConnection>) -> Result<String> {
    let offer = pc
        .create_offer(None)
        .await
        .map_err(|e| TransportError::WebRtc(format!("create offer: {e}")))?;
    pc.set_local_description(offer)
        .await
        .map_err(|e| TransportError::WebRtc(format!("set local desc: {e}")))?;
    wait_gathered(pc).await;
    let desc = pc
        .local_description()
        .await
        .ok_or_else(|| TransportError::WebRtc("local description missing".into()))?;
    serde_json::to_string(&desc).map_err(|e| TransportError::WebRtc(format!("encode offer: {e}")))
}

/// Offerer: consume the remote answer.
pub async fn accept_answer(pc: &Arc<RTCPeerConnection>, answer_json: &str) -> Result<()> {
    let answer: RTCSessionDescription = serde_json::from_str(answer_json)
        .map_err(|e| TransportError::WebRtc(format!("decode answer: {e}")))?;
    pc.set_remote_description(answer)
        .await
        .map_err(|e| TransportError::WebRtc(format!("set remote desc: {e}")))?;
    Ok(())
}

fn attach_channel_pump(dc: &Arc<RTCDataChannel>, tx: mpsc::Sender<Vec<u8>>) {
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(msg.data.to_vec()).await;
        })
    }));
}

async fn wait_gathered(pc: &Arc<RTCPeerConnection>) {
    let deadline = Instant::now() + GATHER_TIMEOUT;
    while pc.ice_gathering_state() != RTCIceGatheringState::Complete {
        if Instant::now() >= deadline {
            tracing::warn!(target: "opacusr", "ICE gathering did not complete in time, continuing");
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the peer connection is fully established (or failed).
pub async fn wait_connected(pc: &Arc<RTCPeerConnection>) -> Result<()> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        match pc.connection_state() {
            RTCPeerConnectionState::Connected => return Ok(()),
            RTCPeerConnectionState::Failed
            | RTCPeerConnectionState::Closed
            | RTCPeerConnectionState::Disconnected => {
                return Err(TransportError::WebRtc(format!(
                    "peer connection state: {:?}",
                    pc.connection_state()
                )));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(TransportError::Timeout);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until every given data channel reports `open` (the SCTP
/// association is up for it). `connection_state == Connected` covers
/// ICE+DTLS only — SCTP comes up AFTER DTLS, so on a slow answerer
/// (a phone host is the user-reported case: «к телефону не
/// подключается … DataChannel is not opened») the offerer could return
/// from [`WebRtcTransport::from_offerer`] while its channels were still
/// `connecting`, and the very first handshake send died on the
/// not-yet-open channel. Waiting here makes the handshake deterministic
/// and lets the connect ladder fall back to the TCP relay on a real
/// failure instead of a confusing send error.
async fn wait_channels_open(chans: &[Arc<RTCDataChannel>]) -> Result<()> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if chans
            .iter()
            .all(|dc| dc.ready_state() == RTCDataChannelState::Open)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            let states: Vec<&str> = chans
                .iter()
                .map(|dc| match dc.ready_state() {
                    RTCDataChannelState::Connecting => "connecting",
                    RTCDataChannelState::Open => "open",
                    RTCDataChannelState::Closing => "closing",
                    RTCDataChannelState::Closed => "closed",
                    _ => "unknown",
                })
                .collect();
            return Err(TransportError::WebRtc(format!(
                "data channels did not open in time ({})",
                states.join(", ")
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Answerer state machine: attach channel capture *before* applying the
/// remote offer (required by the WebRTC API), then finish the handshake.
pub struct AnswerPending {
    pc: Arc<RTCPeerConnection>,
    incoming: mpsc::Receiver<(String, Arc<RTCDataChannel>)>,
    control: Option<(Arc<RTCDataChannel>, mpsc::Receiver<Vec<u8>>)>,
    media: Option<(Arc<RTCDataChannel>, mpsc::Receiver<Vec<u8>>)>,
}

impl AnswerPending {
    pub fn new(pc: Arc<RTCPeerConnection>) -> Self {
        let (tx, rx) = mpsc::channel::<(String, Arc<RTCDataChannel>)>(4);
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let tx = tx.clone();
            Box::pin(async move {
                let _ = tx.send((dc.label().to_string(), dc)).await;
            })
        }));
        Self {
            pc,
            incoming: rx,
            control: None,
            media: None,
        }
    }

    /// Apply the remote offer and produce the gathered answer SDP.
    pub async fn accept_offer(&mut self, offer_json: &str) -> Result<String> {
        let offer: RTCSessionDescription = serde_json::from_str(offer_json)
            .map_err(|e| TransportError::WebRtc(format!("decode offer: {e}")))?;
        self.pc
            .set_remote_description(offer)
            .await
            .map_err(|e| TransportError::WebRtc(format!("set remote desc: {e}")))?;

        let answer = self
            .pc
            .create_answer(None)
            .await
            .map_err(|e| TransportError::WebRtc(format!("create answer: {e}")))?;
        self.pc
            .set_local_description(answer)
            .await
            .map_err(|e| TransportError::WebRtc(format!("set local desc: {e}")))?;
        wait_gathered(&self.pc).await;

        // NOTE: the remote-created data channels are announced only after
        // DTLS/SCTP come up — that happens once the offerer applies our
        // answer, so channel collection happens in [`Self::finish`], not
        // here.

        let desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| TransportError::WebRtc("local description missing".into()))?;
        serde_json::to_string(&desc)
            .map_err(|e| TransportError::WebRtc(format!("encode answer: {e}")))
    }

    /// Collect the incoming data channels, wait for the connection to
    /// establish, and return the ready transport.
    pub async fn finish(self) -> Result<WebRtcTransport> {
        self.finish_within(CHANNELS_TIMEOUT).await
    }

    /// [`Self::finish`] with a caller-chosen deadline for the channel-
    /// collection phase. Meeting codes (zero-infra Phase 4) NEED this:
    /// the host calls it IMMEDIATELY after [`Self::accept_offer`] — the
    /// data-channel announcement pumps must attach no matter how late
    /// the hand-carried answer reaches the viewer. Polling for the
    /// connection first and calling [`Self::finish`] afterwards would
    /// attach the pumps minutes late — the offerer sends its first
    /// handshake frame the moment ITS side comes up, and a frame that
    /// lands before the pumps is silently dropped (the data-channel
    /// message callbacks replay nothing).
    pub async fn finish_within(mut self, channels: Duration) -> Result<WebRtcTransport> {
        let deadline = Instant::now() + channels;
        while self.control.is_none() || self.media.is_none() {
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Err(TransportError::WebRtc(
                    "data channels not announced in time".into(),
                ));
            }
            match tokio::time::timeout(timeout, self.incoming.recv()).await {
                Ok(Some((label, dc))) => match label.as_str() {
                    "control" => {
                        let (tx, rx) = mpsc::channel(64);
                        attach_channel_pump(&dc, tx);
                        self.control = Some((dc, rx));
                    }
                    "media" => {
                        let (tx, rx) = mpsc::channel(256);
                        attach_channel_pump(&dc, tx);
                        self.media = Some((dc, rx));
                    }
                    other => tracing::debug!(target: "opacusr", "ignoring data channel {other:?}"),
                },
                Ok(None) => return Err(TransportError::Closed),
                Err(_) => return Err(TransportError::Timeout),
            }
        }

        let (control, rx_ctl) = self.control.take().expect("channels collected above");
        let (media, rx_media) = self.media.take().expect("channels collected above");
        wait_connected(&self.pc).await?;
        let ice = detect_ice_path(&self.pc).await;
        Ok(WebRtcTransport {
            pc: self.pc,
            control,
            media,
            rx_ctl,
            rx_media,
            ice,
            ctl_re: Reassembler::new(),
            med_re: Reassembler::new(),
        })
    }
}

/// [`Transport`] implementation over the two data channels.
pub struct WebRtcTransport {
    pc: Arc<RTCPeerConnection>,
    control: Arc<RTCDataChannel>,
    media: Arc<RTCDataChannel>,
    rx_ctl: mpsc::Receiver<Vec<u8>>,
    rx_media: mpsc::Receiver<Vec<u8>>,
    /// The ICE path (P2P vs TURN) snapshotted when the connection came
    /// up — rendered by [`Transport::describe`].
    ice: IcePath,
    ctl_re: Reassembler,
    med_re: Reassembler,
}

impl WebRtcTransport {
    /// Finalize the offerer side: attach pumps and await the handshake.
    pub async fn from_offerer(
        pc: Arc<RTCPeerConnection>,
        control: Arc<RTCDataChannel>,
        media: Arc<RTCDataChannel>,
    ) -> Result<Self> {
        let (tx_ctl, rx_ctl) = mpsc::channel(64);
        let (tx_med, rx_media) = mpsc::channel(256);
        attach_channel_pump(&control, tx_ctl);
        attach_channel_pump(&media, tx_med);
        wait_connected(&pc).await?;
        // ICE done ≠ SCTP done: the first handshake send must not race
        // the channels opening (see `wait_channels_open`).
        wait_channels_open(&[control.clone(), media.clone()]).await?;
        let ice = detect_ice_path(&pc).await;
        Ok(Self {
            pc,
            control,
            media,
            rx_ctl,
            rx_media,
            ice,
            ctl_re: Reassembler::new(),
            med_re: Reassembler::new(),
        })
    }
}

#[async_trait]
impl Transport for WebRtcTransport {
    async fn send(&mut self, channel: Channel, payload: &[u8]) -> Result<()> {
        let dc = match channel {
            Channel::Control => &self.control,
            Channel::Media => &self.media,
        };
        for part in Chunker::split(payload) {
            dc.send(&Bytes::from(part))
                .await
                .map_err(|e| TransportError::WebRtc(format!("data channel send: {e}")))?;
        }
        Ok(())
    }

    async fn recv(&mut self) -> Result<(Channel, Vec<u8>)> {
        loop {
            tokio::select! {
                msg = self.rx_ctl.recv() => {
                    let msg = msg.ok_or(TransportError::Closed)?;
                    if let Some(payload) = self.ctl_re.feed(&msg)? {
                        return Ok((Channel::Control, payload));
                    }
                    // Incomplete chunk stream — keep reading (channels are
                    // ordered, so reassembly terminates).
                }
                msg = self.rx_media.recv() => {
                    let msg = msg.ok_or(TransportError::Closed)?;
                    if let Some(payload) = self.med_re.feed(&msg)? {
                        return Ok((Channel::Media, payload));
                    }
                }
                // Death guard. When the peer connection dies the
                // data-channel message callbacks keep the rx senders
                // alive, so rx.recv() alone would block forever and the
                // session froze with no error (a «замерзший экран» with
                // no way out). Every 2 s without traffic the state is
                // checked; an active stream simply never hits this arm.
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    match self.pc.connection_state() {
                        RTCPeerConnectionState::Connected
                        | RTCPeerConnectionState::Connecting => {}
                        other => {
                            return Err(TransportError::WebRtc(format!(
                                "peer connection died: {other:?}"
                            )));
                        }
                    }
                }
            }
        }
    }

    fn wire_confidential(&self) -> bool {
        true
    }

    fn describe(&self) -> String {
        match self.ice {
            IcePath::P2p => "webrtc(dtls,p2p)".into(),
            IcePath::Turn => "webrtc(dtls,turn)".into(),
            IcePath::Unknown => "webrtc(dtls)".into(),
        }
    }

    async fn close(&mut self) {
        let _ = self.pc.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(pairs: &[(&str, CandidateType)]) -> HashMap<String, CandidateType> {
        pairs
            .iter()
            .map(|(id, t)| ((*id).to_string(), *t))
            .collect()
    }

    #[test]
    fn loopback_pair_is_p2p() {
        // The e2e webrtc test rides loopback host candidates — the exact
        // shape the CI leg produces.
        let cand = types(&[("l1", CandidateType::Host), ("r1", CandidateType::Host)]);
        let pair = [("l1".to_string(), "r1".to_string())];
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::P2p);
    }

    #[test]
    fn relay_candidate_on_either_side_is_turn() {
        let cand = types(&[("l", CandidateType::Relay), ("r", CandidateType::Host)]);
        let pair = [("l".to_string(), "r".to_string())];
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::Turn);

        let cand = types(&[("l", CandidateType::Host), ("r", CandidateType::Relay)]);
        let pair = [("l".to_string(), "r".to_string())];
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::Turn);
    }

    #[test]
    fn reflexive_and_peer_reflexive_are_still_p2p() {
        // srflx = STUN-assisted hole punching (L1), prflx = discovered
        // during connectivity checks — neither relays traffic.
        let cand = types(&[
            ("l", CandidateType::ServerReflexive),
            ("r", CandidateType::PeerReflexive),
        ]);
        let pair = [("l".to_string(), "r".to_string())];
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::P2p);
    }

    #[test]
    fn unknown_candidates_stay_unknown() {
        let cand = types(&[]);
        let pair = [("l".to_string(), "r".to_string())];
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::Unknown);
        // One side known + not relaying is not enough to claim P2P.
        let cand = types(&[("l", CandidateType::Host)]);
        assert_eq!(classify_ice_path(pair.iter(), &cand), IcePath::Unknown);
        // No nominated pair at all (connection not checked yet).
        let cand = types(&[("l", CandidateType::Host)]);
        assert_eq!(
            classify_ice_path(std::iter::empty(), &cand),
            IcePath::Unknown
        );
    }

    #[test]
    fn turn_wins_over_p2p_across_pairs() {
        // Exactly one pair wins per stream, but if the report ever lists
        // several nominated pairs, a relayed one must not be hidden
        // behind an earlier direct one.
        let cand = types(&[
            ("l1", CandidateType::Host),
            ("r1", CandidateType::Host),
            ("l2", CandidateType::Relay),
            ("r2", CandidateType::Host),
        ]);
        let pairs = [
            ("l1".to_string(), "r1".to_string()),
            ("l2".to_string(), "r2".to_string()),
        ];
        assert_eq!(classify_ice_path(pairs.iter(), &cand), IcePath::Turn);
    }
}
