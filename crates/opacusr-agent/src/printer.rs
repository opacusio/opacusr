//! Per-platform virtual printers that feed the host print spool —
//! `opacusr-agent printer install|remove|status` (M1 «Printing», second
//! half of the epic).
//!
//! The protocol v12 print channel (see [`crate::print`]) reads documents
//! from the host's spool directory (`print_spool_dir`, default
//! `~/OpacusR-Print`). Until now that directory was fed by hand or by a
//! print-to-PDF queue; these installers create a real OS-level printer so
//! any application's Print dialog pushes documents into the spool
//! automatically:
//!
//! * **Windows** — a machine-wide printer `OpacusR-Print` backed by the
//!   built-in «Microsoft Print To PDF» driver and a Local Port pointing at
//!   `<print_spool_dir>\print-to-opacusr.pdf`: the driver renders every
//!   job to PDF and the port writes it straight into the spool, silently.
//!   Needs an elevated prompt (driver + printer + HKLM registry changes)
//!   and restarts the Print Spooler once to register the port — the port
//!   list lives in `HKLM\...\Print\Monitors\Local Port\Ports`.
//! * **Linux / macOS** — a CUPS backend script (`opacusr`, POSIX sh) plus
//!   a raw queue `OpacusR-Print` with the device URI `opacusr:`. CUPS runs
//!   the backend as root for every job; the script verifies the magic
//!   bytes (only real PDF/PNG jobs pass), names the file
//!   `job<id>-<epoch>-<title>.pdf|png` (title sanitized — no path
//!   separators) and drops it into the printing user's own spool
//!   (`<home>/OpacusR-Print`), or into the directory encoded in the device
//!   URI (`opacusr:/some/dir`) when the queue was created that way — the
//!   `OPACUSR_CONFIG_DIR` setups. Install needs root (CUPS backend
//!   directories are root-owned): `sudo opacusr-agent printer install`.
//!
//! Both feeds land in the same spool the per-session watcher scans, so
//! claim/verdict semantics are identical to a hand-dropped file. One
//! caveat: the Windows port writes a single fixed file name, so two quick
//! consecutive prints overwrite each other (the watcher's stability check
//! and claim rename keep every pickup consistent); the CUPS backend
//! produces a unique name per job. The Windows helper itself is one
//! PowerShell script driven with `-Action install|remove|status`; the
//! CUPS helper is one POSIX script unit-tested from this module by
//! invoking `sh` directly (fake CUPS argv + `DEVICE_URI`).

#[cfg(not(windows))]
const BACKEND_NAME: &str = "opacusr";
#[cfg(not(windows))]
const BACKEND_SCRIPT: &str = include_str!("printer/backend.sh");
#[cfg(windows)]
const WINDOWS_SCRIPT: &str = include_str!("printer/opacusr-printer.ps1");

/// The OS printer / CUPS queue name created on every platform.
pub const PRINTER_NAME: &str = "OpacusR-Print";

// ---------------------------------------------------------------------
// Public API (called from the CLI; compiles on every platform).
// ---------------------------------------------------------------------

/// Install the platform virtual printer feeding the print spool.
/// Windows: needs an elevated prompt. Linux/macOS: needs root for the
/// CUPS backend directory — `sudo opacusr-agent printer install`.
pub fn install() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows::run_ps("install")
    }
    #[cfg(not(windows))]
    {
        cups::install()
    }
}

/// Remove the virtual printer and its helper files (idempotent).
pub fn remove() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows::run_ps("remove")
    }
    #[cfg(not(windows))]
    {
        cups::remove()
    }
}

/// Print the virtual-printer status (`opacusr-agent printer status`).
/// Never hard-fails: every missing piece is reported as a line.
pub fn status() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        windows::run_ps("status")
    }
    #[cfg(not(windows))]
    {
        cups::status()
    }
}

// ---------------------------------------------------------------------
// Platform implementations.
// ---------------------------------------------------------------------

/// Run an external command, fail honestly with its stderr on a non-zero
/// exit; the trimmed stdout is returned for the caller to interpret.
#[cfg(not(windows))]
fn run(prog: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = std::process::Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("cannot run {prog}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() {
        anyhow::bail!(
            "{prog} {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(stdout)
}

/// Linux / macOS: a CUPS backend script + a raw `lpadmin` queue.
#[cfg(not(windows))]
mod cups {
    use std::path::{Path, PathBuf};

    use anyhow::Context;

    use crate::printer::{run, BACKEND_NAME, BACKEND_SCRIPT, PRINTER_NAME};

    /// CUPS backend directories: Debian/Fedora/Arch use
    /// `/usr/lib/cups/backend`, macOS (and a few BSDs) use
    /// `/usr/libexec/cups/backend`. First existing wins.
    const BACKEND_DIRS: &[&str] = &["/usr/lib/cups/backend", "/usr/libexec/cups/backend"];

    fn backend_path() -> Option<PathBuf> {
        BACKEND_DIRS
            .iter()
            .copied()
            .find(|d| Path::new(d).is_dir())
            .map(|d| Path::new(d).join(BACKEND_NAME))
    }

    pub(super) fn install() -> anyhow::Result<()> {
        let script = backend_path().ok_or_else(|| {
            anyhow::anyhow!(
                "CUPS backend directory not found — install CUPS first \
                 (Debian/Ubuntu: apt install cups; Fedora: dnf install cups)"
            )
        })?;
        match std::fs::write(&script, BACKEND_SCRIPT) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => anyhow::bail!(
                "cannot write {} (permission denied): CUPS backend directories are \
                 root-owned — re-run as root: sudo opacusr-agent printer install",
                script.display()
            ),
            Err(e) => return Err(e).context(format!("cannot write {}", script.display())),
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("cannot chmod 0755 {}", script.display()))?;
        run(
            "lpadmin",
            &[
                "-p",
                PRINTER_NAME,
                "-E",
                "-v",
                "opacusr:",
                "-D",
                "OpacusR Virtual Printer",
            ],
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "{e}\nthe backend script is installed at {} — the queue was not created",
                script.display()
            )
        })?;
        println!("CUPS backend: {}", script.display());
        println!(
            "queue: {PRINTER_NAME} (device URI opacusr:) — jobs land in the printing \
             user's spool dir (~/OpacusR-Print)"
        );
        println!("try it: lp -d {PRINTER_NAME} document.pdf");
        Ok(())
    }

    pub(super) fn remove() -> anyhow::Result<()> {
        // The queue may already be gone — removing an absent queue is
        // not an error, only a note.
        let queue = run("lpstat", &["-v", PRINTER_NAME]).is_ok();
        if queue {
            run("lpadmin", &["-x", PRINTER_NAME]).map_err(|e| {
                anyhow::anyhow!(
                    "cannot remove the queue {PRINTER_NAME}: {e}\n\
                     re-run as root: sudo opacusr-agent printer remove"
                )
            })?;
            println!("queue removed: {PRINTER_NAME}");
        }
        if let Some(script) = backend_path() {
            match std::fs::read_to_string(&script) {
                Ok(content) if content == BACKEND_SCRIPT => {
                    std::fs::remove_file(&script)
                        .with_context(|| format!("cannot remove {}", script.display()))?;
                    println!("backend removed: {}", script.display());
                }
                Ok(_) => println!(
                    "backend {} differs from the bundled script — left in place",
                    script.display()
                ),
                Err(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn status() -> anyhow::Result<()> {
        match backend_path() {
            Some(script) => match std::fs::read_to_string(&script) {
                Ok(content) if content == BACKEND_SCRIPT => {
                    println!("backend: {} (up to date)", script.display());
                }
                Ok(_) => println!(
                    "backend: {} (modified — not the bundled script)",
                    script.display()
                ),
                Err(_) => println!("backend: {} (not installed)", script.display()),
            },
            None => println!("backend: CUPS backend directory not found (CUPS missing?)"),
        }
        match run("lpstat", &["-v", PRINTER_NAME]) {
            Ok(line) => println!("queue: {line}"),
            Err(_) => println!("queue: '{PRINTER_NAME}' not configured (printer install)"),
        }
        let spool = crate::config::AgentConfig::load().print_spool_dir;
        if spool.is_dir() {
            println!("spool dir: {} (exists)", spool.display());
        } else {
            println!(
                "spool dir: {} (missing — created when a session starts)",
                spool.display()
            );
        }
        Ok(())
    }
}

/// Windows: one PowerShell helper driven with `-Action install|remove|
/// status` (see `printer/opacusr-printer.ps1`).
#[cfg(windows)]
mod windows {
    use anyhow::Context;

    use crate::printer::WINDOWS_SCRIPT;

    pub(super) fn run_ps(action: &str) -> anyhow::Result<()> {
        let script =
            std::env::temp_dir().join(format!("opacusr-printer-{}.ps1", std::process::id()));
        std::fs::write(&script, WINDOWS_SCRIPT)
            .with_context(|| format!("cannot write {}", script.display()))?;
        // proc_util::command: the printer actions run from the GUI —
        // powershell must not paint its own console window.
        let mut cmd = opacusr_proto::proc_util::command("powershell");
        cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg("-Action")
            .arg(action);
        // The port path is derived from the (possibly customized) spool
        // dir; status needs no path.
        if action != "status" {
            let cfg = crate::config::AgentConfig::load();
            cmd.arg("-SpoolPath").arg(&cfg.print_spool_dir);
        }
        let out = cmd.output().context("cannot run powershell")?;
        let _ = std::fs::remove_file(&script);
        let stdout = String::from_utf8_lossy(&out.stdout);
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        }
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!(
                "printer {action} failed ({}): {}",
                out.status,
                stderr.trim()
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------
// Tests: the CUPS backend script is exercised directly with fake CUPS
// argv + DEVICE_URI (unix-only; the Windows helper is compile-checked).
// ---------------------------------------------------------------------

#[cfg(all(test, unix))]
mod backend_tests {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::BACKEND_SCRIPT;

    /// Run the backend as CUPS would: the script text is written to a
    /// temp file and executed by `sh` with the fake argv; `DEVICE_URI`
    /// emulates the environment CUPS gives the backend; `stdin` emulates
    /// a job without a spool file (None = /dev/null stdin).
    fn run_backend(
        args: &[&str],
        device_uri: Option<&str>,
        stdin: Option<&[u8]>,
    ) -> (i32, String, String) {
        // All backend tests run in ONE process (cargo test, parallel
        // threads), so a pid-only name made them write, run and DELETE
        // the SAME temp file — a fast sibling could unlink it between
        // our write() and sh's open() ("cannot open ...: No such file"),
        // seen once on CI. A per-call counter makes each invocation
        // independent.
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let script = std::env::temp_dir().join(format!(
            "opacusr-backend-test-{}-{}.sh",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&script, BACKEND_SCRIPT).expect("write script");
        let mut cmd = Command::new("sh");
        cmd.arg(&script).args(args);
        match device_uri {
            Some(uri) => {
                cmd.env("DEVICE_URI", uri);
            }
            None => {
                cmd.env_remove("DEVICE_URI");
            }
        }
        match stdin {
            Some(_) => {
                cmd.stdin(Stdio::piped());
            }
            None => {
                cmd.stdin(Stdio::null());
            }
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn sh");
        if let Some(data) = stdin {
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(data)
                .expect("write stdin");
            // Close the pipe so the script's `cat > tmp` sees EOF —
            // without this the job never finishes (deadlock).
            drop(child.stdin.take());
        }
        let out = child.wait_with_output().expect("wait");
        let _ = std::fs::remove_file(&script);
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn tmpdir() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().expect("tempdir");
        let path = d.path().to_path_buf();
        (d, path)
    }

    /// Names of the documents that landed in the spool dir.
    fn spool_entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .expect("read spool")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        v.sort();
        v
    }

    fn current_user() -> String {
        std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| "nobody".to_string())
    }

    #[test]
    fn script_is_valid_posix_shell() {
        let (d, dir) = tmpdir();
        let script = dir.join("backend.sh");
        std::fs::write(&script, BACKEND_SCRIPT).expect("write");
        let st = Command::new("sh")
            .args(["-n", script.to_str().expect("utf8")])
            .status()
            .expect("sh -n");
        assert!(st.success(), "sh -n rejected the backend script");
        drop(d);
    }

    #[test]
    fn discovery_line_for_lpinfo() {
        let (code, out, _) = run_backend(&[], None, None);
        assert_eq!(code, 0);
        let fields: Vec<&str> = out.trim().splitn(4, ' ').collect();
        assert_eq!(fields.len(), 4, "one line: {out}");
        assert_eq!(fields[0], "direct");
        assert!(fields[1].starts_with("opacusr:"));
    }

    #[test]
    fn pdf_job_from_argv_file_lands_in_device_uri_spool() {
        let (d, dir) = tmpdir();
        let spool = dir.join("spool");
        let job = dir.join("d042-001");
        std::fs::write(&job, b"%PDF-1.4\n%fake body\n").expect("write job");

        let user = current_user();
        let uri = format!("opacusr:{}", spool.display());
        let (code, out, err) = run_backend(
            &[
                "42",
                &user,
                "Quarterly Report",
                "1",
                "",
                job.to_str().expect("utf8"),
            ],
            Some(&uri),
            None,
        );
        assert_eq!(code, 0, "stderr: {err}");
        assert!(out.contains("job 42"), "stdout: {out}");
        let names = spool_entries(&spool);
        assert_eq!(names.len(), 1, "exactly one document: {names:?}");
        let name = &names[0];
        assert!(name.starts_with("job42-"), "name: {name}");
        assert!(name.ends_with("-Quarterly_Report.pdf"), "name: {name}");
        assert_eq!(
            std::fs::read(spool.join(name)).expect("read"),
            b"%PDF-1.4\n%fake body\n"
        );
        drop(d);
    }

    #[test]
    fn png_job_from_stdin_becomes_png() {
        let (d, dir) = tmpdir();
        let spool = dir.join("spool");
        let png: &[u8] = b"\x89PNG\r\n\x1a\n(rest of a png)";
        let user = current_user();
        let uri = format!("opacusr:{}", spool.display());
        let (code, _, err) = run_backend(&["7", &user, "chart", "1", ""], Some(&uri), Some(png));
        assert_eq!(code, 0, "stderr: {err}");
        let names = spool_entries(&spool);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(
            names[0].starts_with("job7-") && names[0].ends_with("-chart.png"),
            "{names:?}"
        );
        drop(d);
    }

    #[test]
    fn non_pdf_png_content_is_rejected_with_exit_2() {
        let (d, dir) = tmpdir();
        let spool = dir.join("spool");
        let user = current_user();
        let uri = format!("opacusr:{}", spool.display());
        let (code, _, err) = run_backend(
            &["9", &user, "notes", "1", ""],
            Some(&uri),
            Some(b"\\documentclass{article} (PostScript, not accepted)"),
        );
        assert_eq!(code, 2, "stderr: {err}");
        assert!(
            err.contains("PDF"),
            "stderr names the accepted formats: {err}"
        );
        // The rejection fires at the magic check — before the spool dir
        // is even created; either way nothing may land in it.
        assert!(
            !spool.exists() || spool_entries(&spool).is_empty(),
            "nothing lands in the spool"
        );
        drop(d);
    }

    #[test]
    fn empty_job_is_rejected() {
        let (d, dir) = tmpdir();
        let spool = dir.join("spool");
        let user = current_user();
        let uri = format!("opacusr:{}", spool.display());
        let (code, _, _) = run_backend(&["3", &user, "x", "1", ""], Some(&uri), Some(b""));
        assert_eq!(code, 2);
        drop(d);
    }

    #[test]
    fn hostile_title_cannot_escape_the_spool_dir() {
        let (d, dir) = tmpdir();
        let spool = dir.join("spool");
        let user = current_user();
        let uri = format!("opacusr:{}", spool.display());
        let (code, _, err) = run_backend(
            &["5", &user, "../../etc/evil report", "1", ""],
            Some(&uri),
            Some(b"%PDF-1.4\nx"),
        );
        assert_eq!(code, 0, "stderr: {err}");
        let names = spool_entries(&spool);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(!names[0].contains('/'), "no path separators: {names:?}");
        assert!(
            names[0].contains("_etc_evil_report"),
            "sanitized: {names:?}"
        );
        // The parent temp dir holds nothing but our own fixtures.
        let outside = spool_entries(&dir).into_iter().any(|n| n.ends_with(".pdf"));
        assert!(!outside, "no documents escaped the spool dir");
        drop(d);
    }

    #[test]
    fn relative_device_uri_is_ignored() {
        // `opacusr:relative` is NOT an absolute target — it must be
        // ignored (a queue should never make a root backend write into a
        // relative path); with an unresolvable user the job is rejected.
        let (d, dir) = tmpdir();
        let (code, _, err) = run_backend(
            &["11", "no-such-user-42", "doc", "1", ""],
            Some("opacusr:relative-evil"),
            Some(b"%PDF-1.4\nx"),
        );
        assert_eq!(code, 2, "stderr: {err}");
        assert!(err.contains("home directory"), "stderr: {err}");
        assert!(
            !dir.join("relative-evil").exists() && spool_entries(&dir).is_empty(),
            "nothing written outside the user spool"
        );
        drop(d);
    }

    #[test]
    fn unknown_user_without_device_uri_is_rejected() {
        // Without DEVICE_URI the backend resolves the printing user's
        // home from the passwd database. An unknown user must fail the
        // job, never write outside a user spool. (The current user is
        // deliberately NOT tested here — that would write into the real
        // home's spool dir.)
        let (code, _, err) = run_backend(
            &["12", "no-such-user-42", "doc", "1", ""],
            None,
            Some(b"%PDF-1.4\nx"),
        );
        assert_eq!(code, 2, "stderr: {err}");
        assert!(err.contains("home directory"), "stderr: {err}");
    }
}
