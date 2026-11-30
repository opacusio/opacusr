//! Windows: the opacusr IddCx virtual display (privacy mode v2).
//!
//! The UMDF driver in `driver/iddcx/` reports a monitor whose DXGI
//! adapter description carries the opacusr brand (the INF `DriverDesc`,
//! "opacusr Virtual Display Adapter" — Windows surfaces it as the
//! indirect adapter's friendly name). Privacy mode prefers capturing
//! that output, so the remote session runs on the virtual screen while
//! the physical monitors keep showing the user's own desktop.
//!
//! [`virtual_monitor_capture`] fails honestly when the driver package is
//! not staged or the virtual monitor is not attached — the caller (the
//! agent's privacy branch) then degrades to v1 display blanking.

use crate::dxgi::DxgiCapture;
use crate::source::ScreenCapture;
use crate::CaptureError;

/// Pure brand matcher: `true` only when the DXGI adapter description
/// carries the "opacusr" brand (case-insensitive substring). Foreign
/// IddCx drivers (the Microsoft sample, third-party virtual monitors)
/// and hardware adapters never auto-preferred — privacy mode must not
/// hijack an output we do not own.
pub fn is_opacusr_virtual_display(adapter_desc: &str) -> bool {
    adapter_desc.to_ascii_lowercase().contains("opacusr")
}

/// Capture the opacusr virtual monitor: enumerate the DXGI outputs,
/// locate the one on the opacusr indirect adapter, select it. Errors
/// name the missing piece (no driver → "no opacusr virtual display
/// attached") instead of silently falling through.
pub fn virtual_monitor_capture() -> Result<Box<dyn ScreenCapture>, CaptureError> {
    let mut cap = DxgiCapture::new()?;
    let idx = cap
        .virtual_output_index()
        .ok_or_else(|| CaptureError::Win32("dxgi: no opacusr virtual display attached".into()))?;
    cap.select_screen(idx as u32)?;
    Ok(Box::new(cap))
}

#[cfg(test)]
mod tests {
    use super::is_opacusr_virtual_display as m;

    #[test]
    fn our_adapter_matches() {
        assert!(m("opacusr Virtual Display Adapter"));
        assert!(m("OPACUSR VIRTUAL DISPLAY ADAPTER"));
        assert!(m("opacusrvdd"));
    }

    #[test]
    fn foreign_adapters_never_match() {
        // GPUs (the adapters every real monitor hangs off)
        assert!(!m("NVIDIA GeForce RTX 4090"));
        assert!(!m("Intel(R) UHD Graphics 630"));
        assert!(!m("AMD Radeon RX 7800 XT"));
        assert!(!m("Microsoft Basic Render Driver"));
        // The Microsoft IddSample adapter — a foreign IddCx driver whose
        // name must NOT be auto-preferred by the brand matcher
        assert!(!m("IddSample Device"));
        // and the empty description (a half-initialized adapter)
        assert!(!m(""));
    }
}
