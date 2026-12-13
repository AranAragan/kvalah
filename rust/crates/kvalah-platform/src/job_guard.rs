use process_wrap::std::{CommandWrap, CommandWrapper};
use std::{
    io,
    mem::size_of_val,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    process::{Child, Command},
    ptr,
    sync::Arc,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

/// process-wrap handles suspended launch, group kill and waiting. This outer unnamed
/// non-inheritable job also ends the whole tree if the supervisor itself is terminated.
#[derive(Clone, Debug)]
pub(crate) struct LifetimeJob(Arc<OwnedHandle>);
impl LifetimeJob {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: both optional arguments are null; the result is an anonymous non-inheritable job.
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful CreateJobObjectW transfers ownership of one handle to the caller.
        let h = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: handle and pointer are live; size and information class match the actual struct.
        if unsafe {
            SetInformationJobObject(
                h.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Arc::new(h)))
    }
}
impl CommandWrapper for LifetimeJob {
    fn post_spawn(
        &mut self,
        _: &mut Command,
        child: &mut Child,
        _: &CommandWrap,
    ) -> io::Result<()> {
        // SAFETY: the job and suspended child are owned and live. JobObject's subsequent
        // wrap_child hook resumes the child only after this post_spawn hook succeeds.
        if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            child.kill()?;
            child.wait()?;
            return Err(error);
        }
        Ok(())
    }
}

use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::{
        JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject, TerminateJobObject,
        },
        Threading::{GetCurrentProcess, GetProcessTimes},
    },
};

fn birth(process: HANDLE) -> io::Result<u64> {
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: pseudo-handle or borrowed live process handle and four distinct writable outputs.
    if unsafe { GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

pub fn current_process_birth() -> io::Result<u64> {
    // SAFETY: GetCurrentProcess returns a process-local pseudo-handle.
    birth(unsafe { GetCurrentProcess() })
}

impl super::OwnedProcess {
    /// Read creation time from the handle retained at spawn, never by reopening a PID.
    pub fn process_birth(&self) -> io::Result<u64> {
        let handle = self
            .child
            .as_ref()
            .and_then(|c| c.process_handle())
            .ok_or_else(|| io::Error::other("missing child handle"))?;
        birth(handle.as_raw_handle())
    }

    pub(super) fn active_members(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: this unnamed job remains owned for the entire query. Buffer and class agree.
        if unsafe {
            QueryInformationJobObject(
                self._lifetime.0.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.ActiveProcesses)
    }

    /// The caller can only collect descendants of this suspended-at-enrolment root.
    /// Never kill a live root on a failed health check. Retain the job handle until zero.
    /// Success retires the child. Further terminate calls are idempotent.
    pub fn drain_after_exit(&mut self, timeout: std::time::Duration) -> io::Result<u32> {
        if self.try_wait()?.is_none() {
            return Err(io::Error::other("supervised root still live"));
        }
        let initial = self.active_members()?;
        if initial > 0 {
            // SAFETY: private job handle. No caller-supplied PID or job name is used.
            if unsafe { TerminateJobObject(self._lifetime.0.as_raw_handle(), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let start = std::time::Instant::now();
            while self.active_members()? != 0 {
                if start.elapsed() >= timeout {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "owned job did not drain",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        // The root handle has reported exit and the retained outer job is empty.
        // JobObjectChild::try_wait can consume the final completion packet.
        // Retire this wrapper now so Drop cannot wait for another packet.
        self.child = None;
        self.termination_stage = "retired_empty_job";
        Ok(initial)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OwnedProcess;
    use std::{
        process::Stdio,
        time::{Duration, Instant},
    };

    // This drains the completion port before retirement. Waiting for an
    // additional completion packet here would otherwise block Drop forever.
    #[test]
    fn polled_and_drained_job_retires_without_another_wait() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg("--list").stdin(Stdio::null()).stdout(Stdio::null());
        let mut child = OwnedProcess::spawn(cmd).unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..16 {
            assert!(child.try_wait().unwrap().unwrap().success());
        }
        child.drain_after_exit(Duration::from_secs(3)).unwrap();
        assert_eq!(child.active_members().unwrap(), 0);
        assert!(child.terminate().unwrap().is_none());
        assert!(child.id().is_none());
    }

    #[test]
    fn terminating_an_already_polled_root_observes_the_retained_job() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.arg("--list").stdin(Stdio::null()).stdout(Stdio::null());
        let mut child = OwnedProcess::spawn(cmd).unwrap();
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..16 {
            assert!(child.try_wait().unwrap().unwrap().success());
        }
        let status = child.terminate().unwrap().unwrap();
        assert!(status.success());
        assert_eq!(child.active_members().unwrap(), 0);
        assert!(child.terminate().unwrap().is_none());
    }
}
