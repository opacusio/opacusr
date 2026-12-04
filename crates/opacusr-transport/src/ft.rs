//! Role-agnostic file-transfer engine shared by the host agent and the
//! viewer client: either side can push or receive files.
//!
//! Both directions run through the session pump: this module only keeps
//! state machines keyed by transfer id and produces/consumes `Message`s.
//! MVP transport policy: chunked, cumulative-ack, sliding window of
//! [`WINDOW`] chunks, sha256 verification on completion.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use opacusr_proto::message::*;

pub const CHUNK_SIZE: u32 = 64 * 1024;
pub const WINDOW: u64 = 8;

/// Events the session loop cares about.
#[derive(Debug, Clone)]
pub enum FtEvent {
    /// A file finished arriving (`id`, saved path, verified).
    ReceivedDone(u32, PathBuf, bool),
    /// A pushed file finished uploading.
    SentDone(u32, bool),
    /// Progress update (id, done_bytes, total_bytes).
    Progress(u32, u64, u64),
    Failed(u32, String),
}

/// Receiver state (we are the host receiving a file).
struct Incoming {
    id: u32,
    #[allow(dead_code)] // shown in UI in a later milestone
    name: String,
    size: u64,
    sha: [u8; 32],
    file: std::fs::File,
    path: PathBuf,
    next_seq: u64,
    written: u64,
    /// Out-of-order chunks held until their turn (bounded).
    buffer: std::collections::BTreeMap<u64, Vec<u8>>,
}

/// Sender state (we are pushing a file).
struct Outgoing {
    #[allow(dead_code)] // echoed back in FtComplete bookkeeping later
    id: u32,
    #[allow(dead_code)]
    path: PathBuf,
    #[allow(dead_code)]
    name: String,
    size: u64,
    #[allow(dead_code)]
    sha: [u8; 32],
    reader: std::fs::File,
    offset: u64,
    acked_seq: u64,
    sent_seq: i64,
    last_activity: std::time::Instant,
}

/// Aggregated file-transfer state for one session (both roles).
#[derive(Default)]
pub struct FtEngine {
    next_id: u32,
    incoming: HashMap<u32, Incoming>,
    outgoing: HashMap<u32, Outgoing>,
}

impl FtEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start pushing a local file to the remote side. Returns the offer to
    /// send (or an error string). The file lands flat in the remote's
    /// incoming directory — no folder position.
    pub fn start_push(&mut self, path: &Path) -> Result<Message, String> {
        self.start_push_rel(path, None)
    }

    /// Start pushing a local file that belongs to a dropped folder: `rel`
    /// is the file's path inside the folder, starting with the folder's
    /// own name (`"Docs/sub/a.txt"`), so the receiver can rebuild the
    /// tree. The receiver re-sanitizes every component — a hostile `rel`
    /// cannot escape its incoming directory.
    pub fn start_push_rel(&mut self, path: &Path, rel: Option<&str>) -> Result<Message, String> {
        let mut file = std::fs::File::open(path).map_err(|e| format!("open {path:?}: {e}"))?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        let mut sha = Sha256::new();
        let mut buf = vec![0u8; CHUNK_SIZE as usize];
        loop {
            let n = file.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
        }
        let sha: [u8; 32] = sha.finalize().into();
        let id = self.next_id;
        self.next_id += 1;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let offer = FtOffer {
            id,
            name: name.clone(),
            size,
            chunk_size: CHUNK_SIZE,
            sha256: sha,
            rel_path: rel.map(|r| r.to_string()),
        };
        file.seek(std::io::SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        self.outgoing.insert(
            id,
            Outgoing {
                id,
                path: path.to_path_buf(),
                name,
                size,
                sha,
                reader: file,
                offset: 0,
                acked_seq: 0,
                sent_seq: -1,
                last_activity: std::time::Instant::now(),
            },
        );
        Ok(Message::FtOffer(offer))
    }

    /// Feed one message; returns replies to send and events.
    /// `incoming_dir` is where accepted files are written.
    pub fn on_message(
        &mut self,
        msg: &Message,
        incoming_dir: &Path,
        auto_accept: bool,
    ) -> (Vec<Message>, Vec<FtEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        match msg {
            Message::FtOffer(offer) => {
                if !auto_accept {
                    events.push(FtEvent::Failed(
                        offer.id,
                        "auto-accept disabled; file transfer rejected".into(),
                    ));
                    out.push(Message::FtReject(FtReject {
                        id: offer.id,
                        reason: "auto-accept disabled on host".into(),
                    }));
                    return (out, events);
                }
                // Folder drops (proto v15) carry the file's position inside
                // the dropped folder; the tree is rebuilt under the
                // incoming directory. Every component is re-sanitized, so
                // even a hostile rel_path stays inside — a path that
                // sanitizes to nothing falls back to the flat name.
                // Concurrent-incoming cap: every accepted offer pins an
                // open file handle + a record until FtComplete/FtCancel;
                // an authenticated-but-hostile peer must not be able to
                // pin unbounded handles with a stream of offers.
                if self.incoming.len() >= MAX_INCOMING {
                    events.push(FtEvent::Failed(
                        offer.id,
                        "too many concurrent incoming transfers".into(),
                    ));
                    out.push(Message::FtReject(FtReject {
                        id: offer.id,
                        reason: "too many concurrent transfers on the host".into(),
                    }));
                    return (out, events);
                }
                let (dir, fname) = match offer.rel_path.as_deref().and_then(sanitize_rel) {
                    Some(mut comps) => {
                        let fname = comps.pop().unwrap_or_default();
                        let dir = if comps.is_empty() {
                            incoming_dir.to_path_buf()
                        } else {
                            incoming_dir.join(comps.iter().collect::<PathBuf>())
                        };
                        (dir, fname)
                    }
                    None => (incoming_dir.to_path_buf(), sanitize_name(&offer.name)),
                };
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    events.push(FtEvent::Failed(offer.id, format!("mkdir: {e}")));
                    return (out, events);
                }
                let path = unique_path(&dir.join(fname));
                match std::fs::File::create(&path) {
                    Ok(file) => {
                        let id = offer.id;
                        self.incoming.insert(
                            id,
                            Incoming {
                                id,
                                name: offer.name.clone(),
                                size: offer.size,
                                sha: offer.sha256,
                                file,
                                path,
                                next_seq: 0,
                                written: 0,
                                buffer: std::collections::BTreeMap::new(),
                            },
                        );
                        out.push(Message::FtAccept(FtAccept { id, offset: 0 }));
                    }
                    Err(e) => {
                        out.push(Message::FtReject(FtReject {
                            id: offer.id,
                            reason: format!("cannot create file: {e}"),
                        }));
                    }
                }
            }
            Message::FtChunk(chunk) => {
                if let Some(inc) = self.incoming.get_mut(&chunk.id) {
                    // Size guard: an honest sender never exceeds the size
                    // its own offer advertised (its read loop stops at
                    // exactly that offset). Anything past it is hostile —
                    // cancel instead of writing unbounded bytes to disk
                    // (the FtComplete verification would discard the file
                    // only AFTER the disk had already absorbed them).
                    if inc.written + chunk.data.len() as u64 > inc.size {
                        let id = inc.id;
                        events.push(FtEvent::Failed(
                            id,
                            "peer sent more data than the offer advertised".into(),
                        ));
                        out.push(Message::FtCancel(FtCancel {
                            id,
                            reason: "data exceeds the offered size".into(),
                        }));
                        self.incoming.remove(&id);
                        return (out, events);
                    }
                    if chunk.seq == inc.next_seq {
                        let write_err = std::io::Write::write_all(&mut inc.file, &chunk.data).err();
                        if let Some(e) = write_err {
                            let id = inc.id;
                            events.push(FtEvent::Failed(id, format!("write: {e}")));
                            out.push(Message::FtCancel(FtCancel {
                                id,
                                reason: "io error".into(),
                            }));
                            self.incoming.remove(&id);
                            return (out, events);
                        }
                        inc.written += chunk.data.len() as u64;
                        inc.next_seq += 1;
                        // Drain buffered successors while they line up.
                        // Each buffered chunk was size-checked at insert,
                        // but `written` has moved since — re-check before
                        // every write so the file never grows past the
                        // offered size even through the buffer.
                        while let Some(data) = inc.buffer.remove(&inc.next_seq) {
                            if inc.written + data.len() as u64 > inc.size {
                                let id = inc.id;
                                events.push(FtEvent::Failed(
                                    id,
                                    "peer sent more data than the offer advertised".into(),
                                ));
                                out.push(Message::FtCancel(FtCancel {
                                    id,
                                    reason: "data exceeds the offered size".into(),
                                }));
                                self.incoming.remove(&id);
                                return (out, events);
                            }
                            if let Err(e) = std::io::Write::write_all(&mut inc.file, &data) {
                                let id = inc.id;
                                events.push(FtEvent::Failed(id, format!("write: {e}")));
                                out.push(Message::FtCancel(FtCancel {
                                    id,
                                    reason: "io error".into(),
                                }));
                                self.incoming.remove(&id);
                                return (out, events);
                            }
                            inc.written += data.len() as u64;
                            inc.next_seq += 1;
                        }
                        out.push(Message::FtAck(FtAck {
                            id: inc.id,
                            acked_seq: inc.next_seq - 1,
                        }));
                        events.push(FtEvent::Progress(inc.id, inc.written, inc.size));
                    } else if chunk.seq > inc.next_seq {
                        // Out-of-order (possible on future unreliable
                        // channels): keep it if the buffer stays bounded.
                        if inc.buffer.len() < 64 {
                            inc.buffer.insert(chunk.seq, chunk.data.clone());
                        }
                        out.push(Message::FtAck(FtAck {
                            id: inc.id,
                            acked_seq: inc.next_seq.saturating_sub(1),
                        }));
                    }
                    // Duplicate (seq < next_seq): re-ack current position.
                    else {
                        out.push(Message::FtAck(FtAck {
                            id: inc.id,
                            acked_seq: inc.next_seq.saturating_sub(1),
                        }));
                    }
                }
            }
            Message::FtComplete(done) => {
                if let Some(inc) = self.incoming.remove(&done.id) {
                    drop(inc.file);
                    let actual = sha256_file(&inc.path);
                    let verified = actual == Some(inc.sha) && inc.written == inc.size;
                    events.push(FtEvent::ReceivedDone(inc.id, inc.path.clone(), verified));
                }
            }
            Message::FtReject(reject) => {
                // The remote refused our push: drop the local record too,
                // otherwise the sender stalls forever (no acks will ever
                // come) and a folder queue never advances.
                if self.outgoing.remove(&reject.id).is_some() {
                    events.push(FtEvent::Failed(
                        reject.id,
                        format!("rejected by remote: {}", reject.reason),
                    ));
                }
            }
            Message::FtCancel(cancel) => {
                if let Some(inc) = self.incoming.remove(&cancel.id) {
                    drop(inc.file);
                    let _ = std::fs::remove_file(&inc.path);
                    events.push(FtEvent::Failed(
                        cancel.id,
                        format!("cancelled: {}", cancel.reason),
                    ));
                }
                if let Some(outg) = self.outgoing.remove(&cancel.id) {
                    events.push(FtEvent::Failed(
                        cancel.id,
                        format!("cancelled: {}", cancel.reason),
                    ));
                    let _ = outg;
                }
            }
            Message::FtAck(ack) => {
                if let Some(outg) = self.outgoing.get_mut(&ack.id) {
                    outg.acked_seq = ack.acked_seq;
                    outg.last_activity = std::time::Instant::now();
                }
            }
            Message::FtAccept(accept) => {
                // Remote accepted our push; may resume from offset.
                if let Some(outg) = self.outgoing.get_mut(&accept.id) {
                    if accept.offset > 0 {
                        let _ = outg.reader.seek(std::io::SeekFrom::Start(accept.offset));
                        outg.offset = accept.offset;
                        outg.acked_seq = accept.offset / CHUNK_SIZE as u64;
                        outg.sent_seq = outg.acked_seq as i64 - 1;
                    }
                    // The caller calls `pump` afterwards to start sending.
                }
            }
            _ => {}
        }
        (out, events)
    }

    /// Advance all outgoing transfers (fill the sliding window). Returns
    /// messages to send.
    pub fn pump(&mut self) -> Vec<Message> {
        let mut out = Vec::new();
        let ids: Vec<u32> = self.outgoing.keys().copied().collect();
        for id in ids {
            // Fill the window with freshly read chunks.
            while let Some(outg) = self.outgoing.get_mut(&id) {
                let inflight = (outg.sent_seq + 1) as u64 - outg.acked_seq;
                if inflight >= WINDOW {
                    break;
                }
                if outg.offset >= outg.size {
                    break; // fully read (also covers empty files)
                }
                let mut buf = vec![0u8; CHUNK_SIZE as usize];
                match outg.reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        outg.offset += n as u64;
                        outg.sent_seq += 1;
                        outg.last_activity = std::time::Instant::now();
                        let seq = outg.sent_seq as u64;
                        out.push(Message::FtChunk(FtChunk { id, seq, data: buf }));
                    }
                    Err(e) => {
                        self.outgoing.remove(&id);
                        out.push(Message::FtCancel(FtCancel {
                            id,
                            reason: format!("read: {e}"),
                        }));
                        break;
                    }
                }
            }
            // Complete once the remote acked every chunk.
            let (done, size) = match self.outgoing.get(&id) {
                Some(o) => (o.offset >= o.size, o.size),
                None => continue,
            };
            if !done {
                continue;
            }
            let total_chunks = size.div_ceil(CHUNK_SIZE as u64).max(1);
            if self.outgoing.get(&id).unwrap().acked_seq + 1 >= total_chunks {
                if let Some(outg) = self.outgoing.remove(&id) {
                    let _ = outg;
                    out.push(Message::FtComplete(FtComplete { id, verified: true }));
                }
            }
        }
        out
    }

    /// True when no transfers are pending.
    pub fn is_idle(&self) -> bool {
        self.incoming.is_empty() && self.outgoing.is_empty()
    }

    /// Drop a transfer locally without telling the remote: the outgoing
    /// reader is closed and the incoming record is forgotten. Used by the
    /// session loops when the LOCAL user cancels — the FtCancel message
    /// tells the remote, but without this the local engine would keep
    /// reading chunks for a transfer nobody acks anymore.
    pub fn cancel_local(&mut self, id: u32) {
        self.incoming.remove(&id);
        self.outgoing.remove(&id);
    }

    /// Whether the given push is still active on our side. Session loops
    /// use this to detect a folder-queue member that finished, failed or
    /// was rejected — the moment it vanishes, the next queued file starts.
    pub fn has_outgoing(&self, id: u32) -> bool {
        self.outgoing.contains_key(&id)
    }
}

/// Walk a dropped folder and return every regular file as
/// `(absolute path, relative path inside the dropped folder)`. The
/// relative path starts with the folder's own name
/// (`"Docs/sub/a.txt"`), so the receiver rebuilds `RootName/…` inside
/// its incoming directory. Deterministic: entries are sorted per
/// directory. Honest bounds: symlinks are skipped (no cycles, no
/// escapes), empty subdirectories are not reproduced (only files cross
/// the wire), the walk stops at 32 levels deep and 4096 files and
/// returns what fit.
pub fn walk_folder(root: &Path) -> Result<Vec<(PathBuf, String)>, String> {
    let root_name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "folder path has no file name".to_string())?;
    let mut out = Vec::new();
    walk_rec(root, &root_name, 0, &mut out)?;
    Ok(out)
}

const WALK_MAX_DEPTH: usize = 32;
const WALK_MAX_FILES: usize = 4096;

/// How many incoming transfers may be open at once (each pins an open
/// file handle + a record until FtComplete/FtCancel). Offers past this
/// are rejected with FtReject — the honest sender retries later, the
/// hostile one stops pinning handles.
const MAX_INCOMING: usize = 8;

fn walk_rec(
    dir: &Path,
    prefix: &str,
    depth: usize,
    out: &mut Vec<(PathBuf, String)>,
) -> Result<(), String> {
    if depth > WALK_MAX_DEPTH || out.len() >= WALK_MAX_FILES {
        return Ok(());
    }
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(dir)
        .map_err(|e| format!("read {dir:?}: {e}"))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if out.len() >= WALK_MAX_FILES {
            return Ok(());
        }
        let p = e.path();
        // DirEntry::metadata does NOT follow symlinks: a symlinked
        // subdirectory is skipped, which kills cycle-escapes outright.
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            let name = e.file_name().to_string_lossy().into_owned();
            walk_rec(&p, &format!("{prefix}/{name}"), depth + 1, out)?;
        } else if md.is_file() {
            let name = e.file_name().to_string_lossy().into_owned();
            out.push((p, format!("{prefix}/{name}")));
        }
        // Symlinks, sockets, fifos: skipped on purpose.
    }
    Ok(())
}

/// Turn a peer-supplied relative path into safe components: split on
/// both separators, sanitize every component (kills `..`-tricks and
/// reserved characters), drop empties and `.`. `None` when nothing
/// survives or the tree is deeper than 32 — the receiver falls back to
/// the flat file name in that case.
fn sanitize_rel(rel: &str) -> Option<Vec<String>> {
    let comps: Vec<String> = rel
        .split(['/', '\\'])
        // Drop empties and `.` BEFORE sanitizing: an absolute or
        // Windows-style prefix must not turn into a junk directory.
        .filter(|c| !c.is_empty() && *c != ".")
        .map(sanitize_name)
        .collect();
    if comps.is_empty() || comps.len() > WALK_MAX_DEPTH {
        None
    } else {
        Some(comps)
    }
}

/// Remove path components and reserved characters from a peer-provided
/// filename.
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " ._-()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().to_string();
    let cleaned = cleaned.replace("..", "_");
    if cleaned.is_empty() {
        "file".into()
    } else {
        cleaned
    }
}

/// Append `.1`, `.2`, ... until the path does not exist.
fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned());
    for i in 1..10_000u32 {
        let candidate = match &ext {
            Some(e) => path.with_file_name(format!("{stem}.{i}.{e}")),
            None => path.with_file_name(format!("{stem}.{i}")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    path.with_file_name(format!("{stem}.overflow"))
}

pub fn sha256_file(path: &Path) -> Option<[u8; 32]> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut sha = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Some(sha.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_traversal() {
        let s = sanitize_name("../../etc/passwd");
        assert!(!s.contains('/'));
        assert!(!s.contains(".."));
        assert_eq!(sanitize_name("  report.pdf "), "report.pdf");
        assert!(!sanitize_name(" всё/со звёздочкой* ").contains('*'));
        assert_eq!(sanitize_name(""), "file");
    }

    #[test]
    fn unique_path_increments() {
        let dir = std::env::temp_dir().join(format!("opacusr-uniq-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("f.txt");
        std::fs::write(&base, b"x").unwrap();
        let u1 = unique_path(&base);
        std::fs::write(&u1, b"x").unwrap();
        let u2 = unique_path(&base);
        assert_eq!(u1.file_name().unwrap(), "f.1.txt");
        assert_eq!(u2.file_name().unwrap(), "f.2.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two engines facing each other through a message queue must complete
    /// a full upload → download round trip with matching sha256.
    #[test]
    fn engine_round_trip_both_directions() {
        let dir = std::env::temp_dir().join(format!("opacusr-ft-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Payload with a size that is NOT a multiple of the chunk size.
        let payload: Vec<u8> = (0..(CHUNK_SIZE as usize * 3 + 777))
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let src = dir.join("payload.bin");
        std::fs::write(&src, &payload).unwrap();
        let expected_sha = sha256_file(&src).unwrap();

        let mut alice = FtEngine::new(); // pushes the file
        let mut bob = FtEngine::new(); // receives it
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();

        // Alice offers; bob receives. Route messages by direction until
        // both engines go idle. FIFO per direction: the wire is reliable
        // and ordered.
        let mut to_bob = std::collections::VecDeque::from(vec![alice.start_push(&src).unwrap()]);
        let mut to_alice: std::collections::VecDeque<Message> = Default::default();
        let mut done = false;
        for _ in 0..10_000 {
            while let Some(m) = to_bob.pop_front() {
                let (replies, events) = bob.on_message(&m, &inbox, true);
                to_alice.extend(replies);
                for ev in events {
                    if let FtEvent::ReceivedDone(_, path, verified) = ev {
                        assert!(verified);
                        assert_eq!(sha256_file(&path), Some(expected_sha));
                        assert_eq!(std::fs::read(&path).unwrap(), payload);
                        done = true;
                    }
                }
            }
            while let Some(m) = to_alice.pop_front() {
                let (replies, _ev) = alice.on_message(&m, &inbox, true);
                to_bob.extend(replies);
            }
            to_bob.extend(alice.pump());
            if to_bob.is_empty() && to_alice.is_empty() {
                break;
            }
        }
        assert!(done, "transfer never completed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dropped folder walks into per-file offers carrying the position
    /// inside the folder; the receiver rebuilds the whole tree under its
    /// incoming directory (sha-verified per file).
    #[test]
    fn folder_round_trip_rebuilds_tree() {
        let dir = std::env::temp_dir().join(format!("opacusr-folder-{}", std::process::id()));
        let root = dir.join("Docs");
        let deep = root.join("sub").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap(); // honest bound: not reproduced
        std::fs::write(root.join("a.txt"), b"root file").unwrap();
        std::fs::write(root.join("sub").join("b.txt"), b"nested file").unwrap();
        // Payload NOT a multiple of the chunk size (multi-chunk, mid-tree).
        let big: Vec<u8> = (0..(CHUNK_SIZE as usize * 2 + 11))
            .map(|i| (i * 7 % 253) as u8)
            .collect();
        std::fs::write(deep.join("c.bin"), &big).unwrap();

        let files = walk_folder(&root).unwrap();
        let rels: Vec<&str> = files.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(
            rels,
            vec!["Docs/a.txt", "Docs/sub/b.txt", "Docs/sub/deep/c.bin"],
            "walk must be deterministic and root-named"
        );

        let mut alice = FtEngine::new();
        let mut bob = FtEngine::new();
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();

        // Queue semantics like the session loops: one active transfer, the
        // rest wait; each pump-completion starts the next offer.
        let mut queue: std::collections::VecDeque<(PathBuf, String)> = files.into_iter().collect();
        let mut to_bob = std::collections::VecDeque::new();
        let mut to_alice: std::collections::VecDeque<Message> = Default::default();
        let start =
            |alice: &mut FtEngine, queue: &mut std::collections::VecDeque<(PathBuf, String)>| {
                let (path, rel) = queue.pop_front()?;
                Some(alice.start_push_rel(&path, Some(&rel)).unwrap())
            };
        if let Some(offer) = start(&mut alice, &mut queue) {
            to_bob.push_back(offer);
        }
        let mut received = 0usize;
        for _ in 0..50_000 {
            while let Some(m) = to_bob.pop_front() {
                let (replies, events) = bob.on_message(&m, &inbox, true);
                to_alice.extend(replies);
                for ev in events {
                    if let FtEvent::ReceivedDone(_, path, verified) = ev {
                        assert!(verified, "sha mismatch for {}", path.display());
                        received += 1;
                    }
                }
            }
            while let Some(m) = to_alice.pop_front() {
                let (replies, _ev) = alice.on_message(&m, &inbox, true);
                to_bob.extend(replies);
            }
            for m in alice.pump() {
                if matches!(m, Message::FtComplete(_)) {
                    // Our send finished — start the next queued file.
                    if let Some(offer) = start(&mut alice, &mut queue) {
                        to_bob.push_back(offer);
                    }
                }
                to_bob.push_back(m);
            }
            if to_bob.is_empty() && to_alice.is_empty() && queue.is_empty() {
                break;
            }
        }
        assert_eq!(received, 3, "all three files must arrive");
        assert_eq!(
            std::fs::read(inbox.join("Docs/a.txt")).unwrap(),
            b"root file"
        );
        assert_eq!(
            std::fs::read(inbox.join("Docs/sub/b.txt")).unwrap(),
            b"nested file"
        );
        assert_eq!(
            std::fs::read(inbox.join("Docs/sub/deep/c.bin")).unwrap(),
            big
        );
        assert!(
            !inbox.join("Docs/empty").exists(),
            "empty dirs are not reproduced"
        );
        assert!(
            !inbox.join("a.txt").exists(),
            "no flat strays: everything lives inside Docs/"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hostile `rel_path` cannot escape the incoming directory: every
    /// component is re-sanitized on receive, traversal and absolute forms
    /// collapse into contained names, and a path that sanitizes to nothing
    /// falls back to the flat file name.
    #[test]
    fn hostile_rel_paths_stay_contained() {
        let dir = std::env::temp_dir().join(format!("opacusr-rel-{}", std::process::id()));
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();

        let cases = [
            ("../../escaped.txt", "escaped.txt"),
            ("/etc/passwd", "passwd"),
            ("..\\..\\win.txt", "win.txt"),
            ("C:/Users/x/secret", "secret"),
            ("a/./b/../c.txt", "c.txt"),
            // Empty rel sanitizes to nothing → the receiver falls back to
            // the flat offer name (the file is src-5.bin in this loop).
            ("", "src-5.bin"),
        ];
        for (i, (rel, fname)) in cases.iter().enumerate() {
            let payload = format!("case-{i}").into_bytes();
            let src = dir.join(format!("src-{i}.bin"));
            std::fs::write(&src, &payload).unwrap();
            let mut sender = FtEngine::new();
            let mut receiver = FtEngine::new();
            let offer = match sender.start_push_rel(&src, Some(rel)) {
                Ok(Message::FtOffer(o)) => o,
                other => panic!("offer failed for {rel:?}: {other:?}"),
            };
            let mut to_rx = std::collections::VecDeque::from([Message::FtOffer(offer)]);
            let mut to_tx: std::collections::VecDeque<Message> = Default::default();
            let mut landed: Option<PathBuf> = None;
            for _ in 0..5_000 {
                while let Some(m) = to_rx.pop_front() {
                    let (replies, events) = receiver.on_message(&m, &inbox, true);
                    to_tx.extend(replies);
                    for ev in events {
                        if let FtEvent::ReceivedDone(_, p, verified) = ev {
                            assert!(verified);
                            landed = Some(p);
                        }
                    }
                }
                while let Some(m) = to_tx.pop_front() {
                    let (replies, _ev) = sender.on_message(&m, &inbox, true);
                    to_rx.extend(replies);
                }
                to_rx.extend(sender.pump());
                if landed.is_some() && to_rx.is_empty() && to_tx.is_empty() {
                    break;
                }
            }
            let landed = landed.unwrap_or_else(|| panic!("transfer never landed for {rel:?}"));
            // Containment: the landed path sits inside the inbox, and its
            // tail is the sanitized name.
            assert!(
                landed.starts_with(&inbox),
                "{rel:?} escaped the inbox: {landed:?}"
            );
            assert_eq!(
                landed.file_name().unwrap().to_string_lossy(),
                *fname,
                "{rel:?} landed as {:?}",
                landed
            );
            assert_eq!(std::fs::read(&landed).unwrap(), payload);
        }
        // And nothing outside the inbox exists.
        let outside = dir.read_dir().unwrap().count();
        // dir holds: inbox, src-0..5 — exactly 7 entries.
        assert_eq!(outside, 7, "files escaped the inbox directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The local cancel closes the transfer record immediately: the engine
    /// goes idle even though the remote never answered.
    #[test]
    fn cancel_local_drops_the_record() {
        let dir = std::env::temp_dir().join(format!("opacusr-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("f.bin");
        std::fs::write(&src, vec![0u8; 4096]).unwrap();
        let mut engine = FtEngine::new();
        assert!(matches!(engine.start_push(&src), Ok(Message::FtOffer(_))));
        assert!(!engine.is_idle());
        engine.cancel_local(0);
        assert!(engine.is_idle());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn hostile_offer(id: u32, size: u64) -> Message {
        Message::FtOffer(FtOffer {
            id,
            name: format!("hostile-{id}.bin"),
            size,
            chunk_size: 4096,
            sha256: [0xAB; 32],
            rel_path: None,
        })
    }

    /// A peer that streams past the size its own offer advertised gets
    /// cancelled instead of writing unbounded bytes to disk — the guard
    /// fires both on the direct in-order path and through the
    /// out-of-order buffer (a chunk accepted at insert time can overflow
    /// once `written` has moved past it).
    #[test]
    fn chunks_beyond_the_offered_size_cancel_the_transfer() {
        let dir = std::env::temp_dir().join(format!("opacusr-oversize-{}", std::process::id()));
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let mut rx = FtEngine::new();

        // In-order overflow: 4 offered, chunk 0 exactly fits, chunk 1
        // overflows by one byte → cancel, record dropped.
        let (replies, _) = rx.on_message(&hostile_offer(701, 4), &inbox, true);
        assert!(matches!(
            replies[0],
            Message::FtAccept(FtAccept { id: 701, .. })
        ));
        let (replies, events) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 701,
                seq: 0,
                data: vec![0u8; 4],
            }),
            &inbox,
            true,
        );
        assert!(
            matches!(replies[0], Message::FtAck(_)),
            "the fitting chunk acks"
        );
        assert!(
            matches!(events[..], [FtEvent::Progress(701, 4, 4)]),
            "progress, no failure"
        );
        let (replies, events) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 701,
                seq: 1,
                data: vec![1u8; 1],
            }),
            &inbox,
            true,
        );
        assert!(
            matches!(replies[0], Message::FtCancel(FtCancel { id: 701, .. })),
            "the overflowing chunk is cancelled"
        );
        assert!(events.iter().any(|e| matches!(e, FtEvent::Failed(701, _))));
        // The record is gone: further chunks for the dead id are ignored.
        let (replies, _) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 701,
                seq: 2,
                data: vec![2u8; 1],
            }),
            &inbox,
            true,
        );
        assert!(replies.is_empty());
        assert!(rx.is_idle());

        // Overflow through the buffer: 6 offered; seq 1 (3 bytes) buffers
        // while written is 0, then seq 0 (5 bytes) writes past — the drain
        // must re-check before writing the buffered chunk.
        let (replies, _) = rx.on_message(&hostile_offer(702, 6), &inbox, true);
        assert!(matches!(
            replies[0],
            Message::FtAccept(FtAccept { id: 702, .. })
        ));
        let (replies, _) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 702,
                seq: 1,
                data: vec![0u8; 3],
            }),
            &inbox,
            true,
        );
        // Out-of-order: re-ack of the current position, nothing cancelled.
        assert!(matches!(replies[0], Message::FtAck(_)));
        let (replies, events) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 702,
                seq: 0,
                data: vec![1u8; 5],
            }),
            &inbox,
            true,
        );
        assert!(
            matches!(replies[0], Message::FtCancel(FtCancel { id: 702, .. })),
            "the buffer drain must not push the file past the offered size"
        );
        assert!(events.iter().any(|e| matches!(e, FtEvent::Failed(702, _))));
        assert!(rx.is_idle());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent incoming transfers are capped: every accepted offer
    /// pins an open file handle until completion, so a hostile stream of
    /// offers must not pin unbounded handles. Offers past the cap get an
    /// FtReject, the already-accepted ones keep working.
    #[test]
    fn concurrent_incoming_offers_are_capped() {
        let dir = std::env::temp_dir().join(format!("opacusr-incoming-cap-{}", std::process::id()));
        let inbox = dir.join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let mut rx = FtEngine::new();

        for id in 0..MAX_INCOMING {
            let (replies, _) = rx.on_message(&hostile_offer(id as u32, 16), &inbox, true);
            assert!(
                matches!(replies[0], Message::FtAccept(_)),
                "offer {id} must be accepted (slot {id} of {MAX_INCOMING})"
            );
        }
        // One past the cap: rejected, no record created.
        let (replies, events) = rx.on_message(&hostile_offer(9_999, 16), &inbox, true);
        assert!(
            matches!(replies[0], Message::FtReject(FtReject { id: 9_999, .. })),
            "the offer past the cap is rejected"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, FtEvent::Failed(9_999, _))));
        // The engine still answers for the accepted transfers: chunk 0 of
        // slot 0 writes and acks normally.
        let (replies, _) = rx.on_message(
            &Message::FtChunk(FtChunk {
                id: 0,
                seq: 0,
                data: vec![7u8; 16],
            }),
            &inbox,
            true,
        );
        assert!(matches!(replies[0], Message::FtAck(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
