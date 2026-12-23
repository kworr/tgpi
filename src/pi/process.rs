//! Process ownership and cleanup for Pi subprocesses.
//!
//! Each child leads a new process group on Unix. Cleanup signals that group,
//! so descendants started by Pi do not survive their direct parent.

use std::io;
use std::path::Path;

use smol::process::{Child, Command};

/// Build a command whose child owns a distinct process group on Unix.
pub fn command(program: &Path) -> Command {
    let mut inner = std::process::Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        inner.process_group(0);
    }
    Command::from(inner)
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
