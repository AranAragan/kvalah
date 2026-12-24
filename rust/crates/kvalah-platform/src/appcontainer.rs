//! Windows process primitives for a pre-provisioned, zero-capability AppContainer.
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString, c_void},
    io,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    slice,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{
            Authorization::ConvertSidToStringSidW, EqualSid, FreeSid, GetLengthSid,
            GetTokenInformation, Isolation::DeriveAppContainerSidFromAppContainerName, PSID,
            SECURITY_CAPABILITIES, TOKEN_APPCONTAINER_INFORMATION, TOKEN_GROUPS,
            TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TokenAppContainerSid, TokenCapabilities,
            TokenIsAppContainer,
        },
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
        System::{
            Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
            JobObjects::{
                CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
                JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_CPU_RATE_CONTROL_INFORMATION,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
                JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
                QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            },
            Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
            Threading::{
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DETACHED_PROCESS,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
                GetExitCodeProcess, GetProcessIoCounters, GetProcessMitigationPolicy, IO_COUNTERS,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken,
                PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                PROC_THREAD_ATTRIBUTE_JOB_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                PROCESS_INFORMATION, ProcessChildProcessPolicy, QueryFullProcessImageNameW,
                ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
                WaitForSingleObject,
            },
        },
    },
    core::BOOL,
};

/// Retain the restricted environment used by the isolated laboratory helpers.
pub fn laboratory_environment(folder: &Path) -> io::Result<BTreeMap<&'static str, OsString>> {
    let mut environment = BTreeMap::new();
    for name in ["SystemRoot", "SystemDrive", "windir", "OS"] {
        let value = std::env::var_os(name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing Windows environment member {name}"),
            )
        })?;
        environment.insert(name, value);
    }
    let system32 = PathBuf::from(&environment["SystemRoot"])
        .join("System32")
        .into_os_string();
    environment.insert("PATH", system32);
    for name in ["LOCALAPPDATA", "TEMP", "TMP"] {
        environment.insert(name, folder.as_os_str().to_owned());
    }
    Ok(environment)
}

pub struct Launch<'a> {
    pub package: &'a str,
    pub executable: &'a Path,
    pub working_directory: &'a Path,
    pub arguments: &'a [&'a OsStr],
    pub environment: BTreeMap<&'a str, OsString>,
    pub cpu_percent: u8,
    pub process_memory: usize,
}

pub struct Process {
    // Closing the unnamed job terminates its entire membership.
    job: OwnedHandle,
    process: OwnedHandle,
    pid: u32,
    creation_ticks: u64,
    before_resume_ns: u64,
    initial_read_bytes: u64,
    sid: Vec<u8>,
}

pub struct Drained {
    pub members: u32,
    pub rechecks: u32,
}

fn denied(stage: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, stage)
}

fn own_job(
    accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
) -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
    if accounting.TotalProcesses != 1 || accounting.ActiveProcesses > 1 {
        return Err(denied("unexpected AppContainer Job membership"));
    }
    Ok(accounting)
}

fn job_drain_deadline() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "AppContainer Job drain deadline")
}

fn wait_for_own_job_exit(
    deadline: Instant,
    mut accounting: impl FnMut() -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>,
    mut root_exited: impl FnMut() -> io::Result<bool>,
    mut now: impl FnMut() -> Instant,
    mut wait: impl FnMut(Duration),
) -> io::Result<Drained> {
    let mut rechecks = 0;
    loop {
        if now() > deadline {
            return Err(job_drain_deadline());
        }
        let info = own_job(accounting()?)?;
        if now() > deadline {
            return Err(job_drain_deadline());
        }
        let complete = info.ActiveProcesses == 0 && root_exited()?;
        let remaining = deadline
            .checked_duration_since(now())
            .ok_or_else(job_drain_deadline)?;
        if complete {
            return Ok(Drained {
                members: info.TotalProcesses,
                rechecks,
            });
        }
        if remaining.is_zero() {
            return Err(job_drain_deadline());
        }
        rechecks += 1;
        wait(Duration::from_millis(10).min(remaining));
    }
}

fn os_failure(stage: &'static str) -> io::Error {
    let cause = io::Error::last_os_error();
    io::Error::new(cause.kind(), format!("{stage}: {cause}"))
}

fn ok(value: BOOL, stage: &'static str) -> io::Result<()> {
    if value == 0 {
        Err(os_failure(stage))
    } else {
        Ok(())
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut encoded = value.encode_wide().collect::<Vec<_>>();
    if encoded.contains(&0) {
        return Err(denied("AppContainer string contains a NUL"));
    }
    encoded.push(0);
    Ok(encoded)
}

fn quote_argument(argument: &OsStr, output: &mut Vec<u16>) -> io::Result<()> {
    const SLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    output.push(QUOTE);
    let mut slashes = 0;
    for unit in argument.encode_wide() {
        if unit == 0 {
            return Err(denied("AppContainer argument contains a NUL"));
        }
        if unit == SLASH {
            slashes += 1;
        } else {
            let count = if unit == QUOTE {
                2 * slashes + 1
            } else {
                slashes
            };
            output.extend(std::iter::repeat_n(SLASH, count));
            output.push(unit);
            slashes = 0;
        }
    }
    output.extend(std::iter::repeat_n(SLASH, 2 * slashes));
    output.push(QUOTE);
    Ok(())
}

fn environment(values: BTreeMap<&str, OsString>) -> io::Result<Vec<u16>> {
    let mut sorted = BTreeMap::new();
    for (name, value) in values {
        if name.is_empty()
            || name.contains('=')
            || sorted.insert(name.to_uppercase(), (name, value)).is_some()
        {
            return Err(denied("invalid AppContainer environment"));
        }
    }
    let mut block = Vec::new();
    for (name, value) in sorted.into_values() {
        let name = wide(OsStr::new(name))?;
        block.extend_from_slice(&name[..name.len() - 1]);
        block.push(b'=' as u16);
        block.extend(wide(&value)?);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

struct Sid(PSID);
impl Sid {
    fn derive(package: &str) -> io::Result<Self> {
        let package = wide(OsStr::new(package))?;
        let mut raw = null_mut();
        // SAFETY: the package string is terminated and the result is written to a live pointer.
        let status =
            unsafe { DeriveAppContainerSidFromAppContainerName(package.as_ptr(), &mut raw) };
        if status < 0 || raw.is_null() {
            return Err(io::Error::other(format!(
                "derive AppContainer SID: HRESULT {status:#010x}"
            )));
        }
        Ok(Self(raw))
    }

    fn bytes(&self) -> io::Result<Vec<u8>> {
        // SAFETY: a successful derivation produced a live, valid SID allocation.
        let count = unsafe { GetLengthSid(self.0) } as usize;
        if !(8..=256).contains(&count) {
            return Err(denied("AppContainer SID length"));
        }
        // SAFETY: GetLengthSid measured this allocation before release.
        Ok(unsafe { slice::from_raw_parts(self.0.cast(), count) }.to_vec())
    }
}
impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: the SID returned by Userenv is owned by this object.
        unsafe {
            FreeSid(self.0);
        }
    }
}

/// Resolve the pre-provisioned package to the canonical SID string checked by the kernel.
pub fn canonical_sid(package: &str) -> io::Result<String> {
    let sid = Sid::derive(package)?;
    let mut text = null_mut();
    // SAFETY: sid is live, and the API allocates the returned UTF-16 string.
    ok(
        unsafe { ConvertSidToStringSidW(sid.0, &mut text) },
        "format AppContainer SID",
    )?;
    let result = (|| {
        if text.is_null() {
            return Err(denied("empty AppContainer SID string"));
        }
        let mut len = 0;
        // SAFETY: ConvertSidToStringSidW returns a terminated buffer. Stop at the first terminator.
        while len < 256 && unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        if len == 256 {
            return Err(denied("AppContainer SID string exceeds its bound"));
        }
        // SAFETY: exactly len UTF-16 units preceded the terminator in this same allocation.
        String::from_utf16(unsafe { slice::from_raw_parts(text, len) }).map_err(io::Error::other)
    })();
    // SAFETY: the output of ConvertSidToStringSidW uses LocalFree.
    unsafe {
        LocalFree(text.cast());
    }
    result
}

/// The raw counter and frequency shared by the scorer and the QA window.
pub fn performance_counter() -> io::Result<(u64, u64)> {
    let (mut tick, mut frequency) = (0, 0);
    // SAFETY: the two counters write signed 64-bit values through live buffers.
    unsafe {
        ok(QueryPerformanceCounter(&mut tick), "read QPC")?;
        ok(
            QueryPerformanceFrequency(&mut frequency),
            "read QPC frequency",
        )?;
    }
    if tick <= 0 || frequency <= 0 {
        return Err(denied("invalid QPC observation"));
    }
    Ok((tick as u64, frequency as u64))
}

/// The QPC epoch and unit used by the pinned Windows numerical interpreter.
pub fn monotonic_ns() -> io::Result<u64> {
    let (ticks, frequency) = performance_counter()?;
    (u128::from(ticks) * 1_000_000_000 / u128::from(frequency))
        .try_into()
        .map_err(io::Error::other)
}

/// Pipe duplicates with an explicit inheritance list. Only the dedicated
/// fragment supervisor creates these, so unrelated launches cannot inherit them.
struct StandardPipes([OwnedHandle; 3]);

impl StandardPipes {
    fn current() -> io::Result<Self> {
        let kinds = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        // SAFETY: querying the current process's standard handle table.
        let originals = kinds.map(|kind| unsafe { GetStdHandle(kind) });
        for (index, &handle) in originals.iter().enumerate() {
            if handle.is_null()
                || handle == INVALID_HANDLE_VALUE
                || originals[..index].contains(&handle)
                // SAFETY: GetFileType inspects a valid local handle or reports failure.
                || unsafe { GetFileType(handle) } != FILE_TYPE_PIPE
            {
                return Err(denied(
                    "isolated receiver requires three dedicated standard pipes",
                ));
            }
        }
        let duplicate = |source| -> io::Result<OwnedHandle> {
            let mut target = null_mut();
            // SAFETY: the input and output tables are those of this process.
            unsafe {
                let process = GetCurrentProcess();
                ok(
                    DuplicateHandle(
                        process,
                        source,
                        process,
                        &mut target,
                        0,
                        1,
                        DUPLICATE_SAME_ACCESS,
                    ),
                    "prepare explicit receiver pipe",
                )?;
                Ok(OwnedHandle::from_raw_handle(target))
            }
        };
        Ok(Self([
            duplicate(originals[0])?,
            duplicate(originals[1])?,
            duplicate(originals[2])?,
        ]))
    }

    fn handles(&self) -> [HANDLE; 3] {
        self.0.each_ref().map(AsRawHandle::as_raw_handle)
    }
}

struct Attributes(Vec<usize>);

impl Attributes {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: a null list requests only the required allocation extent.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
        }
        if !(1..=64 * 1024).contains(&bytes) {
            return Err(denied("AppContainer attribute extent"));
        }
        let mut raw = vec![0; bytes.div_ceil(size_of::<usize>())];
        // SAFETY: raw is aligned and has at least the required size.
        ok(
            unsafe {
                InitializeProcThreadAttributeList(raw.as_mut_ptr().cast(), count, 0, &mut bytes)
            },
            "initialize AppContainer attributes",
        )?;
        Ok(Self(raw))
    }

    fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    // The Windows attribute list borrows each value until process creation returns.
    unsafe fn set<T>(&mut self, attribute: u32, value: &T) -> io::Result<()> {
        // SAFETY: the caller keeps the typed value live in the required scope.
        ok(
            unsafe {
                UpdateProcThreadAttribute(
                    self.ptr(),
                    0,
                    attribute as usize,
                    (value as *const T).cast(),
                    size_of::<T>(),
                    null_mut(),
                    null_mut(),
                )
            },
            "set restricted AppContainer launch attribute",
        )
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the allocation contains an initialized attribute list.
        unsafe {
            DeleteProcThreadAttributeList(self.ptr());
        }
    }
}

fn job(cpu: u8, memory: usize) -> io::Result<OwnedHandle> {
    // SAFETY: both optional pointers are null, creating a private non-inheritable handle.
    let raw = unsafe { CreateJobObjectW(null(), null()) };
    if raw.is_null() {
        return Err(os_failure("create AppContainer Job"));
    }
    // SAFETY: CreateJobObjectW transferred this handle.
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = memory;
    let mut cap = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
        ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
        ..Default::default()
    };
    cap.Anonymous.CpuRate = 100 * u32::from(cpu);
    // SAFETY: the job is owned, each class matches the size and type of its input.
    unsafe {
        ok(
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            ),
            "limit AppContainer Job membership and process memory",
        )?;
        ok(
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectCpuRateControlInformation,
                (&cap as *const JOBOBJECT_CPU_RATE_CONTROL_INFORMATION).cast(),
                size_of_val(&cap) as u32,
            ),
            "apply AppContainer Job CPU cap",
        )?;
    }
    Ok(job)
}

unsafe fn token_info<T>(
    token: HANDLE,
    class: TOKEN_INFORMATION_CLASS,
    output: &mut T,
) -> io::Result<()> {
    let mut bytes = 0;
    // SAFETY: token is a borrowed live TOKEN_QUERY handle; the caller supplies the structure for class.
    ok(
        unsafe {
            GetTokenInformation(
                token,
                class,
                (output as *mut T).cast(),
                size_of::<T>() as u32,
                &mut bytes,
            )
        },
        "inspect AppContainer token",
    )
}

fn verify_token(process: HANDLE, sid: &Sid) -> io::Result<()> {
    let mut raw = null_mut();
    // SAFETY: the process has a live handle and OpenProcessToken initializes the output on success.
    ok(
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) },
        "open AppContainer token",
    )?;
    // SAFETY: successful OpenProcessToken returned a caller-owned token.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let raw = token.as_raw_handle();
    let mut container = 0_u32;
    let mut capabilities = TOKEN_GROUPS::default();
    // TokenAppContainerSid points into its output buffer. Keep room for both the
    // information structure and the SID and verify the interior pointer.
    let mut sid_buffer = [0usize; 512];
    // SAFETY: each class receives an aligned, writable buffer for its documented output.
    unsafe {
        token_info(raw, TokenIsAppContainer, &mut container)?;
        token_info(raw, TokenCapabilities, &mut capabilities)?;
        token_info(raw, TokenAppContainerSid, &mut sid_buffer)?;
    }
    let base = sid_buffer.as_ptr() as usize;
    // SAFETY: the output buffer is pointer-aligned and begins with the matching Windows structure.
    let observed = unsafe {
        (*sid_buffer.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer
    };
    let inside = (observed as usize).checked_sub(base).is_some_and(|offset| {
        (size_of::<TOKEN_APPCONTAINER_INFORMATION>()..=size_of_val(&sid_buffer) - 256)
            .contains(&offset)
    });
    if container != 1 || capabilities.GroupCount != 0 || !inside {
        return Err(denied("AppContainer token or capability set differs"));
    }
    // SAFETY: the OS returned the SID in our live token buffer; the other SID is still owned.
    if unsafe { EqualSid(observed, sid.0) } == 0 {
        return Err(denied("AppContainer SID differs"));
    }
    Ok(())
}

fn verify_image(process: HANDLE, approved: &Path) -> io::Result<()> {
    let mut output = vec![0; 32_768];
    let mut length = output.len() as u32;
    // SAFETY: live process handle and writable UTF-16 buffer of the advertised length.
    ok(
        unsafe { QueryFullProcessImageNameW(process, 0, output.as_mut_ptr(), &mut length) },
        "inspect AppContainer process image",
    )?;
    let observed = PathBuf::from(OsString::from_wide(&output[..length as usize])).canonicalize()?;
    if observed != approved {
        return Err(denied("AppContainer process image differs"));
    }
    Ok(())
}

impl Process {
    pub fn start(launch: Launch<'_>) -> io::Result<Self> {
        Self::start_restricted(launch, None)
    }

    /// Run in a dedicated supervisor whose only child launch is this receiver.
    /// The numerical worker and page broker continue to use zero inherited handles.
    pub fn start_with_standard_pipes(launch: Launch<'_>, deadline_ns: u64) -> io::Result<Self> {
        Self::start_restricted(launch, Some((StandardPipes::current()?, deadline_ns)))
    }

    fn start_restricted(
        launch: Launch<'_>,
        stdio: Option<(StandardPipes, u64)>,
    ) -> io::Result<Self> {
        if !(1..=25).contains(&launch.cpu_percent)
            || launch.process_memory == 0
            || !launch.executable.is_absolute()
            || !launch.working_directory.is_absolute()
        {
            return Err(denied("invalid bounded AppContainer launch"));
        }
        let approved = launch.executable.canonicalize()?;
        let executable = wide(launch.executable.as_os_str())?;
        let directory = wide(launch.working_directory.as_os_str())?;
        let environment = environment(launch.environment)?;
        let mut command = Vec::new();
        quote_argument(launch.executable.as_os_str(), &mut command)?;
        for argument in launch.arguments {
            command.push(b' ' as u16);
            quote_argument(argument, &mut command)?;
        }
        command.push(0);
        let sid = Sid::derive(launch.package)?;
        let sid_bytes = sid.bytes()?;
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: sid.0,
            ..Default::default()
        };
        let restrict_children: u32 = 1;
        let job = job(launch.cpu_percent, launch.process_memory)?;
        let raw_job = job.as_raw_handle();
        let inherited = stdio.as_ref().map(|(pipes, _)| pipes.handles());
        let deadline = stdio.as_ref().map(|(_, ns)| *ns);
        let mut attributes = Attributes::new(3 + u32::from(inherited.is_some()))?;
        // SAFETY: all attribute values and their borrowed handles stay valid through CreateProcessW.
        unsafe {
            attributes.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
            attributes.set(
                PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                &restrict_children,
            )?;
            attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &raw_job)?;
        }
        let mut start = STARTUPINFOEXW::default();
        start.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        start.lpAttributeList = attributes.ptr();
        if let Some(handles) = &inherited {
            // SAFETY: these three private pipe handles are the complete inheritance list.
            unsafe {
                attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles)?;
            }
            start.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            [
                start.StartupInfo.hStdInput,
                start.StartupInfo.hStdOutput,
                start.StartupInfo.hStdError,
            ] = *handles;
        }
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: all pointers reference live buffers and any inheritance uses the explicit list.
        // Windows creates the process suspended and in the restricted Job in the same operation.
        ok(
            unsafe {
                CreateProcessW(
                    executable.as_ptr(),
                    command.as_mut_ptr(),
                    null(),
                    null(),
                    BOOL::from(inherited.is_some()),
                    EXTENDED_STARTUPINFO_PRESENT
                        | CREATE_SUSPENDED
                        | CREATE_UNICODE_ENVIRONMENT
                        | DETACHED_PROCESS,
                    environment.as_ptr().cast(),
                    directory.as_ptr(),
                    &start.StartupInfo,
                    &mut child,
                )
            },
            "create suspended restricted AppContainer process",
        )?;
        drop(attributes);
        drop(stdio);
        // SAFETY: a successful launch transfers these two independent handles.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(child.hProcess),
                OwnedHandle::from_raw_handle(child.hThread),
            )
        };
        let mut child = Self {
            job,
            process,
            pid: child.dwProcessId,
            creation_ticks: 0,
            before_resume_ns: 0,
            initial_read_bytes: 0,
            sid: sid_bytes,
        };
        let activation = (|| {
            child.creation_ticks = super::job_guard::birth(child.process.as_raw_handle())?;
            let mut policy = 0_u32;
            // SAFETY: policy is the DWORD representation of PROCESS_MITIGATION_CHILD_PROCESS_POLICY.
            ok(
                unsafe {
                    GetProcessMitigationPolicy(
                        child.process.as_raw_handle(),
                        ProcessChildProcessPolicy,
                        (&mut policy as *mut u32).cast::<c_void>(),
                        size_of_val(&policy),
                    )
                },
                "inspect AppContainer child process policy",
            )?;
            if policy & 1 == 0 || own_job(child.accounting()?)?.ActiveProcesses != 1 {
                return Err(denied(
                    "AppContainer process policy or initial Job membership",
                ));
            }
            verify_token(child.process.as_raw_handle(), &sid)?;
            verify_image(child.process.as_raw_handle(), &approved)?;
            child.initial_read_bytes = child.read_bytes()?;
            child.before_resume_ns = monotonic_ns()?;
            if deadline.is_some_and(|ns| ns <= child.before_resume_ns) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "AppContainer receiver deadline before resume",
                ));
            }
            // SAFETY: thread is the primary suspended thread of the newly created process.
            if unsafe { ResumeThread(thread.as_raw_handle()) } != 1 {
                return Err(os_failure("resume restricted AppContainer process"));
            }
            verify_token(child.process.as_raw_handle(), &sid)
        })();
        if let Err(error) = activation {
            return match child.terminate(Instant::now() + Duration::from_secs(3)) {
                Ok(_) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "{error}. AppContainer Job unconfirmed: {cleanup}"
                ))),
            };
        }
        Ok(child)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn creation_ticks(&self) -> u64 {
        self.creation_ticks
    }
    pub fn sid_bytes(&self) -> &[u8] {
        &self.sid
    }

    pub fn before_resume(&self) -> (u64, u64) {
        (self.before_resume_ns, self.initial_read_bytes)
    }

    pub fn read_bytes(&self) -> io::Result<u64> {
        let mut counters = IO_COUNTERS::default();
        // SAFETY: this is the originally launched process and the counter output has the matching layout.
        ok(
            unsafe { GetProcessIoCounters(self.process.as_raw_handle(), &mut counters) },
            "read AppContainer process I/O counters",
        )?;
        Ok(counters.ReadTransferCount)
    }

    pub fn try_wait(&self) -> io::Result<Option<u32>> {
        let process = self.process.as_raw_handle();
        // SAFETY: process refers to the originally launched process, with no PID reopen.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: the live process handle and a writable output are valid after signal.
                ok(
                    unsafe { GetExitCodeProcess(process, &mut code) },
                    "read AppContainer process exit",
                )?;
                Ok(Some(code))
            }
            _ => Err(os_failure("wait for AppContainer process")),
        }
    }

    fn accounting(&self) -> io::Result<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the unnamed job is live; the output buffer matches the information class.
        ok(
            unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of_val(&info) as u32,
                    null_mut(),
                )
            },
            "inspect AppContainer Job membership",
        )?;
        Ok(info)
    }

    pub fn drain(&self, deadline: Instant) -> io::Result<Drained> {
        wait_for_own_job_exit(
            deadline,
            || self.accounting(),
            || Ok(self.try_wait()?.is_some()),
            Instant::now,
            std::thread::sleep,
        )
    }

    pub fn terminate(&self, deadline: Instant) -> io::Result<Drained> {
        let job = self.job.as_raw_handle();
        // SAFETY: this handle reaches only the private AppContainer Job created by start.
        if self.try_wait()?.is_none() {
            ok(
                unsafe { TerminateJobObject(job, 75) },
                "terminate private AppContainer Job",
            )?;
        }
        self.drain(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_counts(total: u32, active: u32) -> JOBOBJECT_BASIC_ACCOUNTING_INFORMATION {
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION {
            TotalProcesses: total,
            ActiveProcesses: active,
            ..Default::default()
        }
    }

    #[test]
    fn job_drain_waits_for_empty_membership_and_signalled_root() -> io::Result<()> {
        let start = Instant::now();
        let mut counts = [job_counts(1, 1), job_counts(1, 0), job_counts(1, 0)].into_iter();
        let mut signalled = [false, true].into_iter();
        let mut waits = 0;
        let done = wait_for_own_job_exit(
            start + Duration::from_millis(50),
            || Ok(counts.next().unwrap()),
            || Ok(signalled.next().unwrap()),
            || start,
            |_| waits += 1,
        )?;
        assert_eq!((done.members, done.rechecks, waits), (1, 2, 2));
        Ok(())
    }

    #[test]
    fn job_drain_rejects_completion_after_the_original_deadline() {
        use std::cell::Cell;

        let start = Instant::now();
        let deadline = start + Duration::from_millis(20);
        let late = deadline + Duration::from_millis(1);
        for delayed_accounting in [true, false] {
            let clock = Cell::new(start);
            let result = wait_for_own_job_exit(
                deadline,
                || {
                    if delayed_accounting {
                        clock.set(late);
                    }
                    Ok(job_counts(1, 0))
                },
                || {
                    if !delayed_accounting {
                        clock.set(late);
                    }
                    Ok(true)
                },
                || clock.get(),
                |_| panic!("late observation cannot retry"),
            );
            assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::TimedOut));
        }
    }

    #[test]
    fn job_drain_rejects_foreign_members_before_polling_the_root() {
        let start = Instant::now();
        for info in [job_counts(2, 1), job_counts(1, 2), job_counts(0, 0)] {
            let result = wait_for_own_job_exit(
                start + Duration::from_millis(50),
                || Ok(info),
                || panic!("the root cannot confirm another Job roster"),
                || start,
                |_| panic!("a changed roster cannot retry"),
            );
            assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied));
        }
    }

    #[test]
    fn windows_arguments_keep_empty_values_quotes_and_trailing_slashes() -> io::Result<()> {
        let mut escaped = Vec::new();
        for (input, expected) in [
            ("", "\"\""),
            ("two words", "\"two words\""),
            (r#"x\a\"#, r#""x\a\\""#),
            (r#"a\"b"#, r#""a\\\"b""#),
        ] {
            escaped.clear();
            quote_argument(OsStr::new(input), &mut escaped)?;
            assert_eq!(
                String::from_utf16(&escaped).map_err(io::Error::other)?,
                expected
            );
        }
        assert!(quote_argument(OsStr::new("x\0y"), &mut escaped).is_err());
        Ok(())
    }

    #[test]
    fn rejects_cpu_limit_outside_policy_before_opening_a_process() {
        let source = Path::new("missing");
        assert!(
            Process::start(Launch {
                package: "Kvalah.Offline.Test",
                executable: source,
                working_directory: source,
                arguments: &[],
                environment: BTreeMap::new(),
                cpu_percent: 26,
                process_memory: 1,
            })
            .is_err()
        );
    }

    #[test]
    fn appcontainer_smoke_child() -> io::Result<()> {
        if std::env::var_os("KVALAH_OFFLINE_APPCONTAINER_FIXTURE").as_deref()
            != Some(OsStr::new("1"))
        {
            return Ok(());
        }
        if std::env::var_os("KVALAH_OFFLINE_APPCONTAINER_PIPE_FIXTURE").as_deref()
            == Some(OsStr::new("1"))
        {
            use std::io::{Read, Write};
            let mut input = [0; 8];
            io::stdin().read_exact(&mut input)?;
            if &input != b"fixture\n" {
                return Err(denied("AppContainer stdin bytes changed"));
            }
            writeln!(io::stdout().lock(), "fixture-pipe-out")?;
            writeln!(io::stderr().lock(), "fixture-pipe-err")?;
        } else {
            for kind in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: GetStdHandle queries only this test process's standard handle table.
                let handle = unsafe { GetStdHandle(kind) };
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    return Err(denied("test child received an undeclared standard handle"));
                }
            }
        }
        std::fs::write("fixture-child-pid", std::process::id().to_string())
    }

    #[test]
    #[ignore = "runs the disposable AppContainer fixture inside the Kvalah lifetime Job"]
    fn windows_appcontainer_preserves_outer_lifetime_job() -> io::Result<()> {
        run_nested_fixture(false)?;
        run_nested_fixture(true)
    }

    fn run_nested_fixture(with_pipes: bool) -> io::Result<()> {
        use std::{
            io::{Read, Write},
            process::{Command, Stdio},
        };
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "appcontainer::tests::windows_appcontainer_starts_restricted_and_drains_its_private_job",
                "--ignored",
            ])
            .env("KVALAH_OFFLINE_APPCONTAINER_PIPE_FIXTURE", if with_pipes { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut owned = crate::OwnedProcess::spawn(command)?;
        let (mut input, mut output, mut errors) = owned.take_pipes()?;
        if with_pipes {
            input.write_all(b"fixture\n")?;
        }
        drop(input);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = owned.try_wait()? {
                owned.drain_after_exit(deadline.saturating_duration_since(Instant::now()))?;
                let mut stdout = String::new();
                let mut stderr = String::new();
                output.read_to_string(&mut stdout)?;
                errors.read_to_string(&mut stderr)?;
                if !status.success()
                    || !stdout.contains("1 passed")
                    || stdout.contains("fixture-pipe-out") != with_pipes
                    || stderr.contains("fixture-pipe-err") != with_pipes
                    || stdout.contains("fixture-pipe-err")
                    || stderr.contains("fixture-pipe-out")
                {
                    return Err(io::Error::other(format!(
                        "nested AppContainer smoke failed: {status}; {stdout}; {stderr}"
                    )));
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                owned.terminate()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "nested AppContainer smoke deadline",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "creates and retires a disposable Windows AppContainer profile"]
    fn windows_appcontainer_starts_restricted_and_drains_its_private_job() -> io::Result<()> {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Security::Isolation::{
            CreateAppContainerProfile, DeleteAppContainerProfile,
        };

        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| denied("missing local profile directory"))?;
        let packages = PathBuf::from(local).join("Packages").canonicalize()?;
        let name = format!(
            "Kvalah.OfflineTest.{:016x}",
            getrandom::u64().map_err(io::Error::other)?
        );
        let expected = packages.join(&name);
        if expected.try_exists()? {
            return Err(denied("disposable AppContainer profile name collision"));
        }
        let package = wide(OsStr::new(&name))?;
        let description = wide(OsStr::new("Disposable Kvalah process fixture"))?;
        let mut raw = null_mut();
        // SAFETY: the call creates only a new, uniquely named test profile with zero capabilities.
        let status = unsafe {
            CreateAppContainerProfile(
                package.as_ptr(),
                package.as_ptr(),
                description.as_ptr(),
                null_mut(),
                0,
                &mut raw,
            )
        };
        if status < 0 || raw.is_null() {
            return Err(io::Error::other(format!(
                "create disposable AppContainer: HRESULT {status:#010x}"
            )));
        }
        drop(Sid(raw));
        let launched = (|| {
            let directory = expected.join("AC").join("Temp");
            std::fs::create_dir_all(&directory)?;
            let image = directory.join("appcontainer-fixture.exe");
            std::fs::copy(std::env::current_exe()?, &image)?;
            let mut environment = laboratory_environment(&directory)?;
            environment.insert("KVALAH_OFFLINE_APPCONTAINER_FIXTURE", "1".into());
            let with_pipes = std::env::var_os("KVALAH_OFFLINE_APPCONTAINER_PIPE_FIXTURE")
                .as_deref()
                == Some(OsStr::new("1"));
            if with_pipes {
                environment.insert("KVALAH_OFFLINE_APPCONTAINER_PIPE_FIXTURE", "1".into());
            }
            let launch = Launch {
                package: &name,
                executable: &image,
                working_directory: &directory,
                arguments: &[
                    OsStr::new("--exact"),
                    OsStr::new("appcontainer::tests::appcontainer_smoke_child"),
                    OsStr::new("--test-threads=1"),
                ],
                environment,
                cpu_percent: 25,
                process_memory: 256 << 20,
            };
            let process = if with_pipes {
                Process::start_with_standard_pipes(launch, monotonic_ns()? + 5_000_000_000)?
            } else {
                Process::start(launch)?
            };
            if process.creation_ticks() == 0 || process.pid() == 0 || process.sid_bytes().is_empty()
            {
                return Err(denied("missing disposable process identity"));
            }
            let ended = process.drain(Instant::now() + Duration::from_secs(5))?;
            let exit = process.try_wait()?;
            if ended.members != 1 || exit != Some(0) {
                return Err(io::Error::other(format!(
                    "disposable process exit {exit:?} and Job membership {}",
                    ended.members
                )));
            }
            if std::fs::read_to_string(directory.join("fixture-child-pid"))?
                != process.pid().to_string()
            {
                return Err(denied(
                    "offline child observation belongs to another process",
                ));
            }
            Ok(())
        })();
        let actual = expected.canonicalize()?;
        if actual.parent() != Some(packages.as_path())
            || !actual
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|leaf| leaf.eq_ignore_ascii_case(&name))
            || expected.symlink_metadata()?.file_attributes() & 0x400 != 0
        {
            return Err(denied(
                "disposable AppContainer directory changed before cleanup",
            ));
        }
        // SAFETY: this is the same unique profile we just provisioned and verified in the test account.
        let status = unsafe { DeleteAppContainerProfile(package.as_ptr()) };
        if status < 0 {
            return Err(io::Error::other(format!(
                "delete disposable AppContainer: HRESULT {status:#010x}"
            )));
        }
        if expected.try_exists()? {
            return Err(denied(
                "disposable AppContainer directory survived profile release",
            ));
        }
        launched
    }
}
