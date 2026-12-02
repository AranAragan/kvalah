use crate::interpreter;
use std::{
    io,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::Duration,
};

/// The private group leader watches its kernel parent independently of JSONL
/// I/O. If the Worker dies, the kernel reparents the guard even when Python
/// has unread requests in its stdin buffer.
pub fn guard_sidecar(python: &Path, owner: u32) -> io::Result<()> {
    let python = interpreter(python)?;
    let owner = libc::pid_t::try_from(owner).map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: these process identity operations require no arguments.
    let group = unsafe { libc::getpid() };
    if owner <= 1 || group <= 1 || unsafe { libc::getpgrp() } != group {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "sidecar guard must own its process group",
        ));
    }
    let owner_is_parent = || {
        // SAFETY: the kernel returns the current parent identifier. This
        // comparison neither looks up an external PID nor signals the parent.
        unsafe { libc::getppid() == owner }
    };
    if !owner_is_parent() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "sidecar guard owner is no longer its parent",
        ));
    }
    let mut child = Command::new(python)
        .args(["-u", "-m", "kvalah_compute.sidecar"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    while owner_is_parent() && matches!(child.try_wait(), Ok(None)) {
        thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: group is this still-living guard's private PGID. No external
    // PID is used to signal or select processes.
    if unsafe { libc::killpg(group, libc::SIGKILL) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
