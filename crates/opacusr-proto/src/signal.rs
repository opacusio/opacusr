//! Signaling messages exchanged with an OpacusR server over WebSocket
//! (binary frames, bincode-encoded [`SignalMessage`]).
//!
//! The server never inspects SDP blobs — it routes opaque payloads between
//! registered peers and keeps a registry of public peer ids.

use serde::{Deserialize, Serialize};

use crate::{PeerId, Platform};

/// Client → server: register under a fresh public id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Register {
    pub platform: Platform,
    pub display_name: String,
    /// `true` = host agent (accepts sessions), `false` = viewer.
    pub is_agent: bool,
    /// `true` = host answers session requests without human consent
    /// (unattended password set).
    pub unattended: bool,
    /// Client's wish for a STABLE id. Historically every registration
    /// minted a random id, so a saved contact broke after every agent
    /// restart/reconnect («peer … is offline» forever). Now: the first
    /// registration requests an id derived from the machine key, the
    /// server keeps fp → id and re-issues the SAME id to the SAME
    /// fingerprint forever. `None` (old clients / viewers) → random.
    #[serde(default)]
    pub requested_id: Option<PeerId>,
    /// Hex fingerprint of the client's persistent machine key. The
    /// server re-issues the same id to the same fingerprint (even
    /// across its own restart, via the client's `requested_id`) and
    /// refuses a takeover of a busy id by a DIFFERENT fingerprint.
    #[serde(default)]
    pub key_fp: Option<String>,
}

/// Server → client: registration result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    pub id: PeerId,
    pub server_version: String,
    /// Recommended heartbeat interval in seconds.
    pub heartbeat_secs: u16,
}

/// Viewer → server: ask peer `peer` for a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSession {
    pub peer: PeerId,
    pub display_name: String,
}

/// Server → host: somebody wants a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionIncoming {
    pub from: PeerId,
    pub display_name: String,
    pub platform: Platform,
}

/// Server → viewer: the request could not even reach the host.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionFailed {
    pub peer: PeerId,
    pub reason: String,
}

/// Opaque payload routed between two peers (server does not interpret it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PeerPayload {
    /// Host agrees to the session.
    Accept,
    /// Host declines.
    Reject { reason: String },
    /// WebRTC offer (non-trickle: gathered SDP).
    SdpOffer { sdp: String },
    /// WebRTC answer (non-trickle: gathered SDP).
    SdpAnswer { sdp: String },
    /// Switch to the TCP relay fallback: the sender allocated a ticket and
    /// is about to connect to `host:port` with role=Host; the receiver
    /// must connect with the same ticket and role=Viewer.
    ///
    /// The zero ticket (`[0; 16]`, port 0) is the «please allocate»
    /// request: the host answers with its own `RelayAlloc` → `RelayTicket`
    /// ticket echoed back in a fresh `RelayUse` (multi-node: the ticket
    /// only exists on the node that minted it, so the receiving side
    /// needs the minting node's address, not its own).
    RelayUse {
        ticket: [u8; 16],
        port: u16,
        /// Public `host` (no port) of the TCP relay the ticket lives on —
        /// the minting node's advertised address. Empty = same host as
        /// the signaling endpoint (single-node deployments, legacy).
        #[serde(default)]
        host: String,
    },
}

impl PeerPayload {
    /// Upper bound of the encoded size, for server-side sanity checks.
    /// `Accept`/`RelayUse` are constant-size; `Reject`/SDP carry one
    /// string whose UTF-8 length dominates the bincode envelope.
    pub fn max_len(&self) -> usize {
        match self {
            PeerPayload::Accept => 64,
            // 64-byte envelope + the relay-host string.
            PeerPayload::RelayUse { host, .. } => 64 + host.len(),
            PeerPayload::Reject { reason } => reason.len(),
            PeerPayload::SdpOffer { sdp } | PeerPayload::SdpAnswer { sdp } => sdp.len(),
        }
    }
}

/// Both ways: forward `payload` to peer `to` / deliver from peer `from`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerSend {
    pub to: PeerId,
    pub payload: PeerPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRecv {
    pub from: PeerId,
    pub payload: PeerPayload,
}

/// Server → peer: the other side unregistered.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PeerGone {
    pub peer: PeerId,
}

/// Client → server: allocate a relay ticket (TCP fallback when direct
/// WebRTC is impossible).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RelayAlloc;

/// Server → client: ticket for the TCP relay listener.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayTicket {
    pub ticket: [u8; 16],
    /// TCP port of the relay listener on the minting node.
    pub port: u16,
    /// Public `host` (no port) of the minting node's TCP relay. Empty =
    /// same host as the signaling endpoint (single-node deployments —
    /// every node before multi-node support). Multi-node clients MUST
    /// dial `host:port` — a relay ticket is only valid on the node that
    /// minted it.
    #[serde(default)]
    pub host: String,
}

/// Every signaling message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SignalMessage {
    Register(Register),
    Welcome(Welcome),
    /// Client liveness; server prunes peers silent for 3× interval.
    Heartbeat,
    RequestSession(RequestSession),
    SessionIncoming(SessionIncoming),
    SessionFailed(SessionFailed),
    PeerSend(PeerSend),
    PeerRecv(PeerRecv),
    PeerGone(PeerGone),
    RelayAlloc(RelayAlloc),
    RelayTicket(RelayTicket),
    Error {
        message: String,
    },
}
