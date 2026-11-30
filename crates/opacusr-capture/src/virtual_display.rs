//! Privacy mode v2 — a dedicated virtual display for the remote session
//! (Linux/X11: `Xvfb`).
//!
//! While a privacy session runs on a [`VirtualDisplay`], the remote
//! viewer sees and controls a *separate* headless desktop instead of the
//! host's real one. The physical screens keep showing the user's own
//! desktop — nothing sensitive ever appears there — and the host keeps
//! typing/working undisturbed (remote input lands on the virtual display
//! through its own X server, never on the physical one).
//!
//! The spawn is deliberately conservative and fail-open:
//! * `Xvfb` must exist in `$PATH` (the `xvfb` package on every major
//!   distro; preinstalled on the GitHub Ubuntu runners) — otherwise the
//!   caller falls back to privacy v1 (display blanking);
//! * the display number is picked from the free slots of
//!   `/tmp/.X11-unix` (user range 10..=63, highest first) and Xvfb is
//!   retried on the next candidate if the slot was taken in the race;
//! * a window manager is started best-effort (`openbox`, `metacity`,
//!   `mutter`, …), falling back to a bare `xterm` — without either the
//!   desktop is an empty root window (still streamable and controllable,
//!   just without window decorations);
//! * the RAII guard kills the Xvfb process on drop, so a crashed agent
//!   leaves nothing behind (the child dies with the parent on the
//!   normal teardown path; a killed server leaves a stale socket file
//!   that the next Xvfb reclaims at bind time — the display-number
//!   picker only treats servers that actually ANSWER as taken).

use std::io::ErrorKind;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::CaptureError;

/// Default virtual-display geometry (`privacy_display = "xvfb"`).
pub const DEFAULT_VIRTUAL_SIZE: (u32, u32) = (1920, 1080);

/// First display number tried for a new Xvfb (the user range; 0..9 are
/// conventionally reserved for login sessions, 10..=63 for user servers).
const DISPLAY_MIN: u32 = 10;
const DISPLAY_MAX: u32 = 63;
/// How many Xvfb bind-race retries (next-lower display number) before
/// giving up.
const BIND_RETRIES: u32 = 4;
/// Time to wait for `/tmp/.X11-unix/X<n>` to appear after spawn.
const SOCKET_WAIT: Duration = Duration::from_secs(5);

/// Window managers tried, in order, for the virtual desktop session.
const WM_CANDIDATES: &[&str] = &[
    "openbox", "metacity", "mutter", "xfwm4", "marco", "fluxbox", "blackbox", "icewm", "i3",
];

/// A spawned Xvfb server (+ best-effort desktop environment) that dies
/// with the guard.
pub struct VirtualDisplay {
    /// Full X11 display name (`":61"`) — feed it to `x11rb::connect`,
    /// `enigo::Settings::x11_display` and friends.
    display: String,
    /// Geometry the server was created with (streamed frame size).
    width: u32,
    height: u32,
    /// Xvfb first, then the WM/terminal — killed in order on drop.
    procs: Vec<(&'static str, Child)>,
}

impl VirtualDisplay {
    /// Spawn `Xvfb` on a free display. `width × height` is the virtual
    /// screen geometry (24-bit color).
    pub fn spawn(width: u32, height: u32) -> Result<VirtualDisplay, CaptureError> {
        let mut last_err = String::from("no free display slot found");
        for _ in 0..BIND_RETRIES {
            // Only servers that actually ANSWER own their number: a stale
            // socket file (a SIGKILLed Xvfb never cleans up) is reclaimed
            // by the next server spawned on it — same-machine X servers
            // unlink dead sockets at bind time.
            let live: Vec<u32> = existing_display_numbers(&socket_dir())
                .into_iter()
                .filter(|n| server_answers(&format!(":{n}")))
                .collect();
            let n = pick_display_number(&live).map_err(CaptureError::Other)?;
            let disp = format!(":{n}");
            match Self::spawn_on(&disp, width, height) {
                Ok(vd) => return Ok(vd),
                Err(e) => {
                    // EADDRINUSE / immediate exit — the slot was taken
                    // between the scan and the bind; try lower.
                    tracing::debug!(target: "opacusr", "Xvfb on {} failed: {}", disp, e);
                    last_err = e;
                }
            }
        }
        Err(CaptureError::Other(format!("Xvfb: {last_err}")))
    }

    fn spawn_on(display: &str, width: u32, height: u32) -> Result<VirtualDisplay, String> {
        let mut procs: Vec<(&'static str, Child)> = Vec::new();
        let mut xvfb = Command::new("Xvfb")
            .args(xvfb_args(display, width, height))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                if e.kind() == ErrorKind::NotFound {
                    "Xvfb not found (install the 'xvfb' package)".to_string()
                } else {
                    format!("spawn Xvfb: {e}")
                }
            })?;
        // Wait for the server socket; a crash inside the wait window is
        // reported with the exit code instead of a misleading timeout.
        let deadline = Instant::now() + SOCKET_WAIT;
        loop {
            if let Ok(Some(status)) = xvfb.try_wait() {
                let _ = xvfb.kill();
                return Err(format!("Xvfb exited early (status {status})"));
            }
            if socket_exists(display) {
                break;
            }
            if Instant::now() >= deadline {
                let _ = xvfb.kill();
                return Err(format!("timed out waiting for the Xvfb socket ({display})"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Sanity check: an actual protocol connection must succeed (the
        // socket file alone does not prove the server answers).
        if let Err(e) = x11rb::connect(Some(display)) {
            let _ = xvfb.kill();
            return Err(format!("Xvfb socket not answering ({e})"));
        }
        procs.push(("Xvfb", xvfb));

        // Best-effort desktop environment. Both are optional: without a
        // WM the viewer sees an empty root window (streaming and input
        // still work), without xterm there is no terminal at all.
        if let Some(wm) = first_in_path(WM_CANDIDATES) {
            if let Ok(child) = Command::new(&wm)
                .env("DISPLAY", display)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                procs.push(("wm", child));
            }
        } else if let Ok(child) = Command::new("xterm")
            .env("DISPLAY", display)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            procs.push(("xterm", child));
        }

        Ok(VirtualDisplay {
            display: display.to_string(),
            width,
            height,
            procs,
        })
    }

    /// X11 display name to connect capture/input/cursor to (`":61"`).
    pub fn display(&self) -> &str {
        &self.display
    }

    /// Virtual screen width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Virtual screen height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // Kill the server first: X clients (WM/xterm) die with their
        // connection, which avoids lingering windows on other servers.
        for (name, child) in self.procs.iter_mut().rev() {
            if *name == "Xvfb" {
                let _ = child.kill();
            }
        }
        for (_, child) in self.procs.iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `Xvfb` command line: `-screen 0 WxHx24 -nolisten tcp -ac`. `-ac`
/// disables the (meaningless for a throwaway local display) access
/// control so same-machine clients never trip on a missing xauth setup.
pub fn xvfb_args(display: &str, width: u32, height: u32) -> Vec<String> {
    vec![
        display.to_string(),
        "-screen".into(),
        "0".into(),
        format!("{width}x{height}x24"),
        "-nolisten".into(),
        "tcp".into(),
        "-ac".into(),
    ]
}

/// `/tmp/.X11-unix` — where X servers create their `X<n>` sockets.
fn socket_dir() -> std::path::PathBuf {
    std::env::var_os("OPACUSR_X11_SOCKET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/.X11-unix"))
}

/// Scan `dir` for `X<n>` sockets and return the sorted display numbers.
pub fn existing_display_numbers(dir: &std::path::Path) -> Vec<u32> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if let Some(num) = name.strip_prefix('X').and_then(|s| s.parse::<u32>().ok()) {
                out.push(num);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// First free display number, highest of the user range first (a login
/// manager may own the low ones; collisions with fresh servers are less
/// likely near the top).
pub fn pick_display_number(existing: &[u32]) -> Result<u32, String> {
    (DISPLAY_MIN..=DISPLAY_MAX)
        .rev()
        .find(|n| !existing.contains(n))
        .ok_or_else(|| format!("no free display number in {DISPLAY_MIN}..={DISPLAY_MAX}"))
}

/// The first WM candidate present in `$PATH`, or `None` (→ bare root
/// window / xterm fallback).
pub fn first_in_path(candidates: &[&str]) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for c in candidates {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(c);
            if p.is_file() {
                return Some((*c).to_string());
            }
        }
    }
    None
}

fn socket_exists(display: &str) -> bool {
    let n = display.trim_start_matches(':');
    socket_dir().join(format!("X{n}")).exists()
}

/// Does an X server actually answer on this display? A stale socket
/// file (crash leftover) connects nowhere and reports `false`.
fn server_answers(display: &str) -> bool {
    x11rb::connect(Some(display)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xvfb_args_carry_geometry_and_no_tcp() {
        let a = xvfb_args(":61", 1920, 1080);
        assert_eq!(a[0], ":61");
        assert!(a.windows(2).any(|w| w == ["-screen", "0"]));
        assert!(a.iter().any(|s| s == "1920x1080x24"));
        let joined = a.join(" ");
        assert!(joined.contains("-nolisten tcp"));
        assert!(joined.contains("-ac"));
    }

    #[test]
    fn display_numbers_skip_taken_slots_from_the_top() {
        assert_eq!(pick_display_number(&[0, 1, 63]).unwrap(), 62);
        assert_eq!(pick_display_number(&[]).unwrap(), 63);
        assert_eq!(pick_display_number(&[61, 62, 63]).unwrap(), 60);
        // A fully occupied user range fails honestly.
        let all: Vec<u32> = (DISPLAY_MIN..=DISPLAY_MAX).collect();
        assert!(pick_display_number(&all).is_err());
    }

    #[test]
    fn existing_numbers_parse_socket_names_only() {
        let tmp = std::env::temp_dir().join(format!("opacusr-vdtest-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        for n in ["X0", "X7", "X63", "Xjunk", "junk", "X-1"] {
            std::fs::write(tmp.join(n), b"").unwrap();
        }
        assert_eq!(existing_display_numbers(&tmp), vec![0, 7, 63]);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn wm_candidates_are_ordered_and_fallback_listed() {
        assert!(WM_CANDIDATES.contains(&"openbox"));
        // The list is only reached through first_in_path; absence in the
        // sandbox is fine — just check the helper stays honest.
        let found = first_in_path(WM_CANDIDATES);
        if let Some(wm) = &found {
            assert!(WM_CANDIDATES.contains(&wm.as_str()));
        }
    }

    /// Real Xvfb round-trip: spawn a small virtual display, connect the
    /// X11 capture backend to it, grab a frame. Skipped silently when
    /// `Xvfb` is not installed (headless minimal CI images).
    #[test]
    fn xvfb_spawn_connect_capture() {
        let Ok(vd) = VirtualDisplay::spawn(320, 240) else {
            eprintln!("skipping: Xvfb unavailable");
            return;
        };
        let n: u32 = vd.display()[1..].parse().expect("display name is \":<n>\"");
        assert!((DISPLAY_MIN..=DISPLAY_MAX).contains(&n), "user range");
        assert_eq!((vd.width(), vd.height()), (320, 240));

        use crate::cursor::CursorSource as _;
        use crate::source::ScreenCapture as _;

        let mut cap = crate::x11::X11Capture::connect_to(Some(vd.display()))
            .expect("connect to the virtual display");
        let screens = cap.screens();
        assert!(!screens.is_empty(), "Xvfb exposes one monitor");
        let frame = cap.capture().expect("grab the fresh black root window");
        assert_eq!((frame.width, frame.height), (320, 240));
        assert!(
            frame.rgba.iter().all(|&b| b == 0),
            "a fresh Xvfb root is black"
        );

        // The cursor poller binds to the explicit display too (XFixes).
        let mut cursor = crate::cursor::CursorPoller::new_on(Some(vd.display()));
        // No motion yet — position may or may not be reported; the shape
        // query must simply not panic on the fresh server.
        let _ = cursor.poll();

        drop(cap);
        drop(cursor);
        let display = vd.display().to_string();
        drop(vd);
        // After the guard drops the server is gone (a SIGKILLed Xvfb
        // leaves the stale socket file behind, but nothing answers on
        // it — the next spawn reclaims the number).
        assert!(
            !server_answers(&display),
            "the Xvfb server must die with the guard"
        );
    }
}
