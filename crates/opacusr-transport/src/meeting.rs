//! Meeting codes (zero-infra networking Phase 4, docs/serverless.md
//! §3C): WebRTC offer/answer SDPs travel as paste codes instead of
//! riding a signaling server. The viewer renders its offer as a code,
//! hands it to the host operator by any channel they share (messenger,
//! voice, paper), the host's `opacusr-agent meet` accepts it and prints
//! an answer code back. No registry, no tunnel, no DNS — the
//! last-resort L4 rung that works from a clean machine.
//!
//! Envelope (before base64): "OPCR" magic, format version, kind byte,
//! CRC-32, then the exact SDP JSON that `make_offer`/`accept_offer`
//! exchange. No compression: the payload is a few KB of copy-pasted
//! text and the envelope must decode identically on every target
//! (flate2 is unix-only in this crate). Kind and checksum are
//! load-bearing — a hand-truncated or mis-pasted code fails HERE with
//! a clear error instead of a confusing SDP parse failure deep in the
//! peer connection.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use crate::{Result, TransportError};

/// Wire format version. Bump on any envelope change; older decoders
/// reject newer codes with an honest «unsupported version» instead of
/// misparsing the payload.
const FORMAT_VERSION: u8 = 1;

/// ASCII magic — a pasted code that does not start (after base64
/// decoding) with these bytes is not an OpacusR meeting code at all.
const MAGIC: &[u8; 4] = b"OPCR";

/// Maximum decoded payload this codec will even look at (the SDP JSON
/// for a dual-trunk peer connection stays under ~8 KB; anything above
/// the guard is a paste accident, not an SDP).
const MAX_PAYLOAD: usize = 256 * 1024;

/// Which half of the handshake a code carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeetingKind {
    /// The viewer's offer (`RTCSessionDescription` of type offer).
    Offer,
    /// The host's answer (`RTCSessionDescription` of type answer).
    Answer,
}

impl MeetingKind {
    fn to_byte(self) -> u8 {
        match self {
            MeetingKind::Offer => 0,
            MeetingKind::Answer => 1,
        }
    }

    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(MeetingKind::Offer),
            1 => Some(MeetingKind::Answer),
            _ => None,
        }
    }
}

impl std::fmt::Display for MeetingKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MeetingKind::Offer => f.write_str("offer"),
            MeetingKind::Answer => f.write_str("answer"),
        }
    }
}

/// CRC-32 (IEEE 802.3: reflected, poly `0xEDB88320`, init/finale
/// `!x`). Payloads are ≤ ~8 KB, so the bitwise loop (8 steps/byte) is
/// microseconds — a table would be pure ceremony.
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Render the SDP JSON as a paste code. `sdp_json` is the exact string
/// [`crate::webrtc::make_offer`] produced (offer) or
/// `AnswerPending::accept_offer` produced (answer).
pub fn encode_meeting_code(kind: MeetingKind, sdp_json: &str) -> String {
    let payload = sdp_json.as_bytes();
    let mut buf = Vec::with_capacity(payload.len() + 10);
    buf.extend_from_slice(MAGIC);
    buf.push(FORMAT_VERSION);
    buf.push(kind.to_byte());
    // Payload length (u32 LE) ahead of the bytes: a truncated paste is
    // caught by the length/CRC pair before any parse is attempted.
    let len = payload.len() as u32;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(payload);
    // The checksum covers everything BEFORE it (magic, version, kind,
    // length, payload) and is appended AFTER the payload — appending
    // does not feed back into itself.
    let crc = crc32(&buf).to_le_bytes();
    buf.extend_from_slice(&crc);
    URL_SAFE_NO_PAD.encode(buf)
}

/// Decode a pasted code back into the SDP JSON. Whitespace anywhere in
/// the code (messengers wrap long lines) and trailing `=` padding are
/// tolerated. Fails with distinct, honest errors for: not-a-code,
/// unknown version, wrong kind, corrupt bytes (CRC), truncated payload.
pub fn decode_meeting_code(code: &str, expected: MeetingKind) -> Result<String> {
    let cleaned: String = code
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .trim_end_matches('=')
        .to_string();
    if cleaned.is_empty() {
        return Err(TransportError::Meeting("empty meeting code".into()));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cleaned.as_bytes())
        .map_err(|e| TransportError::Meeting(format!("not a valid meeting code: {e}")))?;
    if bytes.len() < 10 || &bytes[0..4] != MAGIC.as_slice() {
        return Err(TransportError::Meeting(
            "not an OpacusR meeting code (bad header)".into(),
        ));
    }
    if bytes[4] != FORMAT_VERSION {
        return Err(TransportError::Meeting(format!(
            "unsupported meeting-code version {} (this build understands {FORMAT_VERSION})",
            bytes[4]
        )));
    }
    let kind = MeetingKind::from_byte(bytes[5])
        .ok_or_else(|| TransportError::Meeting(format!("unknown kind byte {}", bytes[5])))?;
    if kind != expected {
        return Err(TransportError::Meeting(format!(
            "this is an {kind} code, expected an {expected} code"
        )));
    }
    let payload_len =
        u32::from_le_bytes(bytes[6..10].try_into().expect("len checked above")) as usize;
    if payload_len > MAX_PAYLOAD {
        return Err(TransportError::Meeting(format!(
            "meeting code payload too large ({payload_len} bytes)"
        )));
    }
    // Full envelope: 10-byte header + payload + 4-byte CRC.
    let declared = 14 + payload_len;
    if bytes.len() != declared {
        return Err(TransportError::Meeting(format!(
            "truncated meeting code (payload {} of {} bytes)",
            bytes.len().saturating_sub(10),
            payload_len
        )));
    }
    let payload = &bytes[10..10 + payload_len];
    let crc_start = crc_offset(payload_len);
    let crc = u32::from_le_bytes(
        bytes[crc_start..crc_start + 4]
            .try_into()
            .expect("length checked above"),
    );
    if crc32(&bytes[..10 + payload_len]) != crc {
        return Err(TransportError::Meeting(
            "meeting code corrupted (checksum mismatch) — paste it again, unbroken".into(),
        ));
    }
    String::from_utf8(payload.to_vec())
        .map_err(|e| TransportError::Meeting(format!("meeting code payload is not UTF-8: {e}")))
}

/// Where the CRC lives: right after the fixed 10-byte header plus the
/// declared payload (the envelope appends the checksum AFTER the
/// payload it covers).
fn crc_offset(payload_len: usize) -> usize {
    10 + payload_len
}

#[cfg(test)]
mod tests {
    use super::*;

    // A realistic make_offer() product: SDP text JSON-escaped, two
    // media sections, a fistful of ICE candidates.
    const OFFER_SDP: &str = r#"{"type":"offer","sdp":"v=0\r\no=- 4611731400430051336 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0 1\r\na=ice-options:ice2\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\na=candidate:1 1 UDP 2122252543 192.168.1.20 53142 typ host\r\na=candidate:2 1 UDP 1685987071 84.12.34.56 53142 typ srflx raddr 192.168.1.20 rport 53142\r\na=ice-ufrag:4aKc\r\na=ice-pwd:+PmQk2WbVvCVbqU5VdlmLEUu\r\na=fingerprint:sha-256 D2:FA:19:3C:0B:37:FF:61:8C:16:74:22:02:9D:08:C9:9E:26:0E:01:69:9D:60:53:2F:3F:11:64:0F:1D:A2:17\r\na=setup:actpass\r\na=mid:0\r\n"}"#;

    #[test]
    fn offer_roundtrip() {
        let code = encode_meeting_code(MeetingKind::Offer, OFFER_SDP);
        assert!(
            code.starts_with("T1BDUg"),
            "URL-safe base64 of OPCR… must not contain + or /: {code}"
        );
        assert!(!code.contains('+') && !code.contains('/'));
        assert_eq!(
            decode_meeting_code(&code, MeetingKind::Offer).unwrap(),
            OFFER_SDP
        );
    }

    #[test]
    fn answer_kind_is_distinct() {
        let code = encode_meeting_code(MeetingKind::Answer, OFFER_SDP);
        assert_eq!(
            decode_meeting_code(&code, MeetingKind::Answer).unwrap(),
            OFFER_SDP
        );
        let err = decode_meeting_code(&code, MeetingKind::Offer).unwrap_err();
        assert!(err.to_string().contains("answer code"), "{err}");
    }

    #[test]
    fn whitespace_and_padding_tolerated() {
        let code = encode_meeting_code(MeetingKind::Offer, OFFER_SDP);
        // Messengers wrap long codes; a careless double-click copy may
        // pick up padding signs.
        let wrapped = code
            .chars()
            .enumerate()
            .flat_map(|(i, c)| {
                let mut v = vec![c];
                if i % 40 == 39 {
                    v.push('\n');
                }
                v
            })
            .collect::<String>();
        assert_eq!(
            decode_meeting_code(&format!("{wrapped}===="), MeetingKind::Offer).unwrap(),
            OFFER_SDP
        );
    }

    #[test]
    fn corrupted_byte_is_rejected() {
        let mut bytes = URL_SAFE_NO_PAD
            .decode(encode_meeting_code(MeetingKind::Offer, OFFER_SDP))
            .unwrap();
        // Flip one bit deep in the SDP payload.
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        let err =
            decode_meeting_code(&URL_SAFE_NO_PAD.encode(bytes), MeetingKind::Offer).unwrap_err();
        assert!(err.to_string().contains("corrupted"), "{err}");
    }

    #[test]
    fn truncated_code_is_rejected() {
        let code = encode_meeting_code(MeetingKind::Offer, OFFER_SDP);
        let cut = &code[..code.len() * 3 / 4];
        let err = decode_meeting_code(cut, MeetingKind::Offer).unwrap_err();
        assert!(
            err.to_string().contains("truncated")
                || err.to_string().contains("not a valid")
                || err.to_string().contains("corrupted"),
            "{err}"
        );
    }

    #[test]
    fn unknown_version_is_rejected() {
        let mut bytes = URL_SAFE_NO_PAD
            .decode(encode_meeting_code(MeetingKind::Offer, OFFER_SDP))
            .unwrap();
        bytes[4] = 99;
        // Re-stamp the checksum so ONLY the version is wrong — the
        // decoder must reject the version, not the integrity.
        let plen = u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize;
        let crc = crc32(&bytes[..10 + plen]).to_le_bytes();
        bytes[10 + plen..14 + plen].copy_from_slice(&crc);
        let err =
            decode_meeting_code(&URL_SAFE_NO_PAD.encode(bytes), MeetingKind::Offer).unwrap_err();
        assert!(err.to_string().contains("version"), "{err}");
    }

    #[test]
    fn garbage_is_not_a_code() {
        for junk in ["", "   ", "hello world", "T1BUUg=="] {
            assert!(
                decode_meeting_code(junk, MeetingKind::Offer).is_err(),
                "{junk:?}"
            );
        }
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let huge = "x".repeat(MAX_PAYLOAD + 1);
        let err = decode_meeting_code(
            &encode_meeting_code(MeetingKind::Offer, &huge),
            MeetingKind::Offer,
        )
        .unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }

    #[test]
    fn realistic_sdp_stays_a_paste() {
        // The whole point of the format: a code a user can actually
        // carry through a messenger. ~3.5 KB SDP JSON → well under
        // 8 KB of base64.
        let code = encode_meeting_code(MeetingKind::Offer, OFFER_SDP);
        assert!(code.len() < 8 * 1024, "code length {}", code.len());
    }

    #[test]
    fn kind_byte_codec() {
        assert_eq!(MeetingKind::from_byte(0), Some(MeetingKind::Offer));
        assert_eq!(MeetingKind::from_byte(1), Some(MeetingKind::Answer));
        assert_eq!(MeetingKind::from_byte(2), None);
        assert_eq!(MeetingKind::Offer.to_byte(), 0);
        assert_eq!(MeetingKind::Answer.to_byte(), 1);
    }
}
