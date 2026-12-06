//! Child-process spawning that never flashes a console window on
//! Windows. A GUI process (`windows_subsystem = "windows"`) that spawns
//! a console child (`netsh`, `reg`, `powershell`, …) without
//! `CREATE_NO_WINDOW` makes a real console window pop up on screen for
//! the child's lifetime — the user-visible «выскакивают белые окна»
//! startup flashes (one per spawn: the GUI firewall pass runs three
//! netsh calls at startup, the machine-guid probe adds a fourth). Every
//! console-spawning call site goes through [`command`], which
//! pre-applies the flag on Windows and is a plain [`Command::new`]
//! elsewhere.

/// A [`std::process::Command`] that will not create a console window on
/// Windows — for children whose output is read, never shown.
pub fn command(program: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: the child gets no console at all. Without
        // the flag every child of a windows_subsystem = "windows"
        // process allocates one (conhost) and paints it on screen.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(program)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_carries_the_program() {
        let cmd = super::command("echo-test-program");
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new("echo-test-program"));
    }
}
