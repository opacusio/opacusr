//! Remote terminal support (host side) built on `portable-pty`
//! (ConPTY on Windows, openpty on Unix).
//!
//! One [`TermSession`] per `TermOpen`; PTY output is streamed to the
//! session loop through an mpsc channel. Desktop platforms only — mobile
//! builds gate this module off at the call sites.

use std::io::Read;
use std::sync::{Arc, Mutex};

use opacusr_proto::message::{TermData, TermOpened};

/// Platform default shell.
pub fn default_shell() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "powershell.exe".into())
    }
    #[cfg(not(windows))]
    {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
    }
}

/// A live remote shell.
pub struct TermSession {
    pub id: u32,
    pub shell: String,
    writer: Arc<Mutex<Box<dyn std::io::Write + Send>>>,
    master: Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>>,
    child: Arc<Mutex<Option<Box<dyn portable_pty::Child + Send + Sync>>>>,
    done: Arc<std::sync::atomic::AtomicBool>,
}

impl TermSession {
    /// Spawn the shell sized `rows`×`cols`. Returns the session, the
    /// `TermOpened` reply, and the PTY output receiver (server → viewer).
    pub fn spawn(
        id: u32,
        rows: u16,
        cols: u16,
        shell_program: Option<String>,
    ) -> (
        std::io::Result<Self>,
        TermOpened,
        tokio::sync::mpsc::UnboundedReceiver<TermData>,
    ) {
        let shell = shell_program.unwrap_or_else(default_shell);
        let fail = |msg: String| {
            (
                std::io::Result::Err(std::io::Error::other(msg.clone())),
                TermOpened {
                    id,
                    ok: false,
                    error: Some(msg),
                    shell: shell.clone(),
                },
                // Dummy receiver; the caller discards it on error.
                tokio::sync::mpsc::unbounded_channel().1,
            )
        };

        let pty_system = portable_pty::native_pty_system();
        let pair = match pty_system.openpty(portable_pty::PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        }) {
            Ok(p) => p,
            Err(e) => return fail(format!("openpty: {e}")),
        };

        let mut cmd = portable_pty::CommandBuilder::new(&shell);
        cmd.env("TERM", "xterm-256color");
        let child = match pair.slave.spawn_command(cmd) {
            Ok(c) => c,
            Err(e) => return fail(format!("spawn {shell}: {e}")),
        };

        let reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(e) => return fail(format!("pty reader: {e}")),
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(e) => return fail(format!("pty writer: {e}")),
        };

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Hoisted so the pump thread can answer ConPTY's cursor-position
        // negotiation (see answer_conpty_cpr).
        let writer = Arc::new(Mutex::new(writer));

        // Blocking PTY → session pump on a dedicated thread.
        let done2 = done.clone();
        #[cfg(target_os = "windows")]
        let writer2 = writer.clone();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buf = [0u8; 8192];
            #[cfg(target_os = "windows")]
            let mut tail: Vec<u8> = Vec::new();
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        #[cfg(target_os = "windows")]
                        answer_conpty_cpr(&buf[..n], &mut tail, &writer2);
                        if tx
                            .send(TermData {
                                id,
                                data: buf[..n].to_vec(),
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            done2.store(true, std::sync::atomic::Ordering::Relaxed);
        });

        let sess = Self {
            id,
            shell: shell.clone(),
            writer,
            master: Arc::new(Mutex::new(Some(pair.master))),
            child: Arc::new(Mutex::new(Some(child))),
            done,
        };
        let reply = TermOpened {
            id,
            ok: true,
            error: None,
            shell,
        };
        (Ok(sess), reply, rx)
    }

    /// Write bytes from the remote user into the shell.
    pub fn write(&self, data: &[u8]) -> std::io::Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(data)
    }

    /// Resize the pseudo terminal.
    pub fn resize(&self, rows: u16, cols: u16) -> std::io::Result<()> {
        let guard = self.master.lock().unwrap();
        let master = guard
            .as_ref()
            .ok_or_else(|| std::io::Error::other("pty master closed"))?;
        master
            .resize(portable_pty::PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| std::io::Error::other(e.to_string()))
    }

    /// Kill the shell process.
    pub fn kill(&self) {
        if let Some(mut child) = self.child.lock().unwrap().take() {
            let _ = child.kill();
        }
        self.master.lock().unwrap().take();
    }

    /// Has the PTY output loop finished (shell exited)?
    pub fn is_done(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// ConPTY with `PSUEDOCONSOLE_INHERIT_CURSOR` (portable-pty ≥ 0.9 hardcodes
/// the flag) asks the CALLING process for the parent console's cursor
/// position right after CreatePseudoConsole: the request `ESC[6n` is written
/// to the PTY output and the child stays parked until a CPR answer
/// (`ESC[<row>;<col>R`) is written back on the PTY input — with no answer the
/// shell never produces a byte (CI: the e2e marker never appears). The agent
/// is the local terminal for this negotiation, so it answers top-left
/// (`ESC[1;1R`); the request itself is NOT suppressed — the viewer still
/// sees it and may answer for its own rendering. Unix is deliberately
/// excluded: there a shell asking `ESC[6n` (zsh prompt-column tricks) must
/// be answered by the viewer, not by us with a fake position.
#[cfg(target_os = "windows")]
fn answer_conpty_cpr(
    chunk: &[u8],
    tail: &mut Vec<u8>,
    writer: &Mutex<Box<dyn std::io::Write + Send>>,
) {
    // The DSR pattern is 4 bytes; carry a small tail across read()
    // boundaries so a request straddling two chunks is still seen.
    let mut hay = std::mem::take(tail);
    hay.extend_from_slice(chunk);
    let needle: &[u8] = b"\x1b[6n";
    let mut idx = 0;
    while let Some(pos) = hay[idx..].windows(needle.len()).position(|w| w == needle) {
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(b"\x1b[1;1R");
        let _ = w.flush();
        drop(w);
        idx += pos + needle.len();
    }
    let keep = hay.len().saturating_sub(needle.len() - 1);
    *tail = hay.split_off(keep);
}
