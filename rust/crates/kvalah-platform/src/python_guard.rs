use crate::interpreter;
use std::{
    io,
    path::Path,
    process::{Command, Stdio},
};

/// A dedicated process-group leader, started by `OwnedProcess`, retains the
/// parent's stdin pipe in addition to the child. Pipe hangup ends this group
/// even when the Python import has stopped consuming stdin.
pub fn guard_sidecar(python: &Path) -> io::Result<()> {
    let python = interpreter(python)?;
    // SAFETY: these process identity operations require no arguments.
    let group = unsafe { libc::getpid() };
    if group <= 1 || unsafe { libc::getpgrp() } != group {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "sidecar guard must own its process group",
        ));
    }
    let mut child = Command::new(python)
        .args(["-u", "-m", "kvalah_compute.sidecar"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut owner_pipe = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: 0,
        revents: 0,
    };
    loop {
        // SAFETY: owner_pipe is a live one-element poll array. The guard
        // never reads stdin and checks hangup independently of Python.
        let polled = unsafe { libc::poll(&mut owner_pipe, 1, 50) };
        if polled < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        let owner_gone = owner_pipe.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        if polled < 0 || owner_gone || !matches!(child.try_wait(), Ok(None)) {
            // SAFETY: group is this still-living guard's private PGID. No
            // process lookup or externally supplied PID takes part.
            if unsafe { libc::killpg(group, libc::SIGKILL) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
    }
}
