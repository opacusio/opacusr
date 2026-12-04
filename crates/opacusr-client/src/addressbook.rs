//! Viewer-side address book and connection history.
//!
//! Stored as a small TOML file next to the agent config
//! (`<config_dir>/opacusr/addressbook.toml`) — no server, no accounts.
//! Passwords are NEVER stored here: they are per-host secrets the user
//! types on connect.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Monotonic-ish unique id for contacts (unix seconds + process counter).
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum number of remembered history entries.
pub const HISTORY_CAP: usize = 100;

/// One saved remote (a "contact").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Contact {
    pub id: String,
    pub label: String,
    /// 9-digit host ID or `ip:port` (LAN mode).
    pub target: String,
    /// Optional signaling endpoint tried BEFORE the global list —
    /// e.g. this host's private tunnel (`wss://…/signal`).
    pub endpoint: Option<String>,
    pub favorite: bool,
    /// Unix seconds of the last successful connection.
    pub last_used: Option<u64>,
    /// The device's NIC MAC for Wake-on-LAN (proto v17), normalized to
    /// lowercase `aa:bb:cc:dd:ee:ff` by [`AddressBook::set_wol_mac`].
    /// The session's ⚡ panel offers it as a quick-pick (the packet must
    /// be broadcast by an AWAKE agent on this device's network). `None`
    /// = the MAC was never stored — the panel takes free-form input.
    pub wol_mac: Option<String>,
}

impl Default for Contact {
    fn default() -> Self {
        Self {
            id: new_id(),
            label: String::new(),
            target: String::new(),
            endpoint: None,
            favorite: false,
            last_used: None,
            wol_mac: None,
        }
    }
}

/// How a connection attempt ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Handshake completed; media was flowing.
    Connected,
    /// Never reached the host.
    Failed,
    /// Attempt still in progress (or the app closed mid-attempt).
    #[default]
    Unknown,
}

/// One row of the connection history (newest first in storage).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryEntry {
    /// Unix seconds — when the attempt started.
    pub ts: u64,
    /// Contact label, if the attempt came from the address book.
    pub label: Option<String>,
    /// Target as typed (ID or ip:port).
    pub target: String,
    pub outcome: Outcome,
    /// Session length in seconds, when it actually connected.
    pub duration_secs: Option<u64>,
}

/// Contacts + history, persisted as TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddressBook {
    contacts: Vec<Contact>,
    history: Vec<HistoryEntry>,
    /// Learned `ID → direct-LAN target` map: whenever a session lands on
    /// a host whose handshake reported its 9-digit ID at an `ip:port`
    /// address, the pair is stored here. The next «connect by ID» tries
    /// the remembered address FIRST — no signaling server, no discovery,
    /// just the working TCP path from last time. Persisted so the map
    /// survives app restarts (TOML table; keys are digits).
    lan_hosts: HashMap<String, String>,
}

impl AddressBook {
    /// Direct-LAN targets last seen serving THIS peer ID (most recent
    /// learning first — the map keeps one target per ID, so at most one).
    pub fn lan_hosts_for(&self, peer_id: &str) -> Vec<String> {
        self.lan_hosts
            .get(peer_id)
            .map(|t| vec![t.clone()])
            .unwrap_or_default()
    }

    /// Remember that `peer_id` answered at the direct-LAN `target`.
    /// Never deletes: a stale address simply fails the next dial and
    /// the signaling ladder takes over.
    pub fn learn_lan_host(&mut self, peer_id: &str, target: String) {
        if peer_id.is_empty() || target.is_empty() {
            return;
        }
        self.lan_hosts.insert(peer_id.to_string(), target);
    }

    /// Default storage path: `<config_dir>/opacusr/addressbook.toml`.
    /// The base is `$OPACUSR_CONFIG_DIR` when set (Android's internal
    /// files dir — `dirs::config_dir()` is `None` there and history/
    /// contacts silently failed to persist), else the platform config
    /// dir. Mirrors `opacusr_agent::config::config_root` (the client
    /// crate does not depend on the agent).
    pub fn path() -> PathBuf {
        let base = if let Some(dir) = std::env::var_os("OPACUSR_CONFIG_DIR") {
            PathBuf::from(dir)
        } else {
            dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
        };
        base.join("opacusr").join("addressbook.toml")
    }

    /// Load from the default path; missing file → empty book.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Load from a path. A missing OR corrupt file yields an empty book:
    /// a broken address book must never block connecting.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<AddressBook>(&text) {
                Ok(mut book) => {
                    // One-time cleanup for files written by builds that
                    // stored a row per attempt: collapse to the newest
                    // row per target. `push_history` keeps the
                    // invariant afterwards.
                    book.dedupe_history();
                    book
                }
                Err(e) => {
                    tracing::warn!(
                        "addressbook {}: corrupt, starting empty ({e})",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Atomic save: write a sibling `.tmp` file, then rename over the target.
    pub fn save(&self) -> io::Result<()> {
        self.save_to(&Self::path())
    }

    /// Atomic save to an explicit path (tests, custom locations).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        // Same-directory rename — atomic on all supported platforms.
        std::fs::rename(&tmp, path)
    }

    // ------------------------------------------------------------------
    // Contacts
    // ------------------------------------------------------------------

    pub fn contacts(&self) -> &[Contact] {
        &self.contacts
    }

    /// Insert or update by normalized target. The label is replaced,
    /// the endpoint is replaced (`None` clears it). Returns the id.
    pub fn upsert(&mut self, label: String, target: String, endpoint: Option<String>) -> String {
        let norm = normalize_target(&target);
        if let Some(c) = self
            .contacts
            .iter_mut()
            .find(|c| normalize_target(&c.target) == norm)
        {
            c.label = label;
            c.endpoint = endpoint;
            return c.id.clone();
        }
        let contact = Contact {
            label,
            target,
            endpoint,
            ..Default::default()
        };
        let id = contact.id.clone();
        self.contacts.push(contact);
        id
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.contacts.len();
        self.contacts.retain(|c| c.id != id);
        self.contacts.len() != before
    }

    pub fn set_favorite(&mut self, id: &str, favorite: bool) -> bool {
        match self.contacts.iter_mut().find(|c| c.id == id) {
            Some(c) => {
                c.favorite = favorite;
                true
            }
            None => false,
        }
    }

    /// Rename a contact by id — give the remote your own label instead of
    /// the auto/target-derived one. The name is trimmed; empty names are
    /// rejected. Returns `true` when the contact was found and renamed.
    /// Only the label changes: target, endpoint and favorite are kept.
    pub fn rename(&mut self, id: &str, label: &str) -> bool {
        let label = label.trim();
        if label.is_empty() {
            return false;
        }
        match self.contacts.iter_mut().find(|c| c.id == id) {
            Some(c) => {
                c.label = label.to_string();
                true
            }
            None => false,
        }
    }

    /// Store (or clear) the contact's Wake-on-LAN MAC — the target NIC
    /// the ⚡ panel offers for this device. `Some` must be a valid MAC
    /// in any [`opacusr_proto::message::parse_mac`] spelling; it is
    /// normalized to lowercase `aa:bb:cc:dd:ee:ff` before storage.
    /// `None` = forget. `false` = no such contact or a malformed MAC.
    pub fn set_wol_mac(&mut self, id: &str, mac: Option<&str>) -> bool {
        let Some(c) = self.contacts.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        let Some(raw) = mac else {
            c.wol_mac = None;
            return true;
        };
        match opacusr_proto::message::parse_mac(raw) {
            Ok(bytes) => {
                c.wol_mac = Some(
                    bytes
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<Vec<_>>()
                        .join(":"),
                );
                true
            }
            Err(_) => false,
        }
    }

    /// Mark a contact as used right now (matched by target).
    pub fn touch_by_target(&mut self, target: &str) -> bool {
        let norm = normalize_target(target);
        match self
            .contacts
            .iter_mut()
            .find(|c| normalize_target(&c.target) == norm)
        {
            Some(c) => {
                c.last_used = Some(now_secs());
                true
            }
            None => false,
        }
    }

    /// Favorites first, then most recently used, then alphabetical.
    pub fn sorted_contacts(&self) -> Vec<Contact> {
        let mut v = self.contacts.clone();
        v.sort_by(|a, b| {
            b.favorite
                .cmp(&a.favorite)
                .then(b.last_used.cmp(&a.last_used))
                .then(a.label.to_lowercase().cmp(&b.label.to_lowercase()))
                .then(a.id.cmp(&b.id))
        });
        v
    }

    // ------------------------------------------------------------------
    // History
    // ------------------------------------------------------------------

    pub fn history(&self) -> &[HistoryEntry] {
        &self.history
    }

    /// Prepend (newest first) and cap at [`HISTORY_CAP`]. ONE row per
    /// target: an attempt to a target that is already in the list
    /// REPLACES the old row — the history shows the LAST attempt per
    /// id («не задваивать», AnyDesk-style), and a repeat connection
    /// moves its row to the top. Targets match the same normalization
    /// as contacts (spaces/dashes ignored, case-insensitive).
    pub fn push_history(&mut self, entry: HistoryEntry) {
        let norm = normalize_target(&entry.target);
        self.history.retain(|h| normalize_target(&h.target) != norm);
        self.history.insert(0, entry);
        self.history.truncate(HISTORY_CAP);
    }

    /// Collapse the stored history to ONE row per target, keeping the
    /// newest (the list is newest-first, so the first occurrence of
    /// each normalized target wins). Used at load: files written by
    /// older builds carry a row per attempt and would otherwise keep
    /// showing duplicates until every one of them aged out.
    fn dedupe_history(&mut self) {
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        self.history
            .retain(|h| seen.insert(normalize_target(&h.target)));
    }

    /// Set the outcome of an in-progress attempt (found by ts).
    pub fn mark_outcome(&mut self, ts: u64, outcome: Outcome) -> bool {
        match self.history.iter_mut().find(|h| h.ts == ts) {
            Some(h) => {
                h.outcome = outcome;
                true
            }
            None => false,
        }
    }

    /// Finalize an attempt: outcome + session duration (if not already set).
    pub fn finish_history(
        &mut self,
        ts: u64,
        outcome: Outcome,
        duration_secs: Option<u64>,
    ) -> bool {
        match self.history.iter_mut().find(|h| h.ts == ts) {
            Some(h) => {
                h.outcome = outcome;
                if h.duration_secs.is_none() {
                    h.duration_secs = duration_secs;
                }
                true
            }
            None => false,
        }
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

/// Normalize a target for dedupe: strip spaces/dashes, lowercase.
fn normalize_target(t: &str) -> String {
    t.chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .collect::<String>()
        .to_lowercase()
}

/// Current unix time in seconds (0 if the clock is before the epoch).
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_id() -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}", now_secs(), n)
}

/// History timestamp in the USER'S local time: «сегодня, 14:32» /
/// «вчера, 09:05» / «2023-11-14 22:13». The old version printed pure
/// UTC — rows read like foreign time on any non-UTC machine. Falls back
/// to UTC when the platform refuses the offset (indeterminate TZ).
pub fn fmt_ts(ts: u64) -> String {
    let local = || -> Option<String> {
        let d = time::OffsetDateTime::from_unix_timestamp(ts as i64).ok()?;
        let now = time::OffsetDateTime::now_local().ok()?;
        let d = d.to_offset(now.offset());
        let hh_mm = format!("{:02}:{:02}", d.hour(), d.minute());
        let today = now.date();
        let that = d.date();
        if that == today {
            return Some(format!("сегодня, {hh_mm}"));
        }
        if that == today.previous_day()? {
            return Some(format!("вчера, {hh_mm}"));
        }
        Some(format!(
            "{}-{:02}-{:02} {:02}:{:02}",
            d.year(),
            u8::from(d.month()),
            d.day(),
            d.hour(),
            d.minute()
        ))
    };
    local().unwrap_or_else(|| fmt_ts_utc(ts))
}

/// The old pure-UTC formatting — deterministic and timezone-free, now
/// the fallback for [`fmt_ts`] and its unit-test anchor.
pub fn fmt_ts_utc(ts: u64) -> String {
    let days = (ts / 86_400) as i64;
    let secs_of_day = ts % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

/// `204` → `"3m 24s"`, `59` → `"59s"`, `7292` → `"2h 01m"`.
pub fn fmt_duration(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "opacusr-ab-test-{name}-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn lan_hosts_learn_persist_and_lookup() {
        let path = tmp_path("lanhosts");
        let mut book = AddressBook::default();
        assert!(book.lan_hosts_for("691721284").is_empty());
        book.learn_lan_host("691721284", "192.168.2.26:54000".into());
        // Re-learning the same ID overwrites (newest wins).
        book.learn_lan_host("691721284", "192.168.2.99:54000".into());
        book.learn_lan_host("", "10.0.0.1:54000".into()); // ignored
        assert_eq!(
            book.lan_hosts_for("691721284"),
            vec!["192.168.2.99:54000".to_string()]
        );
        // Survives save/load.
        book.save_to(&path).unwrap();
        let reloaded = AddressBook::load_from(&path);
        assert_eq!(
            reloaded.lan_hosts_for("691721284"),
            vec!["192.168.2.99:54000".to_string()]
        );
        // A book written without the table (older build) loads empty.
        let legacy = "[[contacts]]\nid = \"1\"\nlabel = \"x\"\ntarget = \"1\"\n\n[[history]]\nts = 1\ntarget = \"1\"\n";
        std::fs::write(&path, legacy).unwrap();
        assert!(AddressBook::load_from(&path)
            .lan_hosts_for("691721284")
            .is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn roundtrip_save_load() {
        let path = tmp_path("roundtrip");
        let mut book = AddressBook::default();
        let id = book.upsert(
            "Home PC".into(),
            "123-456 789".into(),
            Some("wss://t/signal".into()),
        );
        book.set_favorite(&id, true);
        book.push_history(HistoryEntry {
            ts: 1_700_000_000,
            label: Some("Home PC".into()),
            target: "123456789".into(),
            outcome: Outcome::Connected,
            duration_secs: Some(204),
        });
        book.save_to(&path).unwrap();
        let loaded = AddressBook::load_from(&path);
        assert_eq!(book, loaded);
        assert_eq!(loaded.contacts()[0].target, "123-456 789");
        // The .tmp sibling must not linger after a successful save.
        assert!(!path.with_extension("toml.tmp").exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn upsert_dedupes_by_normalized_target() {
        let mut book = AddressBook::default();
        book.upsert("A".into(), "123-456 789".into(), None);
        let id2 = book.upsert("B".into(), "123456789".into(), Some("wss://x".into()));
        assert_eq!(book.contacts().len(), 1);
        let c = &book.contacts()[0];
        assert_eq!(c.id, id2);
        assert_eq!(c.label, "B");
        assert_eq!(c.endpoint.as_deref(), Some("wss://x"));
    }

    #[test]
    fn history_keeps_one_row_per_target() {
        let mut book = AddressBook::default();
        let mk = |ts: u64, target: &str, oc: Outcome| HistoryEntry {
            ts,
            label: None,
            target: target.into(),
            outcome: oc,
            duration_secs: None,
        };
        book.push_history(mk(1, "123456789", Outcome::Unknown));
        book.push_history(mk(2, "987654321", Outcome::Unknown));
        // Same id typed with spaces/dashes must count as the same target.
        book.push_history(mk(3, "123-456 789", Outcome::Connected));
        assert_eq!(book.history().len(), 2);
        assert_eq!(book.history()[0].ts, 3);
        assert_eq!(book.history()[0].outcome, Outcome::Connected);
        assert_eq!(book.history()[1].ts, 2);
        // A failed attempt still replaces the old row (last attempt wins).
        book.push_history(mk(4, "123456789", Outcome::Failed));
        assert_eq!(book.history().len(), 2);
        assert_eq!(book.history()[0].ts, 4);
        assert_eq!(book.history()[0].outcome, Outcome::Failed);
    }

    #[test]
    fn load_collapses_stored_duplicate_rows() {
        let path = tmp_path("dedupe-history");
        std::fs::write(
            &path,
            r#"
[[history]]
ts = 1_700_000_000
target = "123456789"
outcome = "connected"
duration_secs = 204

[[history]]
ts = 1_699_900_000
target = "123456789"
outcome = "connected"
duration_secs = 60

[[history]]
ts = 1_699_800_000
target = "987654321"
outcome = "failed"
"#,
        )
        .unwrap();
        let loaded = AddressBook::load_from(&path);
        assert_eq!(loaded.history().len(), 2);
        // Newest first; the older duplicate row is gone.
        assert_eq!(loaded.history()[0].ts, 1_700_000_000);
        assert_eq!(loaded.history()[1].target, "987654321");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sorted_favorites_first_then_recent() {
        let mut book = AddressBook::default();
        let a = book.upsert("A".into(), "111111111".into(), None);
        let b = book.upsert("B".into(), "222222222".into(), None);
        let c = book.upsert("C".into(), "333333333".into(), None);
        book.set_favorite(&c, true);
        book.touch_by_target("222222222"); // b is the recent one
        let order: Vec<String> = book.sorted_contacts().into_iter().map(|x| x.id).collect();
        assert_eq!(order, vec![c, b, a]);
    }

    #[test]
    fn history_is_capped_and_newest_first() {
        let mut book = AddressBook::default();
        for i in 0u64..(HISTORY_CAP as u64 + 50) {
            book.push_history(HistoryEntry {
                ts: i,
                label: None,
                target: format!("id{i}"),
                outcome: Outcome::Unknown,
                duration_secs: None,
            });
        }
        assert_eq!(book.history().len(), HISTORY_CAP);
        assert_eq!(book.history()[0].ts, HISTORY_CAP as u64 + 49);
        assert_eq!(book.history().last().unwrap().ts, 50);
        // One row per target: re-pushing an existing target collapses
        // the list entry instead of growing it (see the dedupe test).
        book.push_history(HistoryEntry {
            ts: 99_999,
            label: None,
            target: "id50".into(),
            outcome: Outcome::Unknown,
            duration_secs: None,
        });
        assert_eq!(book.history().len(), HISTORY_CAP);
        assert_eq!(book.history()[0].ts, 99_999);
    }

    #[test]
    fn mark_and_finish_history() {
        let mut book = AddressBook::default();
        book.push_history(HistoryEntry {
            ts: 42,
            label: None,
            target: "t".into(),
            outcome: Outcome::Unknown,
            duration_secs: None,
        });
        assert!(book.mark_outcome(42, Outcome::Connected));
        assert!(book.finish_history(42, Outcome::Connected, Some(65)));
        assert_eq!(book.history()[0].outcome, Outcome::Connected);
        assert_eq!(book.history()[0].duration_secs, Some(65));
        // Unknown ts is a no-op.
        assert!(!book.mark_outcome(999, Outcome::Failed));
        assert!(!book.finish_history(999, Outcome::Failed, None));
    }

    #[test]
    fn missing_and_corrupt_files_load_empty() {
        let path = tmp_path("missing");
        assert!(AddressBook::load_from(&path).contacts().is_empty());
        std::fs::write(&path, "not [valid toml ===").unwrap();
        assert!(AddressBook::load_from(&path).contacts().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remove_and_favorite() {
        let mut book = AddressBook::default();
        let id = book.upsert("A".into(), "111111111".into(), None);
        assert!(book.set_favorite(&id, true));
        assert!(book.contacts()[0].favorite);
        assert!(!book.set_favorite("nope", true));
        assert!(book.remove(&id));
        assert!(!book.remove(&id));
        assert!(book.contacts().is_empty());
    }

    #[test]
    fn rename_contact() {
        let mut book = AddressBook::default();
        let id = book.upsert("DESKTOP-XYZ123".into(), "111111111".into(), None);
        assert!(book.rename(&id, "  My laptop  "));
        assert_eq!(book.contacts()[0].label, "My laptop");
        // Renaming keeps everything else intact.
        book.set_favorite(&id, true);
        assert!(book.rename(&id, "Work rig"));
        assert_eq!(book.contacts()[0].label, "Work rig");
        assert!(book.contacts()[0].favorite);
        assert_eq!(book.contacts()[0].target, "111111111");
        // Empty/whitespace names and unknown ids are rejected.
        assert!(!book.rename(&id, "   "));
        assert_eq!(book.contacts()[0].label, "Work rig");
        assert!(!book.rename("nope", "Ghost"));
        assert!(book.contacts().iter().all(|c| c.label != "Ghost"));
    }

    #[test]
    fn fmt_helpers() {
        assert_eq!(fmt_duration(59), "59s");
        assert_eq!(fmt_duration(204), "3m 24s");
        assert_eq!(fmt_duration(7_292), "2h 01m");
        assert_eq!(fmt_ts_utc(0), "1970-01-01 00:00");
        assert_eq!(fmt_ts_utc(1_700_000_000), "2023-11-14 22:13");
        // The local rendering groups «сегодня»/«вчера»; a fresh timestamp
        // must never render as a bare foreign-UTC date.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let rendered = fmt_ts(now);
        assert!(
            rendered.starts_with("сегодня")
                || rendered.starts_with("вчера")
                || rendered.starts_with("20"),
            "local fmt_ts produced {rendered:?}"
        );
    }
}
