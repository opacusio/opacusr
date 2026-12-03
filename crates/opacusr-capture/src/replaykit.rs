//! ReplayKit broadcast screen capture — the iOS phone-as-host backend.
//!
//! Flow (mirrors the Android MediaProjection backend's push shape, minus
//! JNI: the Swift side talks to us through a plain C FFI):
//!
//! 1. The user starts a screen broadcast from iOS Control Center and
//!    picks the OpacusR upload extension (a `RCBroadcastSampleHandler`
//!    subclass shipped inside the Xcode app bundle, `ios/Broadcast/`).
//!    The extension process reads the host config the app mirrored into
//!    the shared App-Group `UserDefaults` and calls
//!    `opacusr_broadcast_start` — the OpacusR agent service registers on
//!    the signaling server (or advertises over LAN) inside the extension.
//! 2. Every video sample the system hands to the extension is pushed
//!    into this module through `push_bgra` (BGRA rows, ReplayKit's
//!    pixel format) — swizzled to the tightly-packed RGBA8 [`Frame`]
//!    every other backend produces, so the codec and the adaptive
//!    controller consume it unchanged.
//! 3. [`ReplayKitCapture`] implements [`ScreenCapture`] by handing the
//!    latest pushed frame to the session loop (which ticks at the
//!    configured fps — same pull cadence as the Android backend).
//! 4. `broadcastFinished` calls the FFI stop: the service shuts down,
//!    [`is_active`] flips false and any in-flight session closes with an
//!    honest capture error.
//!
//! The module is compiled on ALL platforms (no `cfg` gating — same
//! discipline as `android_projection.rs`) so the desktop build
//! type-checks the wiring and unit-tests the frame plumbing; the iOS
//! target is cross-checked in CI (mobile job). The backend is only
//! *used* where the broadcast actually started ([`maybe_backend`] gates
//! the agent's capture selection on [`is_active`]), so desktop behavior
//! is unchanged.

use crate::source::ScreenCapture;
use crate::{CaptureError, Frame};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The latest ReplayKit frame. Replaced whole under the lock — readers
/// clone it out, writers (the broadcast extension thread) never block a
/// `capture()` longer than one clone.
static SLOT: Mutex<Option<SharedFrame>> = Mutex::new(None);

/// Set by the FFI start (the Swift `broadcastStarted` path); cleared by
/// the FFI stop (`broadcastFinished`).
static STARTED: AtomicBool = AtomicBool::new(false);

/// Monotonic counter of accepted pushes — lets callers detect a
/// stalled broadcast (no new frames) without comparing pixel bytes.
static SEQ: AtomicU64 = AtomicU64::new(0);

struct SharedFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

// ---------------------------------------------------------------------------
// State plumbing (called from the opacusr-ios-broadcast FFI)
// ---------------------------------------------------------------------------

/// The broadcast upload extension started: frames will arrive through
/// [`push_bgra`]. Called from `opacusr_broadcast_start` once the config
/// parsed and the agent service spawn succeeded.
pub fn mark_started() {
    STARTED.store(true, Ordering::SeqCst);
}

/// The broadcast finished (user stopped it, the system tore it down or
/// the extension crashed the flow): frames stop being valid, the next
/// `capture()` errors out honestly and the session closes.
pub fn mark_stopped() {
    STARTED.store(false, Ordering::SeqCst);
    if let Ok(mut guard) = SLOT.lock() {
        *guard = None;
    }
}

/// `true` between [`mark_started`] and [`mark_stopped`] — the gate the
/// agent's capture selection checks before handing out this backend.
pub fn is_active() -> bool {
    STARTED.load(Ordering::SeqCst)
}

/// Latest accepted push counter (diagnostics: `opacusr_broadcast_status`).
pub fn frame_seq() -> u64 {
    SEQ.load(Ordering::SeqCst)
}

/// Dimensions of the last pushed frame, if any.
pub fn last_frame_size() -> Option<(u32, u32)> {
    SLOT.lock()
        .ok()
        .and_then(|g| g.as_ref().map(|f| (f.width, f.height)))
}

// ---------------------------------------------------------------------------
// The push path (BGRA rows from ReplayKit → RGBA Frame)
// ---------------------------------------------------------------------------

/// Push one BGRA frame (ReplayKit's `kCVPixelFormatType_32BGRA`) into
/// the shared slot. `bytes_per_row` is the CVPixelBuffer stride — often
/// padded beyond `width * 4` on iOS, so every row is addressed
/// separately. The data is swizzled BGRA→RGBA (the crate-wide frame
/// format) and stored as the new "latest" frame; `capture()` hands it
/// out on its next tick.
///
/// Errors are honest strings for the Swift-side log: wrong stride/size
/// math means the sample plumbing (not the network) is broken.
pub fn push_bgra(
    data: &[u8],
    bytes_per_row: usize,
    width: u32,
    height: u32,
) -> Result<(), &'static str> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Err("degenerate frame size");
    }
    if bytes_per_row < w * 4 {
        return Err("bytes_per_row smaller than width * 4");
    }
    // All but the last row must be fully inside the buffer; the last row
    // only needs the visible pixels (a stride tail may be absent).
    let full_rows = h.saturating_sub(1) * bytes_per_row;
    if data.len() < full_rows + w * 4 {
        return Err("frame buffer smaller than the geometry describes");
    }

    let mut rgba = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let base = row * bytes_per_row;
        // The swizzle is a plain 0↔2 byte swap per BGRA pixel;
        // as_chunks cannot go wrong here (validated above).
        let row_bytes = &data[base..base + w * 4];
        for [b, g, r, a] in row_bytes.as_chunks::<4>().0 {
            rgba.push(*r); // R
            rgba.push(*g); // G
            rgba.push(*b); // B
            rgba.push(*a); // A
        }
    }

    let frame = SharedFrame {
        width,
        height,
        rgba,
    };
    if let Ok(mut guard) = SLOT.lock() {
        *guard = Some(frame);
    }
    SEQ.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

/// Clone the latest pushed frame (None until the first push).
fn latest_frame() -> Option<Frame> {
    let guard = SLOT.lock().ok()?;
    let f = guard.as_ref()?;
    Some(Frame {
        width: f.width,
        height: f.height,
        rgba: f.rgba.clone(),
    })
}

/// How long `capture()` waits for the FIRST frame after the broadcast
/// started before giving up (the session tells the viewer «нет кадра»
/// instead of hanging in «Ожидание первого кадра» forever).
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll cadence while waiting for the first frame.
const FIRST_FRAME_POLL: Duration = Duration::from_millis(20);

// ---------------------------------------------------------------------------
// The ScreenCapture backend
// ---------------------------------------------------------------------------

/// The phone-as-host capture backend the agent session pulls from.
/// Constructed only through [`maybe_backend`] (the agent's capture
/// selection), which returns `Some` exactly while a broadcast is live.
pub struct ReplayKitCapture;

impl ScreenCapture for ReplayKitCapture {
    fn capture(&mut self) -> Result<Frame, CaptureError> {
        if !is_active() {
            // The broadcast ended mid-session: the honest close, same
            // shape as the Android projection being revoked.
            return Err(CaptureError::Other(
                "ReplayKit broadcast stopped (screen sharing ended on the phone)".into(),
            ));
        }
        if let Some(f) = latest_frame() {
            return Ok(f);
        }
        // No frame yet: wait for the first push (broadcast just started,
        // the extension is still spinning up its first sample).
        let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
        loop {
            if let Some(f) = latest_frame() {
                return Ok(f);
            }
            if !is_active() {
                return Err(CaptureError::Other(
                    "ReplayKit broadcast stopped before the first frame".into(),
                ));
            }
            if Instant::now() >= deadline {
                return Err(CaptureError::Other(
                    "no frame from ReplayKit within 5 s — the broadcast \
                     extension produced no video samples"
                        .into(),
                ));
            }
            std::thread::sleep(FIRST_FRAME_POLL);
        }
    }

    fn size(&mut self) -> Result<(u32, u32), CaptureError> {
        match last_frame_size() {
            Some((w, h)) => Ok((w, h)),
            // The session falls back to (1280, 720) and re-syncs per
            // frame — the stream header self-corrects on the first push.
            None => Err(CaptureError::Other("no ReplayKit frame yet".into())),
        }
    }
}

/// The agent's capture-selection hook: `Some` only while a broadcast is
/// live. On every desktop platform this is statically `None` (nothing
/// ever calls `mark_started` there), so the existing selection chain is
/// untouched behavior-wise.
pub fn maybe_backend() -> Option<Box<dyn ScreenCapture>> {
    if is_active() {
        Some(Box::new(ReplayKitCapture))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The module-level statics (SLOT/STARTED/SEQ) are shared process
    /// state — EVERY test here takes this lock, not only the ones that
    /// flip STARTED: the harness runs test threads concurrently, and a
    /// plain push/read pair (no lock) once interleaved with
    /// `capture_serves_the_latest_frame_while_active`'s 2×2 push so the
    /// slot handed back the WRONG frame (`latest_frame()` returned
    /// (2, 2) for a 3×2 push — CI run 47021821008). The window is only
    /// the microseconds between our push and our read, but it is real.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// BGRA helper: build one padded row set. Pixel (x, y) = (r, g, b, a)
    /// pre-swizzle, i.e. memory holds b, g, r, a.
    fn bgra_frame(w: u32, h: u32, bpr: usize) -> Vec<u8> {
        let mut buf = vec![0u8; bpr * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let o = y * bpr + x * 4;
                buf[o] = (x % 256) as u8; // B
                buf[o + 1] = (y % 256) as u8; // G
                buf[o + 2] = 200; // R
                buf[o + 3] = 255; // A
            }
        }
        buf
    }

    #[test]
    fn push_swizzles_and_honors_stride() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (3u32, 2u32);
        let bpr = 20usize; // padded beyond w*4 = 12
        let buf = bgra_frame(w, h, bpr);
        push_bgra(&buf, bpr, w, h).expect("push ok");

        let f = latest_frame().expect("frame stored");
        assert_eq!((f.width, f.height), (w, h));
        assert_eq!(f.rgba.len(), (w * h * 4) as usize);
        // Pixel (0,0): BGRA = (0, 0, 200, 255) → RGBA = (200, 0, 0, 255).
        assert_eq!(&f.rgba[0..4], &[200, 0, 0, 255]);
        // Pixel (2,1): BGRA = (2, 1, 200, 255) → RGBA = (200, 1, 2, 255).
        let (px, py) = (2usize, 1usize);
        let o = (py * 3 + px) * 4;
        assert_eq!(&f.rgba[o..o + 4], &[200, 1, 2, 255]);
    }

    #[test]
    fn push_rejects_bad_geometry() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = bgra_frame(4, 4, 16);
        assert!(push_bgra(&buf, 8, 4, 4).is_err(), "stride < w*4");
        assert!(push_bgra(&buf[..30], 16, 4, 4).is_err(), "truncated buffer");
        assert!(push_bgra(&buf, 16, 0, 4).is_err(), "zero width");
        assert!(push_bgra(&buf, 16, 4, 0).is_err(), "zero height");
    }

    #[test]
    fn capture_requires_active_broadcast() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        mark_stopped();
        assert!(!is_active());
        assert!(maybe_backend().is_none());
        let mut cap = ReplayKitCapture;
        let err = cap.capture().unwrap_err();
        assert!(err.to_string().contains("ReplayKit broadcast stopped"));
    }

    #[test]
    fn capture_serves_the_latest_frame_while_active() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        mark_started();
        let buf = bgra_frame(2, 2, 8);
        push_bgra(&buf, 8, 2, 2).expect("push ok");
        let mut cap = ReplayKitCapture;
        let f = cap.capture().expect("frame");
        assert_eq!((f.width, f.height), (2, 2));
        // A newer push replaces the slot wholesale (fresh 4x4 buffer —
        // stride 16 = 4 px * 4 B, no padding).
        push_bgra(&bgra_frame(4, 4, 16), 16, 4, 4).expect("push ok");
        let f = cap.capture().expect("frame");
        assert_eq!((f.width, f.height), (4, 4));
        assert_eq!(cap.size().expect("size"), (4, 4));
        mark_stopped();
        // The slot cleared on stop — capture fails honestly.
        assert!(cap.capture().is_err());
        assert!(cap.size().is_err());
    }
}
