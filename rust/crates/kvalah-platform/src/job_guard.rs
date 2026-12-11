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
