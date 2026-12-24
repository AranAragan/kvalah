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
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
    JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation, SetInformationJobObject,
};

/// process-wrap handles suspended launch, group kill and waiting. This outer unnamed
/// non-inheritable job also ends the whole tree if the supervisor itself is terminated.
#[derive(Clone, Debug)]
pub(crate) struct LifetimeJob(Arc<OwnedHandle>);
impl LifetimeJob {
    pub(crate) fn new(cpu_cap: Option<u8>) -> io::Result<Self> {
        if cpu_cap.is_some_and(|cap| !(1..=25).contains(&cap)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid lab CPU cap",
            ));
        }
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
        if let Some(cap) = cpu_cap {
            let mut rate = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
                ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE
                    | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
                ..Default::default()
            };
            rate.Anonymous.CpuRate = u32::from(cap) * 100;
            // SAFETY: the job and correctly typed rate information are live.
            if unsafe {
                SetInformationJobObject(
                    h.as_raw_handle(),
                    JobObjectCpuRateControlInformation,
                    (&rate as *const JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                    size_of_val(&rate) as u32,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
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

#[cfg(test)]
mod cpu_tests {
    use super::*;
    use windows_sys::Win32::System::JobObjects::QueryInformationJobObject;

    #[test]
    fn windows_job_installs_the_hard_cap_before_a_child_is_created() -> io::Result<()> {
        assert!(LifetimeJob::new(Some(0)).is_err());
        assert!(LifetimeJob::new(Some(26)).is_err());
        let job = LifetimeJob::new(Some(12))?;
        let mut info = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
        // SAFETY: the job is live, and the supplied buffer matches the information class.
        if unsafe {
            QueryInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectCpuRateControlInformation,
                (&mut info as *mut JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                size_of_val(&info) as u32,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        assert_eq!(
            info.ControlFlags,
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP
        );
        // SAFETY: the returned flags select the CpuRate union field.
        assert_eq!(unsafe { info.Anonymous.CpuRate }, 1200);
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

pub(super) fn birth(process: HANDLE) -> io::Result<u64> {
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

/// Match a running member of a Windows Job against the child originally launched.
pub fn check_live_job_process(id: u32, created: u64, image: &std::path::Path) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::WAIT_TIMEOUT,
        System::{
            JobObjects::IsProcessInJob,
            Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                WaitForSingleObject,
            },
        },
    };
    if id == 0 || created == 0 || !image.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "incomplete observed process identity",
        ));
    }
    // SAFETY: read-only process and wait access. This handle grants no signalling rights.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            id,
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ownership of a live process handle was transferred by OpenProcess.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut attached = 0;
    // SAFETY: the process is owned for the duration of the call and the output is initialized.
    let live = unsafe {
        IsProcessInJob(process.as_raw_handle(), ptr::null_mut(), &mut attached) != 0
            && attached != 0
            && WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT
    };
    if !live
        || birth(process.as_raw_handle())? != created
        || process_image(&process)?.canonicalize()? != image.canonicalize()?
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "observed process differs from its owned launch",
        ));
    }
    Ok(())
}

fn process_image(process: &OwnedHandle) -> io::Result<std::path::PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;

    let mut path = vec![0; 32768];
    let mut len = path.len() as u32;
    // SAFETY: the requested capacity fits the live, writable UTF-16 buffer.
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut len)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(OsString::from_wide(&path[..len as usize]).into())
}

/// Verify the protected launch boundary with process and Job facts from Windows.
pub fn check_supervised_parent(expected: (u32, u64)) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            JobObjects::IsProcessInJob,
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };
    let failure = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "protected supervisor process not confirmed",
        )
    };
    let mut member = 0;
    // SAFETY: the current pseudo-handle and writable output are valid for this call.
    if unsafe { IsProcessInJob(GetCurrentProcess(), ptr::null_mut(), &mut member) } == 0
        || member == 0
    {
        return Err(failure());
    }
    // SAFETY: this operation creates a new snapshot handle, with no borrowed pointer.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful creation transfers ownership of this snapshot.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut item = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot and initialized structure remain valid through enumeration.
    let mut present = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut item) };
    while present != 0 && item.th32ProcessID != std::process::id() {
        // SAFETY: same live snapshot and correctly sized output as above.
        present = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut item) };
    }
    if present == 0 || item.th32ParentProcessID != expected.0 {
        return Err(failure());
    }
    // SAFETY: this asks for query access only and returns a new owned handle on success.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, expected.0) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ownership was transferred by OpenProcess.
    let parent = unsafe { OwnedHandle::from_raw_handle(raw) };
    if birth(parent.as_raw_handle())? != expected.1 {
        return Err(failure());
    }
    let image = process_image(&parent)?.canonicalize()?;
    if image != std::env::current_exe()?.canonicalize()? {
        return Err(failure());
    }
    Ok(())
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
