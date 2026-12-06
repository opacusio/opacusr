//! OpacusR wire protocol.
//!
//! Everything that crosses the network between two peers or between a peer
//! and the signaling server is defined in this crate: session messages
//! ([`message`]), signaling messages ([`signal`]) and the byte framing used
//! by stream transports ([`framing`]).
//!
//! The protocol is intentionally simple: `serde` + `bincode`, explicit
//! versioning via [`PROTO_VERSION`], and small fixed-size crypto fields.

pub mod beacon;
pub mod discovery;
pub mod framing;
pub mod message;
pub mod netpick;
pub mod proc_util;
pub mod signal;

pub use discovery::*;
pub use message::*;
pub use signal::*;

/// Bump this when the message enums change in a way that breaks
/// compatibility. Peers must refuse sessions when versions differ.
///
/// v2 (0.3.0): `SessionAccept` gained `view_only`/`screens`/`audio_available`;
/// new messages `LinkStats`, `SelectScreen`, `AudioControl`, `AudioFrame`.
///
/// v3 (0.6.0): `AuthResponse` gained an optional `totp` code (RFC 6238
/// second factor) — hosts that require 2FA reject responses without it.
///
/// v4 (0.6.0): `SessionAccept` gained a `recording` flag — hosts with
/// opt-in session recording tell viewers their session is muxed to a
/// video file.
///
/// v5 (0.6.0): `SessionAccept` gained a `tunnel` flag; new messages
/// `TunnelOpen`/`TunnelOpened`/`TunnelData`/`TunnelClose` for SSH-style
/// TCP port forwarding through the session.
///
/// v6 (0.6.0): new host→viewer messages `CursorShape`/`CursorPos` — the
/// host streams the remote pointer (bitmap + hotspot + position) so
/// viewers always see it, even where capture APIs drop the cursor.
///
/// v7 (0.7.0): new message `ClipboardImage` — image clipboard sync via
/// PNG-encoded RGBA payloads.
///
/// v8 (0.8.0): new host→viewer message `QualityTier` (the adaptive-quality
/// controller's live state for the viewer UI) and the chunked clipboard
/// pair `ClipboardBegin`/`ClipboardChunk` for payloads that exceed the
/// single-message caps (large text and large PNGs).
///
/// v9 (0.11.0): message/SignalMessage payloads moved from bincode 1.x to
/// bincode 2.x `config::standard()` (varint integers, same serde types).
/// The byte format is not backwards compatible — pre-0.11 peers fail the
/// version check before any payload is decoded.
///
/// v10 (0.19.0 WIP, M1 «Session UX»): two new messages — `HostStats`
/// (host → viewer: EWMA of the encoder's and capture's wall time plus the
/// fps the host is currently streaming at, for the session stats panel)
/// and `AdaptiveQuality` (viewer → host: hand streaming quality back to
/// the adaptive controller after a manual preset, or disable it).
///
/// v11 (0.19.0 WIP, M1 H.264 incremental/region encode): `VideoFrame`
/// gains a trailing `region: Option<FrameRect>` — when set, `data` carries
/// only that rectangle of the picture and the viewer composites it over
/// the previous frame (`width`/`height` still describe the whole stream).
/// The layout change is why the version bumps: pre-v11 peers would misparse
/// every frame; the strict handshake keeps mixed pairs apart.
///
/// v12 (0.19.0 WIP, M1 «Printing» — protocol print channel): five new
/// messages for the print channel (`PrintOffer`/`PrintAccept`/`PrintChunk`/
/// `PrintResult`/`PrintCancel` plus the `PrintFormat` document format tag).
/// The host pushes a document (today: a file dropped into the print-spool
/// directory; per-platform virtual printers land in the same directory
/// later) to the connected viewer, which prints it on its local printer
/// after an explicit accept. All variants are appended, so the bincode
/// discriminants of every earlier message stay stable; the version bump
/// keeps pre-v12 peers (who could not decode the new variants) from
/// ever receiving them.
///
/// v14 (0.19.0 WIP): `RelayTicket` and `PeerPayload::RelayUse` gained a
/// trailing `host` string — the public address of the node that minted
/// the relay ticket. Multi-node signaling: a ticket only exists on the
/// node that allocated it, so the peer on the OTHER node must dial that
/// node's relay, not its own signaling endpoint's host. The strict
/// proto-version handshake keeps pre-v14 peers from receiving the new
/// field layout (bincode is not tolerant of struct widening).
///
/// v15 (0.19.0 WIP, folder drops): `FtOffer` gained a trailing optional
/// `rel_path` — the file's position inside a dropped folder. The sender
/// walks the folder and pushes every file with its relative path; the
/// receiver rebuilds the tree under its incoming directory (every
/// component re-sanitized, so a hostile path stays contained). Plain
/// files send `None` and land flat like before. The struct widening is
/// why the version bumps: bincode is not self-describing, pre-v15 peers
/// fail the strict handshake before any payload is decoded.
///
/// v16 (0.19.0 WIP, process/task control): four new `Message` variants
/// (`ProcListRequest`/`ProcList`/`ProcKill`/`ProcKillResult`) give the
/// viewer a remote list-and-kill view of the host's processes (the
/// desktop-only sibling of the terminal channel). New enum variants shift
/// bincode discriminants for the payloads that follow — pre-v16 peers
/// fail the strict handshake before any payload is decoded.
///
/// v17 (0.19.0 WIP, Wake-on-LAN relay): two new `Message` variants
/// (`WolSend`/`WolResult`) let the viewer ask the connected host to
/// broadcast a magic packet on ITS network. New enum variants shift
/// bincode discriminants for the payloads that follow — pre-v17 peers
/// fail the strict handshake before any payload is decoded.
pub const PROTO_VERSION: u32 = 17;

/// Application name used in handshakes and logs.
pub const APP_NAME: &str = "OpacusR";

/// Audio streaming parameters, fixed by the protocol: Opus, 48 kHz mono,
/// 20 ms frames (960 samples), VoIP bitrate.
pub mod audio {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const FRAME_MS: usize = 20;
    pub const FRAME_SAMPLES: usize = SAMPLE_RATE as usize * FRAME_MS / 1000;
    pub const BITRATE: i32 = 32_000;
}

/// Error type shared by protocol helpers.
#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("serialization failed: {0}")]
    Encode(String),
    #[error("deserialization failed: {0}")]
    Decode(String),
    #[error("invalid frame: {0}")]
    BadFrame(String),
    #[error("invalid identifier: {0}")]
    BadId(String),
    #[error("message too large: {size} bytes (limit {limit})")]
    TooLarge { size: usize, limit: usize },
}

/// A peer identifier, e.g. `382 915 074` — the number users type to connect.
///
/// Server-assigned 9-digit number in `[MIN_ID, MAX_ID]`.
pub type PeerId = u64;

/// Lowest assignable peer id (100 000 000).
pub const MIN_PEER_ID: PeerId = 100_000_000;
/// Highest assignable peer id (999 999 999).
pub const MAX_PEER_ID: PeerId = 999_999_999;

/// Returns `true` if `id` is a syntactically valid peer id.
pub fn is_valid_peer_id(id: PeerId) -> bool {
    (MIN_PEER_ID..=MAX_PEER_ID).contains(&id)
}

/// Logical channel of a session. Transports either multiplex both channels
/// over one stream (TCP) or map them onto separate SCTP data channels
/// (WebRTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Channel {
    /// Reliable, ordered, low-volume: auth, input, chat, files, terminal.
    Control = 0,
    /// High-volume media: video frames. Kept separate so a burst of frames
    /// never delays control traffic.
    Media = 1,
}

impl Channel {
    /// Single-byte tag used by stream framing.
    pub fn tag(self) -> u8 {
        match self {
            Channel::Control => 0,
            Channel::Media => 1,
        }
    }

    /// Inverse of [`Channel::tag`].
    pub fn from_tag(tag: u8) -> Result<Self, ProtoError> {
        match tag {
            0 => Ok(Channel::Control),
            1 => Ok(Channel::Media),
            other => Err(ProtoError::BadFrame(format!("unknown channel tag {other}"))),
        }
    }
}

/// Target platform, advertised in handshakes and the signaling registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Platform {
    Windows,
    Linux,
    MacOS,
    Android,
    IOS,
    Other,
}

impl Platform {
    /// Current compile-target platform.
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Platform::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Platform::MacOS
        }
        #[cfg(target_os = "android")]
        {
            Platform::Android
        }
        #[cfg(target_os = "ios")]
        {
            Platform::IOS
        }
        #[cfg(all(
            not(target_os = "windows"),
            not(target_os = "macos"),
            not(target_os = "android"),
            not(target_os = "ios")
        ))]
        {
            Platform::Linux
        }
    }

    /// Human readable name (English).
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Windows => "Windows",
            Platform::Linux => "Linux",
            Platform::MacOS => "macOS",
            Platform::Android => "Android",
            Platform::IOS => "iOS",
            Platform::Other => "Other",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_id_range_is_validated() {
        assert!(is_valid_peer_id(100_000_000));
        assert!(is_valid_peer_id(999_999_999));
        assert!(!is_valid_peer_id(99_999_999));
        assert!(!is_valid_peer_id(1_000_000_000));
    }

    #[test]
    fn channel_tags_round_trip() {
        for ch in [Channel::Control, Channel::Media] {
            assert_eq!(Channel::from_tag(ch.tag()).unwrap(), ch);
        }
        assert!(Channel::from_tag(7).is_err());
    }

    #[test]
    fn platform_current_is_sane() {
        // The sandbox/test target is a desktop platform.
        assert_ne!(Platform::current(), Platform::Other);
    }

    #[test]
    fn cursor_messages_round_trip_and_route_to_control() {
        use crate::framing::{decode_message, encode_message};
        use crate::message::{CursorPos, CursorShape};

        let shape = Message::CursorShape(CursorShape {
            id: 7,
            width: 10,
            height: 14,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![128; 10 * 14 * 4],
        });
        let back = decode_message(&encode_message(&shape).unwrap()).unwrap();
        match back {
            Message::CursorShape(s) => {
                assert_eq!(
                    (s.id, s.width, s.height, s.hotspot_x, s.hotspot_y),
                    (7, 10, 14, 0, 0)
                );
                assert_eq!(s.rgba.len(), 10 * 14 * 4);
            }
            other => panic!("expected CursorShape, got {other:?}"),
        }

        // Negative positions (pointer on another monitor) survive.
        let pos = Message::CursorPos(CursorPos {
            x: -5,
            y: 2100,
            visible: false,
            shape_id: 7,
        });
        let back = decode_message(&encode_message(&pos).unwrap()).unwrap();
        match back {
            Message::CursorPos(p) => {
                assert_eq!((p.x, p.y, p.visible, p.shape_id), (-5, 2100, false, 7));
            }
            other => panic!("expected CursorPos, got {other:?}"),
        }
        assert_eq!(pos.channel(), Channel::Control);
        assert_eq!(shape.channel(), Channel::Control);
    }

    #[test]
    fn clipboard_image_message_round_trips_and_routes_to_control() {
        use crate::framing::{decode_message, encode_message};
        use crate::message::ClipboardImage;

        let img = Message::ClipboardImage(ClipboardImage {
            width: 4,
            height: 3,
            png: vec![7u8; 32],
        });
        let back = decode_message(&encode_message(&img).unwrap()).unwrap();
        match back {
            Message::ClipboardImage(c) => {
                assert_eq!((c.width, c.height, c.png.len()), (4, 3, 32));
            }
            other => panic!("expected ClipboardImage, got {other:?}"),
        }
        assert_eq!(img.channel(), Channel::Control);
    }

    #[test]
    fn process_channel_messages_round_trip_and_route_to_control() {
        use crate::framing::{decode_message, encode_message};
        use crate::message::{ProcEntry, ProcKill, ProcKillResult, ProcList};

        // The unit request rides the wire as a bare discriminant.
        let req = Message::ProcListRequest;
        let back = decode_message(&encode_message(&req).unwrap()).unwrap();
        assert!(matches!(back, Message::ProcListRequest));
        assert_eq!(req.channel(), Channel::Control);

        let list = Message::ProcList(ProcList {
            ok: true,
            error: None,
            entries: vec![
                ProcEntry {
                    pid: 4321,
                    name: "opacusr-agent".into(),
                    cpu: 312.5,
                    memory: 777 * 1024 * 1024,
                },
                ProcEntry {
                    pid: 1,
                    name: "init".into(),
                    cpu: 0.0,
                    memory: 4096,
                },
            ],
        });
        let back = decode_message(&encode_message(&list).unwrap()).unwrap();
        match back {
            Message::ProcList(l) => {
                assert!(l.ok);
                assert_eq!(l.entries.len(), 2);
                assert_eq!(l.entries[0].pid, 4321);
                assert_eq!(l.entries[0].name, "opacusr-agent");
                assert_eq!(l.entries[0].cpu, 312.5);
                assert_eq!(l.entries[0].memory, 777 * 1024 * 1024);
                assert_eq!(l.entries[1].name, "init");
            }
            other => panic!("expected ProcList, got {other:?}"),
        }
        assert_eq!(list.channel(), Channel::Control);

        let kill = Message::ProcKill(ProcKill { pid: 4321 });
        let back = decode_message(&encode_message(&kill).unwrap()).unwrap();
        match back {
            Message::ProcKill(k) => assert_eq!(k.pid, 4321),
            other => panic!("expected ProcKill, got {other:?}"),
        }
        assert_eq!(kill.channel(), Channel::Control);

        let result = Message::ProcKillResult(ProcKillResult {
            pid: 4321,
            ok: false,
            error: Some("refused by the OS".into()),
        });
        let back = decode_message(&encode_message(&result).unwrap()).unwrap();
        match back {
            Message::ProcKillResult(r) => {
                assert_eq!(
                    (r.pid, r.ok, r.error.as_deref()),
                    (4321, false, Some("refused by the OS"))
                );
            }
            other => panic!("expected ProcKillResult, got {other:?}"),
        }
        assert_eq!(result.channel(), Channel::Control);
    }

    #[test]
    fn wol_messages_round_trip_and_route_to_control() {
        use crate::framing::{decode_message, encode_message};
        use crate::message::{WolResult, WolSend};

        let send = Message::WolSend(WolSend {
            mac: "AA-BB-CC-DD-EE-FF".into(),
            port: 9,
            bcast: Some("192.168.1.255".into()),
        });
        let back = decode_message(&encode_message(&send).unwrap()).unwrap();
        match back {
            Message::WolSend(w) => {
                assert_eq!(w.mac, "AA-BB-CC-DD-EE-FF");
                assert_eq!(w.port, 9);
                assert_eq!(w.bcast.as_deref(), Some("192.168.1.255"));
            }
            other => panic!("expected WolSend, got {other:?}"),
        }
        assert_eq!(send.channel(), Channel::Control);

        let none = Message::WolSend(WolSend {
            mac: "aabbccddeeff".into(),
            port: 0,
            bcast: None,
        });
        let back = decode_message(&encode_message(&none).unwrap()).unwrap();
        match back {
            Message::WolSend(w) => {
                assert_eq!(w.mac, "aabbccddeeff");
                assert_eq!(w.port, 0);
                assert!(w.bcast.is_none());
            }
            other => panic!("expected WolSend, got {other:?}"),
        }

        let result = Message::WolResult(WolResult {
            ok: false,
            error: Some("bad MAC address \"nope\" — expected aa:bb:cc:dd:ee:ff".into()),
        });
        let back = decode_message(&encode_message(&result).unwrap()).unwrap();
        match back {
            Message::WolResult(r) => {
                assert!(!r.ok);
                assert_eq!(
                    r.error.as_deref(),
                    Some("bad MAC address \"nope\" — expected aa:bb:cc:dd:ee:ff")
                );
            }
            other => panic!("expected WolResult, got {other:?}"),
        }
        assert_eq!(result.channel(), Channel::Control);
    }

    #[test]
    fn parse_mac_accepts_the_documented_spellings_and_refuses_the_rest() {
        use crate::message::parse_mac;

        // The three spellings, mixed case — same six bytes.
        let expect = [0xAAu8, 0x0B, 0x2C, 0xDD, 0x0E, 0xFF];
        assert_eq!(parse_mac("aa:0b:2c:dd:0e:ff"), Ok(expect));
        assert_eq!(parse_mac("AA-0B-2C-DD-0E-FF"), Ok(expect));
        assert_eq!(parse_mac("aa0b2cdd0eff"), Ok(expect));
        assert_eq!(parse_mac("  aa:0b:2c:dd:0e:ff \t"), Ok(expect));
        // Refusals: truncated, over-long, junk hex, spaces, mixed
        // separators, empty.
        assert!(parse_mac("aa:0b:2c:dd:0e").is_err());
        assert!(parse_mac("aa:0b:2c:dd:0e:ff:00").is_err());
        assert!(parse_mac("aa:0b:2c:dd:0e:fg").is_err());
        assert!(parse_mac("aa 0b 2c dd 0e ff").is_err());
        assert!(parse_mac("aa:0b-2c:dd:0e:ff").is_err());
        assert!(parse_mac("").is_err());
    }
}
