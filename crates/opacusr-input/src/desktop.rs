//! Desktop input injection via `enigo` (X11 / Windows / macOS).
//!
//! Coordinates arrive as global DEVICE pixels (the streamed frame's
//! pixel space, rescaled by the host session) — exactly the space the
//! capture backends' `origin()` and cursor overlay speak. X11/Windows
//! inject in that same space directly; macOS enigo/CoreGraphics events
//! speak global POINTS, so the mac backend converts first (see
//! `opacusr-capture::macos::px_to_pt_global`).

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

use opacusr_proto::message::{mods, MouseButtonId, OpKey};

use crate::{InputError, InputInjector};

pub struct DesktopInjector {
    enigo: Enigo,
}

impl DesktopInjector {
    pub fn new() -> Result<Self, InputError> {
        Self::new_on(None)
    }

    /// Injector for an explicit Linux X11 display (privacy mode v2: the
    /// Xvfb virtual display — remote input must land on the session's
    /// server, never on the host's physical one). `None` = `$DISPLAY`.
    /// On non-Linux platforms the hint is meaningless; enigo simply
    /// ignores `x11_display` there.
    pub fn new_on(display: Option<&str>) -> Result<Self, InputError> {
        let settings = Settings {
            x11_display: display.map(str::to_owned),
            ..Settings::default()
        };
        let enigo =
            Enigo::new(&settings).map_err(|e| InputError::Backend(format!("enigo init: {e}")))?;
        Ok(Self { enigo })
    }

    /// Streamed-frame device px → the i32 screen coordinates enigo
    /// speaks. X11/Windows: identity cast (enigo injects in that exact
    /// space). macOS: converted to global top-left POINTS by the capture
    /// crate's bridge (CoreGraphics events are points, frames are device
    /// pixels — Retina would otherwise land every click at 2x).
    fn to_local(x: u32, y: u32) -> (i32, i32) {
        #[cfg(target_os = "macos")]
        return opacusr_capture::macos::px_to_pt_global(x, y);
        #[cfg(not(target_os = "macos"))]
        (x as i32, y as i32)
    }

    fn map_key(key: OpKey) -> Result<Key, InputError> {
        let k = match key {
            OpKey::Char(c) => Key::Unicode(c),
            OpKey::Enter => Key::Return,
            OpKey::Escape => Key::Escape,
            OpKey::Tab => Key::Tab,
            OpKey::Backspace => Key::Backspace,
            OpKey::Delete => Key::Delete,
            // enigo gates `Insert`, `Numlock` and `PrintScr` out on macOS
            // (no reasonable CGEvent mapping); report them as unsupported
            // there instead of failing to compile.
            #[cfg(not(target_os = "macos"))]
            OpKey::Insert => Key::Insert,
            #[cfg(target_os = "macos")]
            OpKey::Insert => return Err(InputError::UnsupportedKey(OpKey::Insert)),
            OpKey::Home => Key::Home,
            OpKey::End => Key::End,
            OpKey::PageUp => Key::PageUp,
            OpKey::PageDown => Key::PageDown,
            OpKey::ArrowUp => Key::UpArrow,
            OpKey::ArrowDown => Key::DownArrow,
            OpKey::ArrowLeft => Key::LeftArrow,
            OpKey::ArrowRight => Key::RightArrow,
            OpKey::Space => Key::Space,
            OpKey::F1 => Key::F1,
            OpKey::F2 => Key::F2,
            OpKey::F3 => Key::F3,
            OpKey::F4 => Key::F4,
            OpKey::F5 => Key::F5,
            OpKey::F6 => Key::F6,
            OpKey::F7 => Key::F7,
            OpKey::F8 => Key::F8,
            OpKey::F9 => Key::F9,
            OpKey::F10 => Key::F10,
            OpKey::F11 => Key::F11,
            OpKey::F12 => Key::F12,
            OpKey::CapsLock => Key::CapsLock,
            #[cfg(not(target_os = "macos"))]
            OpKey::NumLock => Key::Numlock,
            #[cfg(target_os = "macos")]
            OpKey::NumLock => return Err(InputError::UnsupportedKey(OpKey::NumLock)),
            #[cfg(not(target_os = "macos"))]
            OpKey::PrintScreen => Key::PrintScr,
            #[cfg(target_os = "macos")]
            OpKey::PrintScreen => return Err(InputError::UnsupportedKey(OpKey::PrintScreen)),
            OpKey::ContextMenu => {
                return Err(InputError::UnsupportedKey(OpKey::ContextMenu));
            }
        };
        Ok(k)
    }

    fn map_button(b: MouseButtonId) -> Button {
        match b {
            MouseButtonId::Left => Button::Left,
            MouseButtonId::Right => Button::Right,
            MouseButtonId::Middle => Button::Middle,
        }
    }

    /// Press (or release) modifier keys, returning the list we touched so
    /// they can be balanced afterwards.
    fn apply_mods(&mut self, m: u8, down: bool) -> Result<(), InputError> {
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        let pairs: &[(u8, Key)] = &[
            (mods::SHIFT, Key::Shift),
            (mods::CTRL, Key::Control),
            (mods::ALT, Key::Alt),
            (mods::META, Key::Meta),
        ];
        for (bit, key) in pairs {
            if m & bit != 0 {
                self.enigo
                    .key(*key, dir)
                    .map_err(|e| InputError::Backend(format!("modifier {key:?}: {e}")))?;
            }
        }
        Ok(())
    }
}

impl InputInjector for DesktopInjector {
    fn mouse_move(&mut self, x: u32, y: u32) -> Result<(), InputError> {
        let (x, y) = Self::to_local(x, y);
        self.enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|e| InputError::Backend(format!("move: {e}")))
    }

    fn mouse_button(
        &mut self,
        x: u32,
        y: u32,
        button: MouseButtonId,
        down: bool,
    ) -> Result<(), InputError> {
        let (x, y) = Self::to_local(x, y);
        self.enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|e| InputError::Backend(format!("move: {e}")))?;
        let dir = if down {
            Direction::Press
        } else {
            Direction::Release
        };
        self.enigo
            .button(Self::map_button(button), dir)
            .map_err(|e| InputError::Backend(format!("button: {e}")))
    }

    fn wheel(&mut self, dx: i32, dy: i32) -> Result<(), InputError> {
        if dy != 0 {
            self.enigo
                .scroll(dy, Axis::Vertical)
                .map_err(|e| InputError::Backend(format!("scroll y: {e}")))?;
        }
        if dx != 0 {
            self.enigo
                .scroll(dx, Axis::Horizontal)
                .map_err(|e| InputError::Backend(format!("scroll x: {e}")))?;
        }
        Ok(())
    }

    fn key(&mut self, key: OpKey, m: u8, down: bool) -> Result<(), InputError> {
        if down && m != 0 {
            self.apply_mods(m, true)?;
        }
        let res = self
            .enigo
            .key(
                Self::map_key(key)?,
                if down {
                    Direction::Press
                } else {
                    Direction::Release
                },
            )
            .map_err(|e| InputError::Backend(format!("key: {e}")));
        if !down && m != 0 {
            self.apply_mods(m, false)?;
        }
        res
    }

    fn text(&mut self, text: &str) -> Result<(), InputError> {
        self.enigo
            .text(text)
            .map_err(|e| InputError::Backend(format!("text: {e}")))
    }
}

/// Privacy mode v2 proof: injection into an explicit display actually
/// lands THERE (the host's physical desktop never sees it). Needs a real
/// `Xvfb` binary; skipped when it is not installed.
#[cfg(all(test, target_os = "linux"))]
mod virtual_display_tests {
    use super::*;

    #[test]
    fn injection_lands_on_the_explicit_display() {
        let Ok(vd) = opacusr_capture::virtual_display::VirtualDisplay::spawn(320, 240) else {
            eprintln!("skipping: Xvfb unavailable");
            return;
        };
        let mut inj = DesktopInjector::new_on(Some(vd.display()))
            .expect("enigo connects to the virtual display");
        inj.mouse_move(100, 50)
            .expect("move on the virtual display");

        // Independent verification through a fresh X11 connection to the
        // SAME virtual server: its pointer must sit at (100, 50).
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::ConnectionExt as _;
        let (conn, screen) = x11rb::connect(Some(vd.display())).expect("x11 verify connection");
        let root = conn.setup().roots[screen].root;
        let reply = conn
            .query_pointer(root)
            .expect("query pointer")
            .reply()
            .expect("query pointer reply");
        assert_eq!(
            (reply.root_x, reply.root_y),
            (100, 50),
            "remote input landed on the virtual display"
        );
    }
}
