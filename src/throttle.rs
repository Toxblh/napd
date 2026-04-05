use std::fs;
use std::path::Path;

use crate::config::Config;

/// Per-thread state saved before throttling, restored on unthrottle.
pub struct ThreadState {
    pub timerslack_ns: u64,
    pub ioprio: u32,
    pub nice: i32,
    pub sched_policy: i32,
}

impl ThreadState {
    /// Default foreground state for threads that appeared after throttling began.
    pub fn default_fg(config: &Config) -> Self {
        Self {
            timerslack_ns: config.fg_timerslack_ns,
            ioprio: (2u32 << 13) | 4, // IOPRIO_CLASS_BE, level 4
            nice: 0,
            sched_policy: libc::SCHED_OTHER,
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Apply background throttling to a process (TGID): moves to bg cgroup.
/// CPU nice and ioprio are handled per-thread in throttle_thread.
pub fn throttle_process(tgid: u32, config: &Config) -> anyhow::Result<()> {
    move_to_cgroup(tgid, &config.bg_cgroup_procs_path())?;
    log::debug!("Throttled process {}", tgid);
    Ok(())
}

/// Apply background throttling to a thread (TID).
/// Handles: timerslack, ioprio IDLE, nice +19.
/// Returns the saved state so it can be restored later.
pub fn throttle_thread(tid: u32, config: &Config) -> anyhow::Result<ThreadState> {
    let original_slack = read_timerslack(tid).unwrap_or(config.fg_timerslack_ns);
    let original_ioprio = read_ioprio(tid).unwrap_or((2u32 << 13) | 4);
    let original_nice = get_nice(tid).unwrap_or(0);
    let original_sched_policy = unsafe { libc::sched_getscheduler(tid as i32) };
    let original_sched_policy = if original_sched_policy < 0 { libc::SCHED_OTHER } else { original_sched_policy };

    set_timerslack(tid, config.bg_timerslack_ns)?;
    set_ioprio_idle(tid);
    set_nice(tid, 19);
    set_sched_batch(tid);

    log::debug!(
        "Throttled thread {} (saved: slack={}, ioprio={:#06x}, nice={}, sched_policy={})",
        tid, original_slack, original_ioprio, original_nice, original_sched_policy
    );
    Ok(ThreadState {
        timerslack_ns: original_slack,
        ioprio: original_ioprio,
        nice: original_nice,
        sched_policy: original_sched_policy,
    })
}

/// Restore a process (TGID) to foreground: moves to fg cgroup.
pub fn unthrottle_process(tgid: u32, config: &Config) -> anyhow::Result<()> {
    move_to_cgroup(tgid, &config.fg_cgroup_procs_path())?;
    log::debug!("Unthrottled process {}", tgid);
    Ok(())
}

/// Restore a thread (TID) to its saved foreground state.
pub fn unthrottle_thread(tid: u32, state: &ThreadState) -> anyhow::Result<()> {
    set_timerslack(tid, state.timerslack_ns)?;
    set_ioprio(tid, state.ioprio);
    set_nice(tid, state.nice);
    set_sched_policy(tid, state.sched_policy);

    log::debug!(
        "Unthrottled thread {} (restored: slack={}, ioprio={:#06x}, nice={}, sched_policy={})",
        tid, state.timerslack_ns, state.ioprio, state.nice, state.sched_policy
    );
    Ok(())
}

// ── Internals ─────────────────────────────────────────────────────────────────

fn read_timerslack(tid: u32) -> Option<u64> {
    fs::read_to_string(format!("/proc/{}/timerslack_ns", tid))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn set_timerslack(tid: u32, ns: u64) -> anyhow::Result<()> {
    let path = format!("/proc/{}/timerslack_ns", tid);
    match fs::write(&path, ns.to_string()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            log::warn!("Cannot set timerslack for TID {} (permission denied)", tid);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()), // thread exited
        Err(e) => Err(e.into()),
    }
}

fn get_nice(tid: u32) -> Option<i32> {
    // getpriority returns -1 both on error and as a valid nice value.
    // Clear errno first to distinguish the two cases.
    unsafe { *libc::__errno_location() = 0 };
    let ret = unsafe { libc::getpriority(libc::PRIO_PROCESS, tid) };
    let errno = unsafe { *libc::__errno_location() };
    if ret == -1 && errno != 0 { None } else { Some(ret) }
}

/// Set CPU nice value for a thread (TID). Requires root or CAP_SYS_NICE.
/// Errors are logged, never propagated — nice is best-effort.
fn set_nice(tid: u32, nice: i32) {
    let ret = unsafe { libc::setpriority(libc::PRIO_PROCESS, tid, nice) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => {} // thread gone — ignore
            Some(libc::EACCES) | Some(libc::EPERM) => {
                log::warn!("setpriority({}, {}) denied", tid, nice);
            }
            _ => log::warn!("setpriority({}, {}) failed: {}", tid, nice, err),
        }
    }
}

fn read_ioprio(tid: u32) -> Option<u32> {
    // IOPRIO_WHO_PROCESS = 1
    let ret = unsafe { libc::syscall(libc::SYS_ioprio_get, 1i32, tid as i32) };
    if ret < 0 { None } else { Some(ret as u32) }
}

/// Set an arbitrary ioprio value (restoring saved state on unthrottle).
fn set_ioprio(tid: u32, ioprio: u32) {
    let ret = unsafe { libc::syscall(libc::SYS_ioprio_set, 1i32, tid as i32, ioprio as i32) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            log::debug!("ioprio_set({:#06x}) for TID {}: {}", ioprio, tid, err);
        }
    }
}

fn set_ioprio_idle(tid: u32) {
    // IOPRIO_PRIO_VALUE(IOPRIO_CLASS_IDLE=3, 0)
    let ioprio = (3u32 << 13) | 0;
    let ret = unsafe { libc::syscall(libc::SYS_ioprio_set, 1i32, tid as i32, ioprio as i32) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::PermissionDenied
            && err.raw_os_error() != Some(libc::ESRCH)
        {
            log::warn!("ioprio_set IDLE failed for TID {}: {}", tid, err);
        }
    }
}

fn set_sched_batch(tid: u32) {
    let param = libc::sched_param { sched_priority: 0 };
    let ret = unsafe { libc::sched_setscheduler(tid as i32, libc::SCHED_BATCH, &param) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ESRCH) => {}
            Some(libc::EPERM) => log::warn!("sched_setscheduler BATCH denied for TID {}", tid),
            _ => log::warn!("sched_setscheduler BATCH failed for TID {}: {}", tid, err),
        }
    }
}

fn set_sched_policy(tid: u32, policy: i32) {
    let param = libc::sched_param { sched_priority: 0 };
    let ret = unsafe { libc::sched_setscheduler(tid as i32, policy, &param) };
    if ret < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            log::warn!("sched_setscheduler({}) failed for TID {}: {}", policy, tid, err);
        }
    }
}

fn move_to_cgroup(pid: u32, cgroup_procs_path: &Path) -> anyhow::Result<()> {
    if !cgroup_procs_path.exists() {
        log::warn!(
            "cgroup.procs not found at {}, skipping cgroup move",
            cgroup_procs_path.display()
        );
        return Ok(());
    }
    match fs::write(cgroup_procs_path, pid.to_string()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            log::warn!(
                "Cannot move PID {} to cgroup {} (permission denied)",
                pid,
                cgroup_procs_path.display()
            );
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()), // process gone
        Err(e) => {
            log::warn!(
                "Failed to move PID {} to cgroup {}: {}",
                pid,
                cgroup_procs_path.display(),
                e
            );
            Ok(())
        }
    }
}
