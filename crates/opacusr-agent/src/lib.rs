//! OpacusR host agent: accepts sessions, streams the screen, executes
//! input, serves file transfers and terminals, supports unattended access.

pub mod adaptive;
#[cfg(feature = "audio")]
pub mod audio;
pub mod beacon;
/// The BroadcastSpec JSON contract shared between the iOS app shell and
/// the ReplayKit upload extension (rlib, see the module docs for why it
/// cannot live in the broadcast staticlib).
pub mod broadcast;
pub mod config;
pub mod discovery;
pub mod keychain;
pub mod launchd_service;
pub mod print;
pub mod printer;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod procs;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod pty;
pub mod recording;
pub mod service;
pub mod session;
pub mod tunnel;
pub mod win_service;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod wol;

pub use config::AgentConfig;
pub use keychain::{delete_password, load_password, store_password};
pub use service::{parse_proxy, proxy_for_endpoint, AgentService, SessionDecision};
pub use session::{CodecChoice, HostEvent, SessionConfig, SessionHost};
