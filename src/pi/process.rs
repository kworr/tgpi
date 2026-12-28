//! Process ownership and cleanup for Pi subprocesses.
//!
//! Each child leads a new process group on Unix. Cleanup signals that group,
//! so descendants started by Pi do not survive their direct parent. Cleanup on
//! `SIGTERM`/`SIGINT` runs in the usual dispose path; a parent that dies without
//! one (a panic under `panic = "abort"`, or `SIGKILL`) instead relies on the
//! parent-death signal, armed in the child before it execs Pi, and on Pi's own
//! shutdown: the child's stdin closes with the dead parent and it exits on EOF.
//!
//! Both of those cover the direct child. Its own descendants are stopped only as
//! far as Pi's dispose reaches, and a descendant that left Pi's process group is
//! signalled by neither path.

use std::io;
use std::path::Path;

use stacked_errors::StackableErr;

use smol::process::{Child, Command};

use crate::error::Result;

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
#[cfg_attr(
    not(any(target_os = "freebsd", target_os = "linux")),
    allow(unused_variables)
)]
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
///
/// The handle must not have been reaped yet: once the leader is reaped its numeric
/// process group ID may be reused by an unrelated group.
pub fn terminate(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    {
        signal(child, libc::SIGTERM)
    }
    #[cfg(not(unix))]
    {
        child.kill().stack_err("failed to terminate child process")
    }
}

/// Kill the child's own process group on Unix, never the caller's group.
///
/// Like [`terminate`], this must only be called before the child is reaped.
pub fn kill(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    {
        signal(child, libc::SIGKILL)
    }
    #[cfg(not(unix))]
    {
        child.kill().stack_err("failed to kill child process")
    }
}

#[cfg(unix)]
fn signal(child: &mut Child, signal: i32) -> Result<()> {
    // Precondition from the public callers: a reaped child's group ID may belong to
    // another process, so never signal one.
    let pid = child.id() as i32;
    // process_group(0) makes the child PID its PGID. A negative PID signals
    // only that group, including descendants which inherited it.
    if unsafe { libc::kill(-pid, signal) } == 0 {
        return Ok(());
    }

    let group_error = io::Error::last_os_error();
    if group_error.raw_os_error() != Some(libc::ESRCH) {
        return Err(stacked_errors::Error::from_err(group_error)
            .add_err("failed to signal pi process group"));
    }

    // The group is gone. Reap an exited leader instead of signalling a
    // potentially reused PID. A live leader may have changed its group.
    if child.try_status().stack()?.is_some() {
        return Ok(());
    }
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(stacked_errors::Error::from_err(io::Error::last_os_error())
            .add_err("failed to signal child process"))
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
    use std::os::unix::process::CommandExt as _;
    use std::path::Path;
    use std::time::Duration;

    use super::*;

    /// Tells the probe run of this same test binary which role it plays.
    const PROBE: &str = "TGPI_PDEATHSIG_PROBE";
    /// Where the probe parent writes the pid of the child it leaves behind.
    const PIDFILE: &str = "TGPI_PDEATHSIG_PIDFILE";

    #[test]
    fn the_arming_call_sets_the_signal_before_exec() {
        // Runs in the forked child: arm the signal the same way `command` does and read it
        // back. A kernel that refuses or ignores the call fails the spawn, not an assertion.
        let mut probe = std::process::Command::new("/bin/sh");
        probe.arg("-c").arg("exit 0");
        // SAFETY: the hook only issues syscalls, which an async-signal-safe child hook may do.
        unsafe {
            probe.pre_exec(|| {
                arm_parent_death_signal(libc::getppid())?;
                let armed = parent_death_signal()?;
                if armed != PARENT_DEATH_SIGNAL {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(())
            });
        }
        let status = probe.status().expect("spawn the armed probe");
        assert!(status.success(), "armed probe reported {status}");
    }

    #[test]
    fn child_dies_when_its_parent_exits() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let pidfile = dir.path().join("child.pid");
        let exe = std::env::current_exe().expect("current test binary");
        let status = std::process::Command::new(exe)
            .args([
                "--exact",
                "pi::process::tests::probe_parent_that_leaves_a_child",
                "--nocapture",
            ])
            .env(PROBE, "parent")
            .env(PIDFILE, &pidfile)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run the probe parent");
        assert!(status.success(), "probe parent reported {status}");

        let pid = smol::block_on(wait_for_pid(pidfile, Duration::from_secs(5)))
            .expect("probe parent wrote the child pid");
        assert!(
            smol::block_on(pid_exited(pid, Duration::from_secs(5))),
            "child {pid} outlived the parent that spawned it"
        );
    }

    /// Probe role: spawn a child the way tgpi spawns Pi, report its pid, and exit at once
    /// without disposing it. The parent-death signal must be what removes the child.
    #[test]
    fn probe_parent_that_leaves_a_child() {
        if std::env::var_os(PROBE).as_deref() != Some(std::ffi::OsStr::new("parent")) {
            return;
        }
        let pidfile = std::env::var(PIDFILE).expect("pid file path");
        let child = command(Path::new("/bin/sleep"))
            .arg("30")
            .spawn()
            .expect("spawn the probe child");
        std::fs::write(pidfile, child.id().to_string()).expect("write the child pid");
    }
}
