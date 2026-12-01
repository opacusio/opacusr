//! Viewer-side print-job assembly for the protocol print channel (proto
//! v12): the host offers a document ([`opacusr_proto::message::PrintOffer`])
//! and streams it as ordered [`PrintChunk`]s over the reliable Control
//! channel. This module reassembles the stream into a temp file, enforces
//! the declared order/total and verifies the SHA-256 offer digest before
//! the document is allowed anywhere near the local print system.
//!
//! Unlike the file-transfer engine ([`crate::ft`]) there is no resume and
//! no ack window: the transport is reliable + ordered, print jobs are
//! bounded (the host refuses to offer documents above [`MAX_DOC_BYTES`]),
//! and the flow is offer → accept → chunks → result. Out-of-order or
//! oversized chunks are protocol bugs on a reliable channel and abort the
//! job with a clear error.

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use opacusr_proto::message::PrintFormat;

/// Wire chunk size for print documents (same scale as the file-transfer
/// chunks; well under the transport frame limit).
pub const PRINT_CHUNK_SIZE: u32 = 64 * 1024;

/// Hard cap for one print document, enforced on BOTH sides. The host
/// never offers bigger files; the viewer refuses bigger offers outright.
/// A 100 MiB PDF is far past anything a remote-desktop print flow should
/// carry, and the cap bounds the temp-file/window pressure of a hostile
/// offer.
pub const MAX_DOC_BYTES: u64 = 100 * 1024 * 1024;

/// Document format from a spool file name (extension only, lowercased).
/// `None` = the file is not a printable document (the spool watcher
/// leaves it alone). The name must be a bare file name — anything with a
/// directory component is not a spool entry.
pub fn doc_format_from_name(name: &str) -> Option<PrintFormat> {
    if name.is_empty()
        || name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".pdf") {
        Some(PrintFormat::Pdf)
    } else if lower.ends_with(".png") {
        Some(PrintFormat::Png)
    } else {
        None
    }
}

/// Assembles one print document from ordered chunks (viewer side).
///
/// The partial document lives at
/// `<temp>/opacusr-print-<id>-<name>` — the extension of `name` is
/// preserved on purpose: the Windows print verb dispatches by file
/// association. On [`PrintAssembler::finish`] the SHA-256 digest from the
/// offer is verified against the assembled bytes; a mismatch deletes the
/// temp file and fails the job.
#[derive(Debug)]
pub struct PrintAssembler {
    id: u32,
    name: String,
    size: u64,
    sha256: [u8; 32],
    path: PathBuf,
    file: Option<std::fs::File>,
    next_seq: u64,
    written: u64,
    /// Set by [`PrintAssembler::finish`]: the assembled file now belongs
    /// to the print dispatcher and must survive the assembler's Drop.
    finished: bool,
}

impl PrintAssembler {
    /// Start assembling the document described by `name`/`size`/`sha256`
    /// (all from the verified offer; `id` names the temp file). Rejects
    /// offers past [`MAX_DOC_BYTES`] and names that are not bare file
    /// names (they become temp-file path components).
    pub fn new(id: u32, name: &str, size: u64, sha256: [u8; 32]) -> Result<Self, String> {
        if size == 0 {
            return Err("empty document".into());
        }
        if size > MAX_DOC_BYTES {
            return Err(format!(
                "document too large: {size} bytes (limit {MAX_DOC_BYTES})"
            ));
        }
        if name.is_empty()
            || name.starts_with('.')
            || name.contains('/')
            || name.contains('\\')
            || name.contains("..")
        {
            return Err(format!("unsafe document name: {name:?}"));
        }
        let path = std::env::temp_dir().join(format!("opacusr-print-{id}-{name}"));
        Ok(Self {
            id,
            name: name.to_string(),
            size,
            sha256,
            path,
            file: None,
            next_seq: 0,
            written: 0,
            finished: false,
        })
    }

    /// Offer metadata the job state machine needs while the transfer is
    /// in flight.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Temp path of the partial document (exists after the first chunk).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Push one ordered chunk. `Ok(true)` = the declared size is reached
    /// and the job may [`PrintAssembler::finish`]. Strict ordering: any
    /// gap or replay is an error (the transport is reliable + ordered).
    pub fn push(&mut self, seq: u64, data: &[u8]) -> Result<bool, String> {
        if self.file.is_none() {
            let f = std::fs::File::create(&self.path)
                .map_err(|e| format!("create {}: {e}", self.path.display()))?;
            self.file = Some(f);
        }
        if seq != self.next_seq {
            return Err(format!(
                "chunk out of order: got seq {seq}, expected {}",
                self.next_seq
            ));
        }
        self.next_seq += 1;
        self.written += data.len() as u64;
        if self.written > self.size {
            return Err(format!(
                "document over size: {} bytes sent, offer declared {}",
                self.written, self.size
            ));
        }
        if !data.is_empty() {
            let f = self.file.as_mut().expect("file created above");
            f.write_all(data)
                .map_err(|e| format!("write {}: {e}", self.path.display()))?;
        }
        Ok(self.written == self.size)
    }

    /// All chunks received: close the file, verify the SHA-256 digest and
    /// return the temp path for the local print dispatch. On a digest
    /// mismatch the temp file is deleted and an error is returned.
    pub fn finish(mut self) -> Result<PathBuf, String> {
        if self.written != self.size {
            return Err(format!(
                "incomplete document: {}/{} bytes",
                self.written, self.size
            ));
        }
        if let Some(f) = self.file.take() {
            f.sync_all()
                .map_err(|e| format!("sync {}: {e}", self.path.display()))?;
        }
        let mut hasher = Sha256::new();
        let mut f = std::fs::File::open(&self.path)
            .map_err(|e| format!("reopen {}: {e}", self.path.display()))?;
        std::io::copy(&mut f, &mut hasher)
            .map_err(|e| format!("hash {}: {e}", self.path.display()))?;
        let got: [u8; 32] = hasher.finalize().into();
        if got != self.sha256 {
            self.finished = true; // the mismatch branch deleted it below
            let _ = std::fs::remove_file(&self.path);
            return Err("sha256 mismatch: document corrupted in transit".into());
        }
        self.finished = true;
        Ok(self.path.clone())
    }

    /// Abort the job: drop the partial temp file (best-effort).
    pub fn cancel(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for PrintAssembler {
    fn drop(&mut self) {
        self.file = None;
        // A finished assembler must NOT delete its file (the dispatcher
        // owns it now); a dropped partial or failed one should.
        if !self.finished {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opacusr_proto::message::PrintFormat;

    fn sha(data: &[u8]) -> [u8; 32] {
        Sha256::digest(data).into()
    }

    fn unique_id() -> u32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(1);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn doc_format_by_extension() {
        assert_eq!(doc_format_from_name("report.pdf"), Some(PrintFormat::Pdf));
        assert_eq!(doc_format_from_name("Report.PDF"), Some(PrintFormat::Pdf));
        assert_eq!(doc_format_from_name("shot.png"), Some(PrintFormat::Png));
        assert_eq!(doc_format_from_name("doc.odc"), None);
        assert_eq!(doc_format_from_name("noext"), None);
        assert_eq!(doc_format_from_name(".hidden.pdf"), None);
        assert_eq!(doc_format_from_name("dir/report.pdf"), None);
        assert_eq!(doc_format_from_name("dir\\report.pdf"), None);
        assert_eq!(doc_format_from_name("..\\report.pdf"), None);
        assert_eq!(doc_format_from_name(""), None);
    }

    #[test]
    fn assembler_round_trips_a_document() {
        let doc: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let mut a = PrintAssembler::new(unique_id(), "report.pdf", doc.len() as u64, sha(&doc))
            .expect("offer in range");
        let chunk = PRINT_CHUNK_SIZE as usize;
        let mut done = false;
        for (seq, piece) in doc.chunks(chunk).enumerate() {
            done = a.push(seq as u64, piece).expect("ordered chunk accepted");
            if piece.len() < chunk {
                assert!(done, "last chunk completes");
            } else {
                assert!(!done, "full chunk does not complete");
            }
        }
        assert!(done);
        let path = a.finish().expect("sha verified");
        let back = std::fs::read(&path).expect("read back");
        assert_eq!(back, doc);
        // The dispatcher owns the file now: finish() must have left it.
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn assembler_rejects_gaps_and_oversize() {
        let doc = vec![7u8; 500];
        let mut a = PrintAssembler::new(unique_id(), "g.pdf", doc.len() as u64, sha(&doc)).unwrap();
        a.push(0, &doc[..100]).unwrap();
        let err = a.push(5, &doc[100..200]).expect_err("gap is fatal");
        assert!(err.contains("out of order"), "{err}");
        a.cancel();

        let mut b = PrintAssembler::new(unique_id(), "o.pdf", 100, sha(&doc)).unwrap();
        let err = b.push(0, &doc).expect_err("over the declared size");
        assert!(err.contains("over size"), "{err}");
    }

    #[test]
    fn assembler_verifies_the_digest_and_cleans_up() {
        let doc = vec![1u8, 2, 3, 4];
        let wrong = sha(&[9, 9, 9, 9]);
        let mut a = PrintAssembler::new(unique_id(), "bad.pdf", doc.len() as u64, wrong).unwrap();
        a.push(0, &doc).unwrap();
        let path = a.path().to_path_buf();
        let err = a.finish().expect_err("digest mismatch");
        assert!(err.contains("sha256 mismatch"), "{err}");
        assert!(!path.exists(), "corrupted temp file deleted");

        // Incomplete transfer: dropped partials leave nothing behind.
        let mut b = PrintAssembler::new(unique_id(), "part.pdf", 10, sha(&doc)).unwrap();
        b.push(0, &doc).unwrap();
        let p2 = b.path().to_path_buf();
        assert!(p2.exists());
        drop(b);
        assert!(!p2.exists(), "partial temp file removed on drop");
    }

    #[test]
    fn assembler_rejects_unsafe_names_and_empty_docs() {
        let err = PrintAssembler::new(1, "../evil.pdf", 10, [0; 32]).expect_err("path escape");
        assert!(err.contains("unsafe document name"), "{err}");
        let err = PrintAssembler::new(1, "x.pdf", 0, [0; 32]).expect_err("empty doc");
        assert!(err.contains("empty document"), "{err}");
        let err = PrintAssembler::new(1, "big.pdf", MAX_DOC_BYTES + 1, [0; 32])
            .expect_err("over the cap");
        assert!(err.contains("too large"), "{err}");
    }
}
