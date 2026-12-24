#![deny(unsafe_op_in_unsafe_fn)]
use process_wrap::std::{ChildWrapper, CommandWrap};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus},
};

pub mod calendar;
mod endpoint;
pub use endpoint::{
    PrivateListener, SharedClientStream, SharedListener, SharedServerStream, connect_shared,
    peer_pid,
};
pub mod credentials;
mod filesystem;
pub use filesystem::{VolumeSpace, publish_directory, volume_space};
#[cfg(windows)]
pub use filesystem::{
    file_allocation, replace_with_shared_readers, require_single_file_link, volume_kind,
};
mod activity;
#[cfg(any(windows, target_os = "macos"))]
pub mod cpu_load;
mod memory;
#[cfg(target_os = "macos")]
pub use activity::background_thermal_ready;
pub use activity::{HostActivity, Observation, game_supported, host_activity};
pub use memory::{AppleActivity, UnifiedMemory, UnifiedPressure, apple_activity, unified_memory};
#[cfg(windows)]
pub mod appcontainer;
#[cfg(windows)]
mod job_guard;
#[cfg(windows)]
pub use job_guard::{check_live_job_process, check_supervised_parent, current_process_birth};
#[cfg(windows)]
pub fn kernel_uptime_ms() -> u64 {
    // SAFETY: this read-only Windows API takes no arguments or buffers.
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}
mod listener_identity;
#[cfg(windows)]
pub use listener_identity::windows_process_generation;
pub use listener_identity::{ListenerProcess, local_connection, local_listener};
mod usage;
#[cfg(windows)]
pub use usage::current_process_working_set;
pub use usage::process_has_exited;
pub use usage::{ProcessUsage, process_usage};
#[cfg(unix)]
mod python_guard;
#[cfg(all(windows, feature = "qa-display"))]
pub mod qa_display;
#[cfg(windows)]
pub mod windows_sensors;
#[cfg(unix)]
pub use python_guard::guard_sidecar;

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
    termination_stage: &'static str,
    #[cfg(unix)]
    retired_error: Option<i32>,
    #[cfg(windows)]
    _lifetime: job_guard::LifetimeJob,
}

impl OwnedProcess {
    pub fn spawn(command: Command) -> io::Result<Self> {
        Self::spawn_with_limits(
            command,
            #[cfg(windows)]
            None,
        )
    }

    /// Limit the owned Windows tree before its first instruction.
    #[cfg(windows)]
    pub fn spawn_with_cpu_cap(command: Command, cap: u8) -> io::Result<Self> {
        Self::spawn_with_limits(command, Some(cap))
    }

    fn spawn_with_limits(command: Command, #[cfg(windows)] cap: Option<u8>) -> io::Result<Self> {
        let mut wrapped = CommandWrap::from(command);
        #[cfg(windows)]
        let lifetime = job_guard::LifetimeJob::new(cap)?;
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
            termination_stage: "spawned",
            #[cfg(unix)]
            retired_error: None,
            #[cfg(windows)]
            _lifetime: lifetime,
        })
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child
            .as_mut()
            .ok_or_else(|| io::Error::other("child is already retired"))?
            .try_wait()
    }

    /// Last native cleanup operation. Contains no paths, command arguments or environment.
    pub fn termination_stage(&self) -> &'static str {
        self.termination_stage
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
        #[cfg(unix)]
        if let Some(errno) = self.retired_error {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };
        self.termination_stage = "signal_owned_tree";
        if let Err(error) = child.start_kill() {
            #[cfg(unix)]
            if error.raw_os_error() == Some(libc::EPERM) {
                return self.collect_after_eperm();
            }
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
        #[cfg(unix)]
        {
            // The group wrapper can reap the leader before reporting a later wait
            // error. Retire signalling rights before wait so Drop cannot signal a
            // group whose numeric ID has since been reused.
            self.termination_stage = "wait_owned_group";
            let result = self.child.take().expect("checked above").wait();
            self.retired_result(result)
        }
        #[cfg(windows)]
        {
            self.termination_stage = "wait_owned_job";
            // The job wrapper's try_wait can consume its last completion packet.
            // Poll the original process handle and require an empty outer job
            // instead of waiting for another notification. A deadline is never
            // evidence of termination. Retain the job on any failed observation.
            let start = std::time::Instant::now();
            loop {
                if let Some(status) = self.try_wait()?
                    && self.active_members()? == 0
                {
                    self.child = None;
                    return Ok(Some(status));
                }
                if start.elapsed() >= std::time::Duration::from_secs(8) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "owned job did not terminate",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[cfg(unix)]
    fn retired_result(&mut self, result: io::Result<ExitStatus>) -> io::Result<Option<ExitStatus>> {
        if let Err(error) = &result {
            self.retired_error = Some(error.raw_os_error().unwrap_or(libc::EIO));
        }
        result.map(Some)
    }

    #[cfg(unix)]
    fn collect_after_eperm(&mut self) -> io::Result<Option<ExitStatus>> {
        use std::time::{Duration, Instant};
        // EOF can precede a waitable status. On Darwin a group of processes
        // already exiting can reject the signal during this transition. Poll
        // only kernel observations; expiry preserves the permission failure.
        let deadline = Instant::now() + Duration::from_millis(500);
        let pid = self.id().expect("unreaped owner");
        self.termination_stage = "eperm_observe_owned_leader";
        while !exited_leader(pid, true)? {
            if !wait_for_exit_transition(deadline) {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
        }
        // Darwin can report EPERM for a group consisting only of the zombie
        // leader. Collect precisely this leader via the native child. Waiting on
        // the group could block on surviving members for which signalling failed.
        let mut leader = self.child.take().expect("unreaped owner").into_inner();
        self.termination_stage = "eperm_wait_owned_leader";
        let result = leader.wait().and_then(|status| {
            loop {
                // SAFETY: the saved positive PGID identifies a group to query.
                // Signal zero cannot terminate or change even a recycled group.
                let error = if unsafe { libc::killpg(pid as libc::pid_t, 0) } == 0 {
                    self.termination_stage = "eperm_retired_group_still_present";
                    io::Error::from_raw_os_error(libc::EPERM)
                } else {
                    self.termination_stage = "eperm_query_retired_group";
                    io::Error::last_os_error()
                };
                match error.raw_os_error() {
                    Some(libc::ESRCH) => return Ok(status),
                    Some(libc::EINTR | libc::EPERM) if wait_for_exit_transition(deadline) => {
                        continue;
                    }
                    _ => return Err(error),
                }
            }
        });
        self.retired_result(result)
    }
}

#[cfg(unix)]
fn wait_for_exit_transition(deadline: std::time::Instant) -> bool {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep(remaining.min(std::time::Duration::from_millis(5)));
    true
}

#[cfg(unix)]
fn exited_leader(pid: u32, nonblocking: bool) -> io::Result<bool> {
    let flags = libc::WEXITED | libc::WNOWAIT | if nonblocking { libc::WNOHANG } else { 0 };
    loop {
        // SAFETY: a zeroed siginfo_t is valid and supplies si_pid=0 if the OS
        // leaves the output untouched for WNOHANG. WNOWAIT retains PID ownership.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: info is writable, and pid is the unreaped child still owned by this caller.
        if unsafe { libc::waitid(libc::P_PID, pid, &mut info, flags) } == 0 {
            // SAFETY: waitid with WEXITED produces a child-status siginfo_t.
            // If no status was available, the initialized PID is zero.
            return Ok(unsafe { info.si_pid() } == pid as libc::pid_t);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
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
    use std::{os::unix::process::CommandExt, process::Stdio};

    fn held_command() -> Command {
        let mut command = Command::new("/bin/cat");
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        command
    }

    #[test]
    fn naturally_exited_group_preserves_leader_status() {
        let mut child = OwnedProcess::spawn(Command::new("/usr/bin/true")).unwrap();
        let pid = child.id().unwrap();
        assert!(exited_leader(pid, false).unwrap());
        assert!(child.terminate().unwrap().unwrap().success());
        assert!(child.terminate().unwrap().is_none());
    }

    #[test]
    fn eperm_requires_exited_leader_and_absent_group() {
        let mut owner = OwnedProcess::spawn(held_command()).unwrap();
        let pid = owner.id().unwrap();
        assert_eq!(
            owner.collect_after_eperm().unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(owner.id(), Some(pid));
        drop(owner.child.as_mut().unwrap().stdin().take());
        assert!(exited_leader(pid, false).unwrap());
        assert!(owner.collect_after_eperm().unwrap().unwrap().success());
        assert!(owner.terminate().unwrap().is_none());
    }

    #[test]
    fn eperm_during_exit_waits_for_positive_leader_status() {
        let mut owner = OwnedProcess::spawn(held_command()).unwrap();
        let stdin = owner.child.as_mut().unwrap().stdin().take().unwrap();
        let pid = owner.id().unwrap();
        assert!(!exited_leader(pid, true).unwrap());
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(stdin);
        });
        assert!(owner.collect_after_eperm().unwrap().unwrap().success());
        closer.join().unwrap();
        assert!(owner.terminate().unwrap().is_none());
    }

    #[test]
    fn retired_owner_never_signals_a_surviving_group_member() {
        let mut owner = OwnedProcess::spawn(held_command()).unwrap();
        let pid = owner.id().unwrap();
        // This process is a separate direct child of the test; the owner may
        // neither reap it nor destroy it after retiring its group ID.
        let mut member = held_command()
            .process_group(pid as libc::pid_t)
            .spawn()
            .unwrap();
        drop(owner.child.as_mut().unwrap().stdin().take());
        assert!(exited_leader(pid, false).unwrap());
        assert_eq!(
            owner.collect_after_eperm().unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        assert!(owner.id().is_none());
        assert_eq!(
            owner.terminate().unwrap_err().raw_os_error(),
            Some(libc::EPERM)
        );
        drop(owner);
        assert!(member.try_wait().unwrap().is_none());
        drop(member.stdin.take());
        assert!(member.wait().unwrap().success());
    }
}
/// Order staged file data before a subsequent APFS rename and full directory sync.
pub fn sync_before_atomic_replace(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CStr, mem::MaybeUninit, os::fd::AsRawFd};
        let mut stat = MaybeUninit::<libc::statfs>::uninit();
        let descriptor = file.as_raw_fd();
        // SAFETY: fstatfs writes its fixed-size result only on success.
        if unsafe { libc::fstatfs(descriptor, stat.as_mut_ptr()) } == 0 {
            let stat = unsafe { stat.assume_init() };
            // The kernel writes a bounded, NUL-terminated filesystem name.
            if unsafe { CStr::from_ptr(stat.f_fstypename.as_ptr()) } == c"apfs"
                // SAFETY: F_BARRIERFSYNC takes no additional argument.
                && unsafe { libc::fcntl(descriptor, libc::F_BARRIERFSYNC) } == 0
            {
                return Ok(());
            }
        }
    }
    file.sync_all()
}
