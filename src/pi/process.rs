//! Process ownership and cleanup for Pi subprocesses.
//!
//! Each child leads a new process group on Unix. Cleanup signals that group,
//! so descendants started by Pi do not survive their direct parent. Cleanup on
//! `SIGTERM`/`SIGINT` runs in the usual dispose path; a parent that dies without
//! one (a panic under `panic = "abort"`, or `SIGKILL`) instead relies on the
//! parent-death signal, armed in the child before it execs Pi.

use std::io;
use std::path::Path;

use smol::process::{Child, Command};

/// Signal delivered to Pi when tgpi exits without disposing it.
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
const PARENT_DEATH_SIGNAL: libc::c_int = libc::SIGTERM;

/// Build a command whose child owns a distinct process group on Unix.
pub fn command(program: &Path) -> Command {
    let mut inner = std::process::Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        inner.process_group(0);
        let parent = std::process::id() as libc::pid_t;
        // SAFETY: the closure runs between `fork` and `exec` and only issues syscalls,
        // which is what an async-signal-safe child hook may do.
        unsafe {
            inner.pre_exec(move || arm_parent_death_signal(parent));
        }
    }
    Command::from(inner)
}

/// Arm the parent-death signal in a freshly forked child, before it execs Pi.
///
/// FreeBSD and Linux deliver the signal through the kernel. Other platforms keep the
/// same call site: the hook does nothing there, so cleaning up Pi depends on the
/// dispose path running before tgpi exits.
#[cfg_attr(not(any(target_os = "freebsd", target_os = "linux")), allow(unused_variables))]
fn arm_parent_death_signal(expected_parent: libc::pid_t) -> io::Result<()> {
    #[cfg(any(target_os = "freebsd", target_os = "linux"))]
    {
        set_parent_death_signal(PARENT_DEATH_SIGNAL)?;
        // The parent may have exited between `fork` and this call, and the kernel never
        // delivers a death signal to a process that was already orphaned. Report the
        // race instead of starting Pi under a parent that cannot outlive it.
        if unsafe { libc::getppid() } != expected_parent {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn set_parent_death_signal(signal: libc::c_int) -> io::Result<()> {
    let data = &signal as *const libc::c_int as *mut libc::c_void;
    // P_PID with id 0 means the calling process.
    if unsafe { libc::procctl(libc::P_PID, 0, libc::PROC_PDEATHSIG_CTL, data) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn set_parent_death_signal(signal: libc::c_int) -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Read back the signal armed for the calling process; both kernels only expose it there.
#[cfg(all(test, unix))]
fn parent_death_signal() -> io::Result<libc::c_int> {
    let mut signal: libc::c_int = 0;
    #[cfg(target_os = "freebsd")]
    let rc = unsafe {
        let data = &mut signal as *mut libc::c_int as *mut libc::c_void;
        libc::procctl(libc::P_PID, 0, libc::PROC_PDEATHSIG_STATUS, data)
    };
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::prctl(libc::PR_GET_PDEATHSIG, &mut signal as *mut libc::c_int) };
    #[cfg(not(any(target_os = "freebsd", target_os = "linux")))]
    let rc = -1;
    if rc == 0 {
        Ok(signal)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Send SIGTERM to the child's own process group on Unix.
pub fn terminate(child: &mut Child) -> io::Result<()> {
    #[cfg(unix)]
    {
        signal(child, libc::SIGTERM)
    }
    #[cfg(not(unix))]
    {
        child.kill()
    }
}

/// Kill the child's own process group on Unix, never the caller's group.
pub fn kill(child: &mut Child) -> io::Result<()> {
    #[cfg(unix)]
    {
        signal(child, libc::SIGKILL)
    }
    #[cfg(not(unix))]
    {
        child.kill()
    }
}

#[cfg(unix)]
fn signal(child: &mut Child, signal: i32) -> io::Result<()> {
    let pid = child.id() as i32;
    // process_group(0) makes the child PID its PGID. A negative PID signals
    // only that group, including descendants which inherited it.
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }

    let group_error = io::Error::last_os_error();
    if group_error.raw_os_error() != Some(libc::ESRCH) {
        return Err(group_error);
    }

    // The group is gone. Reap an exited leader instead of signalling a
    // potentially reused PID. A live leader may have changed its group.
    if child.try_status()?.is_some() {
        return Ok(());
    }
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(test, unix))]
pub(crate) fn pid_exists(pid: u32) -> bool {
    // Tests only check processes they spawned themselves.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(all(test, unix))]
pub(crate) async fn wait_for_pid(
    path: std::path::PathBuf,
    timeout: std::time::Duration,
) -> Option<u32> {
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(pid) = text.trim().parse()
        {
            return Some(pid);
        }
        if Instant::now() >= deadline {
            return None;
        }
        smol::Timer::after(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(all(test, unix))]
pub(crate) async fn pid_exited(pid: u32, timeout: std::time::Duration) -> bool {
    use std::time::Instant;

    let deadline = Instant::now() + timeout;
    while pid_exists(pid) && Instant::now() < deadline {
        smol::Timer::after(std::time::Duration::from_millis(10)).await;
    }
    !pid_exists(pid)
}

#[cfg(all(test, unix, any(target_os = "freebsd", target_os = "linux")))]
mod tests {
    use super::*;

    const PROBE: &str = "TGPI_PDEATHSIG_PROBE";

    #[test]
    fn spawned_child_arms_the_parent_death_signal() {
        // The probe is this same test binary, started through `command`, so it exits
        // non-zero unless the kernel already holds the armed signal for it.
        let exe = std::env::current_exe().expect("current test binary");
        let mut child = command(&exe)
            .args([
                "--exact",
                "pi::process::tests::probe_reports_the_armed_signal",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .spawn()
            .expect("spawn probe");
        let status = smol::block_on(child.status()).expect("probe status");
        assert!(status.success(), "probe reported {status}");
    }

    #[test]
    fn probe_reports_the_armed_signal() {
        if std::env::var_os(PROBE).is_none() {
            return;
        }
        assert_eq!(
            parent_death_signal().expect("read the armed parent-death signal"),
            PARENT_DEATH_SIGNAL
        );
    }
}
