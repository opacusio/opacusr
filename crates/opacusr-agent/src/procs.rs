//! Remote process/task control (proto v16): enumeration and termination.
//!
//! The viewer's «Процессы» panel asks the host for a snapshot
//! ([`ProcListRequest`]) or a kill ([`ProcKill`]); this module is the
//! host-side executor behind those two messages — the same layer
//! [`crate::pty`] is behind `TermOpen`. Desktop hosts only (the module is
//! cfg-gated out on android/ios, where the platform gives an app no
//! authority over other processes — those hosts answer `ok = false`).
//!
//! Enumeration rides `sysinfo` (pure Rust, no C dependency): two
//! refreshes with a delta window in between so every row carries a
//! meaningful CPU percentage, sorted CPU-descending, capped. The list is
//! a *snapshot*, not a stream — the viewer re-requests.

use std::time::Duration;

use opacusr_proto::message::ProcEntry;
use sysinfo::{Pid, ProcessesToUpdate, System};

/// Hard row cap on the snapshot the host sends. A desktop can carry well
/// past a thousand processes; a viewer table does not need them all, and
/// the CPU-descending sort puts the interesting rows first. The cap is
/// reported in the UI when hit.
pub const PROC_LIST_CAP: usize = 400;

/// The CPU delta window between the two enumeration refreshes — long
/// enough for `cpu_usage()` to average over something real, short enough
/// that a manual refresh does not feel like a stall (the session loop is
/// never blocked: the caller runs this on a blocking thread).
const CPU_SAMPLE_WINDOW: Duration = Duration::from_millis(600);

/// Snapshot of the host's process list: rows sorted by CPU usage
/// descending (name ascending as the tie-break), capped at
/// [`PROC_LIST_CAP`]. `Err` only when the OS refuses to enumerate at all.
pub fn list_processes() -> Result<Vec<ProcEntry>, String> {
    let mut all = enumerate_sorted()?;
    all.truncate(PROC_LIST_CAP);
    Ok(all)
}

/// The FULL sorted enumeration (no cap) — what [`list_processes`] truncates
/// for the wire. Private; the tests use it to assert properties the cap
/// must not obscure (an idle test process is a legitimate truncation
/// victim on a >400-process runner — macOS CI carries that many, which is
/// exactly why CI 47264489435 attempt 1 died).
fn enumerate_sorted() -> Result<Vec<ProcEntry>, String> {
    let mut sys = System::new();
    // First pass establishes the CPU baseline; sysinfo needs two refreshes
    // separated by its minimum interval for cpu_usage() to mean anything.
    sys.refresh_processes(ProcessesToUpdate::All, true);
    std::thread::sleep(CPU_SAMPLE_WINDOW);
    sys.refresh_processes(ProcessesToUpdate::All, true);
    let mut entries: Vec<ProcEntry> = sys
        .processes()
        .values()
        .map(|p| ProcEntry {
            pid: p.pid().as_u32(),
            name: p.name().to_string_lossy().into_owned(),
            cpu: p.cpu_usage(),
            // sysinfo reports resident memory in KiB; the wire carries bytes.
            memory: p.memory().saturating_mul(1024),
        })
        .collect();
    if entries.is_empty() {
        return Err("process enumeration returned nothing".into());
    }
    entries.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Terminate a process by pid (`sysinfo`'s kill — SIGKILL on Unix,
/// TerminateProcess on Windows). `Ok(())` = the OS accepted the kill
/// request (the process may still take a moment to actually exit);
/// `Err` = no such process or the OS refused (system-critical processes
/// are protected by the kernel).
pub fn kill_process(pid: u32) -> Result<(), String> {
    let mut sys = System::new();
    let pids = [Pid::from_u32(pid)];
    sys.refresh_processes(ProcessesToUpdate::Some(&pids), true);
    match sys.process(Pid::from_u32(pid)) {
        Some(p) => {
            if p.kill() {
                Ok(())
            } else {
                Err(format!("kill(pid {pid}) was refused by the OS"))
            }
        }
        None => Err(format!("no such process (pid {pid})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_enumeration_includes_the_running_process_sorted_by_cpu() {
        // The FULL list, not the wire snapshot: the 400-row cap would
        // legitimately drop an idle row on a >400-process runner (macOS
        // CI carries that many — CI 47264489435 attempt 1 died exactly
        // there, and a CPU-spinner cannot reliably save the row there).
        // On the untruncated list the running process MUST be present:
        // it is alive, and every pid the OS lists lands in the snapshot.
        let entries = enumerate_sorted().expect("enumeration works on a CI runner");
        assert!(
            entries.len() > 1,
            "a CI runner carries more than one process, got {}",
            entries.len()
        );
        let me = std::process::id();
        assert!(
            entries.iter().any(|e| e.pid == me),
            "the running test process (pid {me}) is missing from the full enumeration"
        );
        // CPU-descending (name-ascending tie-break).
        for w in entries.windows(2) {
            let a = &w[0];
            let b = &w[1];
            let ordered = a.cpu > b.cpu || (a.cpu == b.cpu && a.name <= b.name);
            assert!(ordered, "rows out of order: {a:?} then {b:?}");
        }
        assert!(
            entries.iter().all(|e| !e.name.is_empty()),
            "every row carries a process name"
        );
    }

    #[test]
    fn wire_list_is_capped_and_still_sorted() {
        // The wire contract: no more than PROC_LIST_CAP rows, same
        // ordering invariant end-to-end.
        let entries = list_processes().expect("enumeration works on a CI runner");
        assert!(
            entries.len() <= PROC_LIST_CAP,
            "the snapshot must not exceed the cap, got {}",
            entries.len()
        );
        for w in entries.windows(2) {
            let a = &w[0];
            let b = &w[1];
            let ordered = a.cpu > b.cpu || (a.cpu == b.cpu && a.name <= b.name);
            assert!(ordered, "rows out of order: {a:?} then {b:?}");
        }
    }

    #[test]
    fn kill_reports_unknown_pids() {
        // A pid no scheduler hands out; the refresh finds nothing.
        assert!(kill_process(u32::MAX - 17).is_err());
    }

    #[test]
    fn kill_terminates_a_spawned_child() {
        #[cfg(unix)]
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn a sleeper");
        #[cfg(windows)]
        let mut child = {
            use std::os::windows::process::CommandExt;
            std::process::Command::new("cmd")
                .args(["/c", "ping", "-n", "30", "127.0.0.1"])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .spawn()
                .expect("spawn a sleeper")
        };

        let pid = child.id();
        kill_process(pid).expect("kill succeeds on a process we spawned");
        // SIGKILL / TerminateProcess are immediate — wait() returns right
        // away instead of hanging for the 30 s sleep.
        let status = child.wait().expect("wait after kill");
        assert!(
            !status.success(),
            "a killed child does not report a clean exit"
        );
    }
}
