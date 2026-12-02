//! The broadcast-host JSON contract — the wire format between the iOS
//! app shell and the ReplayKit upload extension.
//!
//! Lives in opacusr-agent (an rlib) instead of the broadcast staticlib
//! for a hard technical reason: a `crate-type = ["staticlib"]`
//! dependency cannot serve as an extern crate (the `.a` carries no
//! rustc metadata), so BOTH static libs that need the contract —
//! `libopacusr_ios.a` (the app shell serializes the mirrored config)
//! and `libopacusr_ios_broadcast.a` (the extension parses it) — take
//! it from this shared rlib instead of from each other.
//!
//! The app process mirrors its agent settings (`agent.toml`, edited in
//! the egui UI) into the shared App-Group `UserDefaults` as ONE JSON
//! string, serialized from [`BroadcastSpec`] by
//! `opacusr_ios_host_config_json` (opacusr-ios). The extension process —
//! which cannot see the app's file container — reads that string back
//! and hands it to `opacusr_broadcast_start`, which parses it and
//! builds the [`AgentConfig`] the embedded service runs on.
//!
//! Every knob is `Option` with a fallback default, so an older app
//! talking to a newer extension lib (or vice versa) still starts — the
//! defaults only ever NARROW what the broadcast exposes (no password →
//! the start refuses: a passwordless screen host must not go live).
//!
//! This module compiles on EVERY platform (no cfg gating): desktop
//! `cargo test --workspace` exercises the parsing and the config
//! construction, same discipline as the capture push-source.

use crate::config::AgentConfig;
use serde::{Deserialize, Serialize};

/// Default broadcast codec: JPEG — the pure-Rust encoder keeps the
/// extension inside its memory budget (OpenH264 carries per-session
/// reference state on top of a heavier build).
pub const DEFAULT_BROADCAST_CODEC: &str = "jpeg";

/// One JSON string, one struct: what the app mirrors and the extension
/// consumes. Serialized by `serde_json` in both processes (the same
/// staticlib family, but processes never share memory).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BroadcastSpec {
    /// Signaling server URL (`ws://…/signal`, `wss://…`). Empty = no
    /// server registration — LAN mode only (beacon + mDNS + direct TCP).
    #[serde(default)]
    pub server_url: String,
    /// Device name shown to the viewer.
    #[serde(default)]
    pub name: String,
    /// Unattended-access password (the wire handshake requires its
    /// proof). EMPTY = `opacusr_broadcast_start` refuses to start.
    #[serde(default)]
    pub password: String,
    /// Streaming fps cap (agent default when absent).
    #[serde(default)]
    pub fps: Option<u8>,
    /// JPEG quality 1..=100 (agent default when absent).
    #[serde(default)]
    pub jpeg_quality: Option<u8>,
    /// Downscale percent 25..=100 (agent default when absent).
    #[serde(default)]
    pub scale_percent: Option<u16>,
    /// Codec key (`auto`/`jpeg`/`h264`/`av1`) — default [`DEFAULT_BROADCAST_CODEC`].
    #[serde(default)]
    pub codec: Option<String>,
    /// Adaptive fps/quality (agent default when absent).
    #[serde(default)]
    pub adaptive_quality: Option<bool>,
    /// H.264 incremental/region encode (agent default when absent).
    #[serde(default)]
    pub incremental_encode: Option<bool>,
    /// LAN-direct path alongside the server (beacon + mDNS + the
    /// `lan_port` listener). Default `true` — on the same Wi-Fi the
    /// session should not detour through the server.
    #[serde(default)]
    pub allow_lan: Option<bool>,
}

impl BroadcastSpec {
    /// Parse the mirrored JSON. Unknown fields are ignored
    /// (forward-compatible), missing ones fall back to defaults.
    pub fn parse(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|e| format!("broadcast config JSON: {e}"))
    }

    /// Serialize for the App-Group mirror (the app side of the contract).
    pub fn to_json(&self) -> Result<String, String> {
        serde_json::to_string(self).map_err(|e| format!("broadcast config JSON: {e}"))
    }

    /// LAN-direct switch (with the broadcast default applied).
    pub fn effective_allow_lan(&self) -> bool {
        self.allow_lan.unwrap_or(true)
    }

    /// The host config the embedded service runs on: the mirrored knobs
    /// over the agent defaults, narrowed for a phone-as-host extension
    /// process (no embedded signaling server, no privacy/lock/print/
    /// recording, no TURN API — WebRTC is cfg-gated off on iOS anyway).
    // A sequence of targeted overrides over the agent defaults (the
    // struct-literal alternative would inline ~30 conditionals into one
    // expression — unreadable).
    #[allow(clippy::field_reassign_with_default)]
    pub fn to_agent_config(&self) -> AgentConfig {
        let mut cfg = AgentConfig::default();
        cfg.server_url = self.server_url.trim().to_string();
        cfg.name = if self.name.trim().is_empty() {
            "iPhone".into()
        } else {
            self.name.trim().to_string()
        };
        cfg.password = (!self.password.is_empty()).then(|| self.password.clone());
        if let Some(fps) = self.fps {
            cfg.fps = fps.max(1);
        }
        if let Some(q) = self.jpeg_quality {
            cfg.jpeg_quality = q.clamp(1, 100);
        }
        if let Some(s) = self.scale_percent {
            cfg.scale_percent = s.clamp(25, 100);
        }
        cfg.codec = self
            .codec
            .clone()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_BROADCAST_CODEC.into());
        if let Some(a) = self.adaptive_quality {
            cfg.adaptive_quality = a;
        }
        if let Some(i) = self.incremental_encode {
            cfg.incremental_encode = i;
        }
        let lan = self.effective_allow_lan();
        cfg.allow_lan = lan;
        cfg.mdns_advertise = lan;
        cfg.beacon_advertise = lan;
        // Extension-process narrowing: the phone host is a deliberate,
        // single-purpose screen source — none of the desktop sidecars
        // make sense inside a broadcast upload extension.
        cfg.signal_listen = false;
        cfg.audio = false;
        cfg.privacy_mode = false;
        cfg.lock_input = false;
        cfg.print_redirect = false;
        cfg.record = false;
        cfg.turn_api = false;
        cfg.p2p_enabled = false;
        cfg.clipboard_sync = false;
        cfg
    }

    /// Honest preflight: a broadcast host without an access password
    /// would accept whatever viewer knows the ID. Refuse instead.
    pub fn validate(&self) -> Result<(), String> {
        if self.password.len() < 4 {
            return Err(
                "no access password configured in the OpacusR app — set one \
                 in the host tab before starting a screen broadcast"
                    .into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_full_spec() {
        let s = BroadcastSpec::parse(
            r#"{"server_url":"wss://op.example.com/signal","name":"Телефон",
                "password":"hunter2","fps":10,"jpeg_quality":85,"scale_percent":60,
                "codec":"jpeg","adaptive_quality":false,"incremental_encode":false,
                "allow_lan":true}"#,
        )
        .expect("parse");
        assert_eq!(s.server_url, "wss://op.example.com/signal");
        assert_eq!(s.name, "Телефон");
        assert_eq!(s.password, "hunter2");
        assert_eq!(s.fps, Some(10));
        assert_eq!(s.jpeg_quality, Some(85));
        assert_eq!(s.scale_percent, Some(60));
        assert_eq!(s.codec.as_deref(), Some("jpeg"));
        assert!(!s.adaptive_quality.unwrap());
    }

    #[test]
    fn empty_json_gives_defaults() {
        let s = BroadcastSpec::parse("{}").expect("parse");
        assert_eq!(s, BroadcastSpec::default());
        assert!(s.fps.is_none());
        assert!(s.effective_allow_lan(), "LAN fallback is ON by default");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let s = BroadcastSpec::parse(r#"{"future_knob":42,"password":"abcd"}"#).expect("parse");
        assert_eq!(s.password, "abcd");
    }

    #[test]
    fn malformed_json_is_an_honest_error() {
        assert!(BroadcastSpec::parse("{not json").is_err());
    }

    #[test]
    fn validate_refuses_a_passwordless_host() {
        let mut s = BroadcastSpec::default();
        assert!(s.validate().is_err(), "no password");
        s.password = "abc".into();
        assert!(s.validate().is_err(), "password too short");
        s.password = "abcd".into();
        assert!(s.validate().is_ok());
    }

    #[test]
    fn agent_config_carries_the_spec() {
        let s = BroadcastSpec::parse(
            r#"{"server_url":"wss://op.example.com/signal","name":"  Телефон  ",
                "password":"hunter2","fps":0,"scale_percent":150,"codec":"  ",
                "allow_lan":false}"#,
        )
        .expect("parse");
        let cfg = s.to_agent_config();
        assert_eq!(cfg.server_url, "wss://op.example.com/signal");
        assert_eq!(cfg.name, "Телефон", "name is trimmed");
        assert_eq!(cfg.password.as_deref(), Some("hunter2"));
        assert_eq!(cfg.fps, 1, "fps floors at 1");
        assert_eq!(cfg.scale_percent, 100, "scale clamps to 100");
        assert_eq!(cfg.codec, DEFAULT_BROADCAST_CODEC, "blank codec → default");
        assert!(!cfg.allow_lan);
        assert!(!cfg.mdns_advertise);
        assert!(!cfg.beacon_advertise);
        // The extension-process narrowing is unconditional:
        assert!(!cfg.signal_listen);
        assert!(!cfg.audio);
        assert!(!cfg.privacy_mode);
        assert!(!cfg.lock_input);
        assert!(!cfg.print_redirect);
        assert!(!cfg.record);
        assert!(!cfg.turn_api);
        assert!(!cfg.p2p_enabled);
        assert!(!cfg.clipboard_sync);
    }

    #[test]
    fn default_codec_is_jpeg_for_the_extension_budget() {
        let s = BroadcastSpec::parse(r#"{"password":"abcd"}"#).expect("parse");
        assert_eq!(s.to_agent_config().codec, "jpeg");
    }

    #[test]
    fn json_roundtrip_is_stable() {
        let s = BroadcastSpec {
            server_url: "ws://192.168.1.10:8080/signal".into(),
            name: "iPhone 16".into(),
            password: "abcd".into(),
            fps: Some(12),
            ..Default::default()
        };
        let json = s.to_json().expect("serialize");
        let back = BroadcastSpec::parse(&json).expect("re-parse");
        assert_eq!(s, back);
    }
}
