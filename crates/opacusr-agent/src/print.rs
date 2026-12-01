//! Host-side print-spool watcher — the producer end of the protocol
//! print channel (proto v12, M1 «Printing»).
//!
//! The spool directory (`print_spool_dir`, default `~/OpacusR-Print`) is
//! the channel's entry point on the host: printable documents (`.pdf`,
//! `.png`) dropped there — by hand, by a print-to-PDF queue, or by the
//! per-platform virtual printers (`opacusr-agent printer install`, see
//! [`crate::printer`]) — are offered to the connected viewer and, after
//! its explicit accept, streamed as `PrintChunk`s and printed on the
//! viewer's local printer.
//!
//! Policy (mirrors the spool semantics):
//! * files are picked up only after two consecutive stable scans (growing
//!   files — a queue still writing — are left alone);
//! * a candidate is **claimed** by an atomic rename so parallel sessions
//!   can never offer the same document twice;
//! * a job is consumed (spool file deleted) ONLY on a delivered verdict
//!   (`PrintResult { ok = true }`); every failure path — refusal, viewer
//!   without a printer, timeout, transport error — releases the file
//!   back into the spool untouched (delete it manually to stop
//!   re-offers);
//! * documents above [`opacusr_transport::print::MAX_DOC_BYTES`] are
//!   never offered (warned once per name per session).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use opacusr_proto::message::{PrintFormat, PrintOffer};
use opacusr_proto::Message;
use opacusr_transport::print::{doc_format_from_name, MAX_DOC_BYTES, PRINT_CHUNK_SIZE};

use crate::session::HostEvent;

/// Spool scan cadence.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Consecutive stable scans (equal size) before a file is offered —
/// protects against reading a queue that is still writing.
const STABLE_SCANS: u32 = 2;
/// Give the viewer's user this long to answer the prompt (accept/refuse)
/// before the job is cancelled and the file released.
const OFFER_TIMEOUT: Duration = Duration::from_secs(120);
/// Printing is slow (the Windows print verb opens a dialog the user must
/// click): the final `PrintResult` gets a generous window.
const RESULT_TIMEOUT: Duration = Duration::from_secs(600);
/// After a job ends WITHOUT delivery (refusal, failure, cancel, timeout)
/// the document waits this long before it is offered again: the file
/// stays in the spool by design, but an instant re-offer would spam the
/// viewer with prompts every scan cycle. Different sessions (viewers)
/// are not affected — the cooldown is per-watcher.
const REFUSAL_COOLDOWN: Duration = Duration::from_secs(30);

/// Viewer → host replies routed to the watcher by the session loop.
#[derive(Debug)]
pub enum PrintReply {
    Accept(u32),
    Result(opacusr_proto::message::PrintResult),
    Cancel(opacusr_proto::message::PrintCancel),
}

/// One spool document ready to be offered.
struct SpoolDoc {
    name: String,
    claimed: PathBuf,
    size: u64,
    sha256: [u8; 32],
    format: PrintFormat,
}

/// Claim a spool entry by an atomic rename (`.<name>.opacusr-claim-<pid>`):
/// the winner streams it, a racing session sees `None` and moves on.
/// `None` also when the file vanished between the scan and the claim.
fn claim(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let claimed = path.with_file_name(format!(".{name}.opacusr-claim-{}", std::process::id()));
    std::fs::rename(path, &claimed).ok()?;
    Some(claimed)
}

/// Put a claimed file back into the spool (best-effort; a lost release
/// only means the document waits under its claim name until deleted).
fn release(claimed: &Path) {
    let suffix = format!(".opacusr-claim-{}", std::process::id());
    if let Some(stem) = claimed.file_name().and_then(|n| n.to_str()) {
        let stem = stem.strip_prefix('.').unwrap_or(stem);
        let stem = stem.strip_suffix(&suffix).unwrap_or(stem);
        let original = claimed.with_file_name(stem);
        let _ = std::fs::rename(claimed, &original);
    }
}

/// Job delivered: the claimed copy goes away.
fn discard(claimed: &Path) {
    let _ = std::fs::remove_file(claimed);
}

/// Recover stale claims left behind by sessions that died mid-job
/// (crash, kill): hidden `.<name>.opacusr-claim-<pid>` entries go back
/// under their original names so the normal scan offers them again.
/// A live session's claim survives this on Windows (rename of an open
/// file fails) and is harmless on Unix (the streaming fd keeps working;
/// the final discard removes the renamed path).
fn recover_stale_claims(dir: &Path) {
    const MARKER: &str = ".opacusr-claim-";
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with('.') {
            continue;
        }
        let Some(pos) = name.find(MARKER) else {
            continue;
        };
        let original = &name[1..pos]; // strip the leading '.'
        if original.is_empty() {
            continue;
        }
        let target = path.with_file_name(original);
        let _ = std::fs::rename(path, target);
    }
}

/// Read + hash a claimed document. `None` = unreadable, unknown format
/// or over the wire cap (the caller warns once and leaves the claim on
/// the disk for manual cleanup).
fn build_doc(name: &str, claimed: &Path) -> Option<SpoolDoc> {
    let format = doc_format_from_name(name)?;
    let meta = std::fs::metadata(claimed).ok()?;
    let size = meta.len();
    if size == 0 || size > MAX_DOC_BYTES {
        return None;
    }
    let mut f = std::fs::File::open(claimed).ok()?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut f, &mut hasher).ok()?;
    Some(SpoolDoc {
        name: name.to_string(),
        claimed: claimed.to_path_buf(),
        size,
        sha256: hasher.finalize().into(),
        format,
    })
}

/// One per-session watcher: scans `dir`, offers stable documents to the
/// viewer (via `out` into the session pump) and drives each job to a
/// verdict using the replies forwarded from the inbound path. Exits when
/// the session ends (the reply channel closes / the outbound send fails),
/// releasing any claimed document back into the spool.
pub async fn run_spool_watcher(
    dir: PathBuf,
    out: mpsc::UnboundedSender<Message>,
    mut replies: mpsc::UnboundedReceiver<PrintReply>,
    events: mpsc::UnboundedSender<HostEvent>,
) {
    let notice = |events: &mpsc::UnboundedSender<HostEvent>, text: String| {
        let _ = events.send(HostEvent::Notice(format!("print: {text}")));
    };

    if std::fs::create_dir_all(&dir).is_err() {
        notice(
            &events,
            format!(
                "spool dir {} cannot be created — channel off",
                dir.display()
            ),
        );
        return;
    }
    recover_stale_claims(&dir);

    let mut next_id: u32 = 1;
    // File → (last size, stable scans) — files must look finished before
    // they are offered.
    let mut stability: HashMap<PathBuf, (u64, u32)> = HashMap::new();
    // Document names that just failed a job — not re-offered until the
    // cooldown expires (release-then-instant-re-offer would spam).
    let mut cooldown: HashMap<String, std::time::Instant> = HashMap::new();
    // Warn-once names (unsupported format / oversize) — never re-warn on
    // every scan of the same stubborn file.
    let mut warned: HashSet<String> = HashSet::new();

    loop {
        // Drain stale replies from finished jobs — the reply for the job
        // being driven below arrives through await_reply.
        while replies.try_recv().is_ok() {}

        // Scan step: rebuild the stability map from what exists now.
        let mut candidates: Vec<PathBuf> = Vec::new();
        let mut fresh: HashMap<PathBuf, (u64, u32)> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let name = match path.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n.to_string(),
                    None => continue,
                };
                if cooldown
                    .get(&name)
                    .is_some_and(|until| *until > std::time::Instant::now())
                {
                    continue;
                }
                match doc_format_from_name(&name) {
                    Some(_) => {}
                    None => {
                        // Claimed copies (hidden) and unknown formats land
                        // here; only real documents deserve a warning.
                        if !name.starts_with('.') && warned.insert(name.clone()) {
                            notice(
                                &events,
                                format!(
                                    "spool: «{name}» is not a .pdf/.png document — left in place"
                                ),
                            );
                        }
                        continue;
                    }
                }
                let size = meta.len();
                let stable = match stability.get(&path) {
                    Some((prev, n)) if *prev == size => n + 1,
                    _ => 1,
                };
                fresh.insert(path.clone(), (size, stable));
                if stable >= STABLE_SCANS {
                    candidates.push(path);
                }
            }
            stability = fresh;
        } else {
            // A vanished spool dir: nothing stable this round.
            stability.clear();
        }

        for path in candidates {
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n.to_string(),
                None => continue,
            };
            let Some(claimed) = claim(&path) else {
                continue; // raced away (another session claimed it)
            };
            let Some(doc) = build_doc(&name, &claimed) else {
                if warned.insert(name.clone()) {
                    notice(
                        &events,
                        format!(
                            "spool: «{name}» is empty or over the {MAX_DOC_BYTES}-byte cap — not offered"
                        ),
                    );
                }
                release(&claimed);
                cooldown.insert(name, std::time::Instant::now() + REFUSAL_COOLDOWN);
                continue;
            };
            let id = next_id;
            next_id = next_id.wrapping_add(1).max(1);

            let offer = PrintOffer {
                id,
                name: doc.name.clone(),
                format: doc.format,
                size: doc.size,
                chunk_size: PRINT_CHUNK_SIZE,
                sha256: doc.sha256,
            };
            if out.send(Message::PrintOffer(offer)).is_err() {
                release(&claimed);
                return; // session pump gone
            }
            match await_reply(&mut replies, id, OFFER_TIMEOUT).await {
                Reply::Accept => {
                    if stream_doc(&doc, id, &out).await.is_err() {
                        release(&claimed);
                        return;
                    }
                    match await_reply(&mut replies, id, RESULT_TIMEOUT).await {
                        Reply::Result(r) if r.ok => {
                            discard(&claimed);
                            notice(
                                &events,
                                match &r.printer {
                                    Some(p) => format!("«{}» printed on viewer's «{p}»", doc.name),
                                    None => format!(
                                        "«{}» printed on the viewer's default printer",
                                        doc.name
                                    ),
                                },
                            );
                        }
                        Reply::Result(r) => {
                            release(&claimed);
                            cooldown.insert(
                                doc.name.clone(),
                                std::time::Instant::now() + REFUSAL_COOLDOWN,
                            );
                            notice(
                                &events,
                                format!(
                                    "«{}» not printed ({}): the file stays in the spool — delete it to stop re-offers",
                                    doc.name,
                                    r.error.as_deref().unwrap_or("failed")
                                ),
                            );
                        }
                        Reply::Cancel(_) | Reply::Timeout | Reply::Accept => {
                            // (A replayed accept at result-time is a
                            // protocol slip — same recovery as a
                            // timeout: cancel, release, move on.)
                            let _ = out.send(Message::PrintCancel(
                                opacusr_proto::message::PrintCancel {
                                    id,
                                    reason: "no print result — job aborted".into(),
                                },
                            ));
                            release(&claimed);
                            cooldown.insert(
                                doc.name.clone(),
                                std::time::Instant::now() + REFUSAL_COOLDOWN,
                            );
                            notice(&events, format!("«{}» timed out — released", doc.name));
                        }
                        Reply::Gone => {
                            release(&claimed);
                            return;
                        }
                    }
                }
                Reply::Result(r) => {
                    // Refused before accepting (or failed to assemble).
                    release(&claimed);
                    cooldown.insert(
                        doc.name.clone(),
                        std::time::Instant::now() + REFUSAL_COOLDOWN,
                    );
                    notice(
                        &events,
                        format!(
                            "«{}» refused ({}): the file stays in the spool",
                            doc.name,
                            r.error.as_deref().unwrap_or("refused")
                        ),
                    );
                }
                Reply::Cancel(c) => {
                    release(&claimed);
                    cooldown.insert(
                        doc.name.clone(),
                        std::time::Instant::now() + REFUSAL_COOLDOWN,
                    );
                    notice(
                        &events,
                        format!("«{}» cancelled by the viewer: {}", doc.name, c.reason),
                    );
                }
                Reply::Timeout => {
                    let _ = out.send(Message::PrintCancel(opacusr_proto::message::PrintCancel {
                        id,
                        reason: "offer timed out".into(),
                    }));
                    release(&claimed);
                    cooldown.insert(
                        doc.name.clone(),
                        std::time::Instant::now() + REFUSAL_COOLDOWN,
                    );
                    notice(
                        &events,
                        format!("«{}» was never answered (120 s) — released", doc.name),
                    );
                }
                Reply::Gone => {
                    release(&claimed);
                    return;
                }
            }
        }

        // Idle wait, interruptible by replies (session end) — drained
        // replies for a job that is no longer running are dropped above
        // at the next loop iteration.
        tokio::select! {
            r = replies.recv() => {
                match r {
                    Some(_) => continue, // handled next iteration
                    None => return,      // session loop dropped the sender
                }
            }
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

enum Reply {
    Accept,
    Result(opacusr_proto::message::PrintResult),
    Cancel(opacusr_proto::message::PrintCancel),
    Timeout,
    /// Reply channel closed (session over).
    Gone,
}

/// Wait for a reply belonging to `id`; foreign ids are ignored (stale
/// traffic from an earlier job), the deadline aborts the wait.
async fn await_reply(
    replies: &mut mpsc::UnboundedReceiver<PrintReply>,
    id: u32,
    timeout: Duration,
) -> Reply {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Reply::Timeout;
        }
        match tokio::time::timeout(left, replies.recv()).await {
            Ok(Some(PrintReply::Accept(a))) if a == id => return Reply::Accept,
            Ok(Some(PrintReply::Result(r))) if r.id == id => return Reply::Result(r),
            Ok(Some(PrintReply::Cancel(c))) if c.id == id => return Reply::Cancel(c),
            Ok(Some(_)) => continue, // stale id from a finished job
            Ok(None) => return Reply::Gone,
            Err(_) => return Reply::Timeout,
        }
    }
}

/// Stream the claimed document as `PrintChunk`s (0-based, strict order;
/// the transport is reliable + ordered so no ack window is needed).
async fn stream_doc(
    doc: &SpoolDoc,
    id: u32,
    out: &mpsc::UnboundedSender<Message>,
) -> Result<(), ()> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(&doc.claimed).await.map_err(|_| ())?;
    let mut seq: u64 = 0;
    let mut buf = vec![0u8; PRINT_CHUNK_SIZE as usize];
    loop {
        let n = f.read(&mut buf).await.map_err(|_| ())?;
        if n == 0 {
            break;
        }
        out.send(Message::PrintChunk(opacusr_proto::message::PrintChunk {
            id,
            seq,
            data: buf[..n].to_vec(),
        }))
        .map_err(|_| ())?;
        seq += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("opacusr-print-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn claim_moves_release_restores_discard_removes() {
        let dir = tmpdir("claim");
        let file = dir.join("report.pdf");
        fs::write(&file, b"%PDF-1.4 test").unwrap();

        let claimed = claim(&file).expect("claim");
        assert!(!file.exists(), "source moved away");
        assert!(claimed.exists());
        assert!(claimed
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap()
            .starts_with(".report.pdf.opacusr-claim-"));

        release(&claimed);
        assert!(file.exists(), "released back under the original name");
        assert!(!claimed.exists());

        let claimed = claim(&file).unwrap();
        discard(&claimed);
        assert!(!file.exists());
        assert!(!claimed.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_of_a_vanished_file_is_none() {
        let dir = tmpdir("vanish");
        assert!(claim(&dir.join("ghost.pdf")).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_doc_hashes_and_filters() {
        let dir = tmpdir("build");
        let file = dir.join("doc.pdf");
        fs::write(&file, b"12345").unwrap();
        let claimed = claim(&file).unwrap();
        let doc = build_doc("doc.pdf", &claimed).expect("pdf builds");
        assert_eq!(doc.size, 5);
        assert_eq!(doc.format, PrintFormat::Pdf);
        let expected: [u8; 32] = Sha256::digest(b"12345").into();
        assert_eq!(doc.sha256, expected);

        // Unknown extension → None (never offered).
        fs::write(dir.join("notes.txt"), b"hello").unwrap();
        assert!(doc_format_from_name("notes.txt").is_none());
        // Empty file → None.
        let empty = dir.join("empty.pdf");
        fs::write(&empty, b"").unwrap();
        let claimed_empty = claim(&empty).unwrap();
        assert!(build_doc("empty.pdf", &claimed_empty).is_none());
        release(&claimed_empty);
        // Oversize → None (cap enforced before any hashing? no — by size
        // from metadata, before reading the body).
        let big = dir.join("big.pdf");
        fs::write(&big, vec![0u8; (MAX_DOC_BYTES + 1) as usize]).unwrap();
        let claimed_big = claim(&big).unwrap();
        assert!(build_doc("big.pdf", &claimed_big).is_none());
        release(&claimed_big);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watcher_offers_consumes_and_releases() {
        // Full happy path: stable file → offer → accept → chunks →
        // result ok → file consumed; refusal → file released.
        let dir = tmpdir("watcher");
        let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let (r_tx, r_rx) = mpsc::unbounded_channel::<PrintReply>();
        let (ev, mut ev_rx) = mpsc::unbounded_channel::<HostEvent>();

        let handle = tokio::spawn(run_spool_watcher(dir.clone(), out, r_rx, ev));

        // Plant a document and let it stabilize (two scans).
        let file = dir.join("task.pdf");
        fs::write(&file, b"%PDF-happy-path").unwrap();
        // Answer the offer with an accept, then a success result.
        let mut offer = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            while let Ok(m) = out_rx.try_recv() {
                if let Message::PrintOffer(o) = m {
                    offer = Some(o);
                }
            }
            if offer.is_some() {
                break;
            }
        }
        let offer = offer.expect("offer arrived after stabilization");
        assert_eq!(offer.name, "task.pdf");
        assert_eq!(offer.size, b"%PDF-happy-path".len() as u64);
        assert_eq!(offer.chunk_size, PRINT_CHUNK_SIZE);
        r_tx.send(PrintReply::Accept(offer.id)).unwrap();

        // Collect the chunks the watcher streams after the accept.
        let mut got = Vec::new();
        let mut seqs = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut done = false;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            while let Ok(m) = out_rx.try_recv() {
                if let Message::PrintChunk(c) = m {
                    assert_eq!(c.id, offer.id);
                    seqs.push(c.seq);
                    got.extend_from_slice(&c.data);
                }
            }
            if !got.is_empty() && got.len() == offer.size as usize {
                done = true;
                break;
            }
        }
        assert!(done, "all chunks streamed");
        assert_eq!(got, b"%PDF-happy-path".to_vec());
        assert!(seqs.iter().enumerate().all(|(i, s)| *s == i as u64));
        r_tx.send(PrintReply::Result(opacusr_proto::message::PrintResult {
            id: offer.id,
            ok: true,
            printer: Some("HP-Test".to_string()),
            error: None,
        }))
        .unwrap();

        // The watcher consumes the delivered document.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && file.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!file.exists(), "delivered job consumed from the spool");

        // Refusal path: a second document stays in the spool.
        let file2 = dir.join("second.png");
        fs::write(&file2, vec![137, 80, 78, 71, 1, 2, 3]).unwrap();
        let mut offer2 = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
            while let Ok(m) = out_rx.try_recv() {
                if let Message::PrintOffer(o) = m {
                    offer2 = Some(o);
                }
            }
            if offer2.is_some() {
                break;
            }
        }
        let offer2 = offer2.expect("second offer");
        assert_eq!(offer2.format, PrintFormat::Png);
        r_tx.send(PrintReply::Result(opacusr_proto::message::PrintResult {
            id: offer2.id,
            ok: false,
            printer: None,
            error: Some("refused by user".to_string()),
        }))
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !file2.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(file2.exists(), "refused job released back into the spool");

        // Notices reached the session.
        handle.abort();
        let _ = ev_rx.recv().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
