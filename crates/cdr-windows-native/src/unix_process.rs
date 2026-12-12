//! Narrow Unix process-group signal boundary (isolated here so `cdr-runtime` remains
//! `#![forbid(unsafe_code)]` while distinguishing `ESRCH` from `EPERM` directly via `kill(2)`).

const SIGKILL: i32 = 9;
// POSIX/Linux/macOS/BSD universal errno value for `ESRCH` ("No such process").
const ESRCH: i32 = 3;

unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Outcome of probing whether a Unix process group still exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessGroupProbe {
    /// `kill(-pgid, 0)` returned `ESRCH`: confirmed empty / gone.
    Empty,
    /// `kill(-pgid, 0)` returned `0`: at least one member is still alive.
    Alive,
    /// `kill(-pgid, 0)` failed with `EPERM`, invalid `pgid`, or another error: NOT confirmed empty.
    Unconfirmed,
}

fn pgid_target(pgid: u32) -> Option<i32> {
    let signed = i32::try_from(pgid).ok()?;
    (signed > 1).then_some(-signed)
}

/// Sends `SIGKILL` to the entire Unix process group `-pgid`.
pub fn kill_process_group(pgid: u32) {
    let Some(target) = pgid_target(pgid) else {
        return;
    };
    // SAFETY: `kill(2)` with a negative process group id (`target < 0`) and `SIGKILL`
    // takes only integer arguments and has no memory-safety preconditions.
    let _ = unsafe { kill(target, SIGKILL) };
}

/// Probes whether any process remains in Unix process group `-pgid`.
/// ONLY `ESRCH` is treated as confirmed group termination; `EPERM` and other errors
/// return `Unconfirmed` (M14).
#[must_use]
pub fn probe_process_group(pgid: u32) -> ProcessGroupProbe {
    let Some(target) = pgid_target(pgid) else {
        return ProcessGroupProbe::Unconfirmed;
    };
    // SAFETY: `kill(2)` with signal `0` performs existence/permission checking only
    // and has no memory-safety preconditions.
    let rc = unsafe { kill(target, 0) };
    if rc == 0 {
        return ProcessGroupProbe::Alive;
    }
    if std::io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
        ProcessGroupProbe::Empty
    } else {
        ProcessGroupProbe::Unconfirmed
    }
}

#[cfg(test)]
#[test]
fn only_specific_process_groups_are_targetable() {
    assert_eq!(pgid_target(0), None);
    assert_eq!(pgid_target(1), None);
    assert_eq!(pgid_target(2), Some(-2));
}
