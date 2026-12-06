//! Local print dispatch for received documents (the protocol print
//! channel, proto v12) — the same OS hand-off the v1 frame print uses:
//!
//! * **Linux / macOS** — `lp <file>` (CUPS). Missing `lp` / no default
//!   printer surfaces as an `Err` with the command's stderr.
//! * **Windows** — PowerShell `Start-Process -Verb Print` on the file,
//!   which opens the association's print flow (Adobe Reader for PDF, the
//!   Photos print dialog for PNG, …).
//!
//! The document is dispatched by path with its real extension (the
//! temp-file name preserves it) so the platform association logic works.
//! The file is intentionally kept (not deleted) so the user has the
//! exact printed artifact; it lives in the temp dir and is cleaned by
//! the OS on the usual temp cleanup.

use std::path::Path;
use std::sync::Arc;

/// Outcome of a successful dispatch: `Some(printer)` when the local
/// print system reported the queue name, `None` = the platform default
/// printer took the job (the usual case).
pub type PrintOutcome = Result<Option<String>, String>;

/// Injectable dispatch hook (tests replace the OS hand-off with a
/// recorder; production builds leave `SessionSettings.print_dispatch`
/// empty and use [`dispatch_file`]).
#[derive(Clone)]
pub struct PrintDispatch(pub Arc<dyn Fn(&Path) -> PrintOutcome + Send + Sync>);

impl std::fmt::Debug for PrintDispatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrintDispatch(<hook>)")
    }
}

/// Hand `path` to the platform print system (CUPS `lp` on unix,
/// PowerShell `Start-Process -Verb Print` on Windows). Returns the queue
/// name when the platform reports one, `None` = default printer.
pub fn dispatch_file(path: &Path) -> PrintOutcome {
    #[cfg(unix)]
    {
        let out = std::process::Command::new("lp")
            .arg(path)
            .output()
            .map_err(|e| format!("cannot run lp (is CUPS installed?): {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim();
            let err = if err.is_empty() { "lp failed" } else { err };
            return Err(format!("lp: {err}"));
        }
        // `lp` does not echo the queue it accepted the job on; the
        // default printer is the honest answer.
        Ok(None)
    }
    #[cfg(windows)]
    {
        // proc_util::command: the viewer's print action must not paint
        // a console window over the session.
        let out = opacusr_proto::proc_util::command("powershell")
            .arg(format!(
                "-NoProfile -Command Start-Process -FilePath '{}' -Verb Print",
                path.display()
            ))
            .output()
            .map_err(|e| format!("cannot run powershell: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let err = err.trim();
            let err = if err.is_empty() {
                "print verb failed"
            } else {
                err
            };
            return Err(err.to_string());
        }
        Ok(None)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err("printing is not supported on this platform".into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn dispatch_reports_missing_cups_honestly() {
        // `lp -d <nonexistent-printer>` fails with a non-zero status on a
        // box that HAS CUPS, and "cannot run" on a box that does not —
        // either way the error must mention the tool, never panic.
        let r = dispatch_file(Path::new("/nonexistent/opacusr-selftest.pdf"));
        if let Err(e) = r {
            assert!(e.contains("lp"), "{e}");
        }
    }
}
