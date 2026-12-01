#![deny(unsafe_op_in_unsafe_fn)]
use process_wrap::std::{ChildWrapper, CommandWrap};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus},
};

mod endpoint;
pub use endpoint::PrivateListener;
#[cfg(windows)]
mod job_guard;
mod usage;
pub use usage::{ProcessUsage, process_usage};

/// The caller supplies a trusted, locally configured interpreter. Never search PATH or
/// canonicalize away a venv's interpreter symlink (it determines sys.prefix).
pub fn interpreter(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    let python = stem.strip_prefix("python").is_some_and(|suffix| {
        suffix.is_empty()
            || suffix.starts_with('3') && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    });
    if !path.is_absolute() || path.to_str().is_none() || !python || !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute Python executable",
        ));
    }
    Ok(path.to_owned())
}

pub struct OwnedProcess {
    child: Option<Box<dyn ChildWrapper>>,
    #[cfg(windows)]
    _lifetime: job_guard::LifetimeJob,
}

impl OwnedProcess {
    pub fn spawn(command: Command) -> io::Result<Self> {
        let mut wrapped = CommandWrap::from(command);
        #[cfg(windows)]
        let lifetime = job_guard::LifetimeJob::new()?;
        #[cfg(windows)]
        wrapped
            .wrap(process_wrap::std::CreationFlags(
                windows::Win32::System::Threading::CREATE_NO_WINDOW
                    | windows::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS,
            ))
            .wrap(lifetime.clone())
            .wrap(process_wrap::std::JobObject);
        #[cfg(unix)]
        wrapped.wrap(process_wrap::std::ProcessGroup::leader());
        let child = wrapped.spawn()?;
        #[cfg(unix)]
        {
            // SAFETY: the only PID passed here is a child handle we just created and have
            // not reaped. This best-effort priority decrease follows Node os.setPriority.
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, child.id(), 10);
            }
        }
        Ok(Self {
            child: Some(child),
            #[cfg(windows)]
            _lifetime: lifetime,
        })
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    pub fn take_pipes(&mut self) -> io::Result<(ChildStdin, ChildStdout, ChildStderr)> {
        let missing = || io::Error::other("child pipe unavailable");
        let child = self.child.as_mut().ok_or_else(missing)?;
        Ok((
            child.stdin().take().ok_or_else(missing)?,
            child.stdout().take().ok_or_else(missing)?,
            child.stderr().take().ok_or_else(missing)?,
        ))
    }

    /// The owner never reaps the leader before signalling its group. Its PID or
    /// group ID therefore cannot have been recycled when termination is requested.
    pub fn terminate(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        if let Err(error) = child.start_kill() {
            // Darwin can remove the last live group member before the parent
            // has collected the leader's exit status. ESRCH from killpg only
            // means there is nothing left to signal. The wait below is required.
            #[cfg(unix)]
            let already_exited = error.raw_os_error() == Some(libc::ESRCH);
            #[cfg(windows)]
            let already_exited = error.kind() == io::ErrorKind::NotFound;
            if !already_exited {
                return Err(error);
            }
        }
        let status = child.wait()?;
        self.child = None;
        Ok(Some(status))
    }
}
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

pub struct HostSensors {
    pub os: &'static str,
    pub arch: &'static str,
    pub cpu_threads: usize,
}
pub fn host_sensors() -> io::Result<HostSensors> {
    Ok(HostSensors {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        cpu_threads: std::thread::available_parallelism()?.get(),
    })
}

#[cfg(windows)]
pub use endpoint::{PrivateDir, private_tempdir};

#[cfg(unix)]
pub fn private_tempdir() -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("kvalah-rust-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

#[cfg(all(unix, test))]
mod process_tests {
    use super::*;

    #[test]
    fn naturally_exited_group_preserves_leader_status() {
        let mut child = OwnedProcess::spawn(Command::new("/usr/bin/true")).unwrap();
        let pid = child.id().unwrap();
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
        loop {
            // SAFETY: pid refers to the still-owned, unreaped child. waitid writes
            // to the aligned buffer. WNOWAIT leaves the real status for terminate().
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                break;
            }
            assert_eq!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::Interrupted
            );
        }
        assert!(child.terminate().unwrap().unwrap().success());
        assert!(child.terminate().unwrap().is_none());
    }
}
