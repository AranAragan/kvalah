#[cfg(unix)]
mod native {
    use std::{
        fs, io,
        os::unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        },
        path::PathBuf,
    };

    pub struct PrivateListener {
        listener: UnixListener,
        pub path: PathBuf,
        _namespace: tempfile::TempDir,
    }
    impl PrivateListener {
        pub fn bind() -> io::Result<Self> {
            // The parent is 0700 before bind, including during the chmod window.
            let namespace = crate::private_tempdir()?;
            let path = namespace.path().join("diagnostics.sock");
            let listener = UnixListener::bind(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                listener,
                path,
                _namespace: namespace,
            })
        }
        pub fn accept(self) -> io::Result<UnixStream> {
            self.listener.accept().map(|(stream, _)| stream)
        }
    }

    pub type SharedServerStream = tokio::net::UnixStream;
    pub type SharedClientStream = tokio::net::UnixStream;

    pub struct SharedListener {
        listener: tokio::net::UnixListener,
        pub path: PathBuf,
        _namespace: tempfile::TempDir,
    }

    impl SharedListener {
        pub fn bind() -> io::Result<Self> {
            let PrivateListener {
                listener,
                path,
                _namespace,
            } = PrivateListener::bind()?;
            listener.set_nonblocking(true)?;
            Ok(Self {
                listener: tokio::net::UnixListener::from_std(listener)?,
                path,
                _namespace,
            })
        }

        pub async fn accept(&mut self) -> io::Result<SharedServerStream> {
            loop {
                let (stream, _) = self.listener.accept().await?;
                // SAFETY: geteuid has no arguments or preconditions. Check
                // the connected peer independently of filesystem modes.
                let uid = unsafe { libc::geteuid() };
                if stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
                    return Ok(stream);
                }
            }
        }
    }

    pub async fn connect_shared(path: &std::path::Path) -> io::Result<SharedClientStream> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let identity = || {
            let dir = fs::symlink_metadata(parent)?;
            let sock = fs::symlink_metadata(path)?;
            // SAFETY: geteuid has no arguments or preconditions.
            let uid = unsafe { libc::geteuid() };
            if !path.is_absolute()
                || !dir.is_dir()
                || !sock.file_type().is_socket()
                || dir.uid() != uid
                || sock.uid() != uid
                || (dir.mode() | sock.mode()) & 0o077 != 0
            {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok((dir.dev(), dir.ino(), sock.dev(), sock.ino(), uid))
        };
        let before = identity()?;
        let stream = tokio::net::UnixStream::connect(path).await?;
        if stream.peer_cred()?.uid() != before.4 || identity()? != before {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        peer_pid(&stream)?;
        Ok(stream)
    }

    pub fn peer_pid(stream: &SharedClientStream) -> io::Result<u32> {
        stream
            .peer_cred()?
            .pid()
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&pid| pid != 0)
            .ok_or_else(|| io::ErrorKind::PermissionDenied.into())
    }
}

#[cfg(windows)]
mod native {
    use std::{
        ffi::{OsStr, OsString, c_void},
        fs::File,
        io, mem,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::PathBuf,
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            CreateDirectoryW, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_TYPE_BYTE, PIPE_WAIT,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            // SAFETY: this allocation was returned by a successful Convert* Win32 call.
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    fn current_sid() -> io::Result<OsString> {
        // SAFETY: GetCurrentProcess returns a non-owning pseudo handle.
        sid_for(unsafe { GetCurrentProcess() })
    }

    fn sid_for(process: *mut c_void) -> io::Result<OsString> {
        let mut raw = ptr::null_mut();
        // SAFETY: the caller holds a live process handle; raw is writable and TOKEN_QUERY is read-only.
        if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken gave us sole ownership of a valid token handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut bytes = 0;
        // SAFETY: null zero-length query only asks Windows for its required buffer size.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &mut bytes,
            );
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; (bytes as usize).div_ceil(mem::size_of::<usize>())];
        // SAFETY: storage is pointer-aligned and holds at least bytes bytes, and out is writable.
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                storage.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: success initializes TOKEN_USER and the SID within the live storage allocation.
        let sid = unsafe { (*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut text = ptr::null_mut();
        // SAFETY: sid remains valid and text receives an allocated NUL-terminated SID string.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let _free = LocalAllocation(text.cast());
        let mut len = 0;
        // SAFETY: ConvertSidToStringSidW guarantees the trailing NUL, held until _free drops.
        unsafe {
            while *text.add(len) != 0 {
                len += 1;
            }
            Ok(OsString::from_wide(std::slice::from_raw_parts(text, len)))
        }
    }

    pub fn peer_pid(stream: &SharedClientStream) -> io::Result<u32> {
        use windows_sys::Win32::System::{
            Pipes::GetNamedPipeServerProcessId,
            Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        };
        let query = || {
            let mut pid = 0;
            // SAFETY: borrow a connected local pipe and writable process id.
            if unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) } == 0
                || pid == 0
            {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(pid)
        };
        let pid = query()?;
        // SAFETY: query-only handle, not inherited.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful OpenProcess transferred a new handle to us.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        if sid_for(process.as_raw_handle())? != current_sid()? || query()? != pid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(pid)
    }

    fn owner_descriptor(inherit: bool) -> io::Result<LocalAllocation> {
        let mut sddl = OsString::from(if inherit {
            "D:P(A;OICI;GA;;;"
        } else {
            "D:P(A;;GA;;;"
        });
        sddl.push(current_sid()?);
        sddl.push(")");
        let text = wide(&sddl);
        let mut sd = ptr::null_mut();
        // SAFETY: text is NUL-terminated UTF-16, sd is writable.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(LocalAllocation(sd))
    }
    impl LocalAllocation {
        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    pub struct PrivateDir {
        path: PathBuf,
    }
    impl PrivateDir {
        pub fn path(&self) -> &std::path::Path {
            &self.path
        }

        /// Remove the owned directory and report any cleanup failure.
        pub fn close(mut self) -> io::Result<()> {
            std::fs::remove_dir_all(mem::take(&mut self.path))
        }
    }
    impl Drop for PrivateDir {
        fn drop(&mut self) {
            if !self.path.as_os_str().is_empty() {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }
    }
    pub fn private_tempdir() -> io::Result<PrivateDir> {
        let mut random = [0; 16];
        getrandom::fill(&mut random)
            .map_err(|_| io::Error::other("temporary name randomness unavailable"))?;
        let path =
            std::env::temp_dir().join(format!("kvalah-rust-{:032x}", u128::from_le_bytes(random)));
        let name = wide(path.as_os_str());
        let descriptor = owner_descriptor(true)?;
        let attrs = descriptor.attributes();
        // SAFETY: live UTF-16 name and DACL span the call. A collision fails closed.
        if unsafe { CreateDirectoryW(name.as_ptr(), &attrs) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PrivateDir { path })
    }

    fn pipe_namespace() -> io::Result<(PathBuf, PrivateDir)> {
        let namespace = crate::private_tempdir()?;
        let component = namespace
            .path()
            .file_name()
            .ok_or(io::ErrorKind::InvalidData)?;
        let path = PathBuf::from(r"\\.\pipe").join(component);
        Ok((path, namespace))
    }

    pub struct PrivateListener {
        pipe: OwnedHandle,
        pub path: PathBuf,
        _namespace: PrivateDir,
    }
    impl PrivateListener {
        pub fn bind() -> io::Result<Self> {
            let (path, namespace) = pipe_namespace()?;
            let descriptor = owner_descriptor(false)?;
            let attrs = descriptor.attributes();
            let name = wide(path.as_os_str());
            // SAFETY: both pointers live across this call. CreateNamedPipe copies the DACL.
            let raw = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    1000,
                    &attrs,
                )
            };
            if raw == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: unique ownership of a freshly created pipe handle.
            let pipe = unsafe { OwnedHandle::from_raw_handle(raw) };
            Ok(Self {
                pipe,
                path,
                _namespace: namespace,
            })
        }
        pub fn accept(self) -> io::Result<File> {
            // SAFETY: pipe is a live synchronous handle; no OVERLAPPED pointer is required.
            if unsafe { ConnectNamedPipe(self.pipe.as_raw_handle(), ptr::null_mut()) } == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
                    return Err(e);
                }
            }
            Ok(self.pipe.into())
        }
    }

    pub type SharedServerStream = tokio::net::windows::named_pipe::NamedPipeServer;
    pub type SharedClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

    pub struct SharedListener {
        next: SharedServerStream,
        pub path: PathBuf,
        _namespace: PrivateDir,
    }

    impl SharedListener {
        pub fn bind() -> io::Result<Self> {
            let (path, namespace) = pipe_namespace()?;
            Ok(Self {
                next: shared_instance(&path, true)?,
                path,
                _namespace: namespace,
            })
        }

        pub async fn accept(&mut self) -> io::Result<SharedServerStream> {
            self.next.connect().await?;
            let next = shared_instance(&self.path, false)?;
            Ok(mem::replace(&mut self.next, next))
        }
    }

    fn shared_instance(path: &std::path::Path, first: bool) -> io::Result<SharedServerStream> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let descriptor = owner_descriptor(false)?;
        let mut attrs = descriptor.attributes();
        // SAFETY: the owner-only descriptor and attributes remain live until
        // CreateNamedPipeW copies them. Tokio owns the resulting overlapped handle.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .max_instances(34)
                .create_with_security_attributes_raw(path, (&raw mut attrs).cast())
        }
    }

    pub async fn connect_shared(path: &std::path::Path) -> io::Result<SharedClientStream> {
        use tokio::net::windows::named_pipe::ClientOptions;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
        let Some(component) = path
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\.\pipe\kvalah-rust-"))
        else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if component.len() != 32 || !component.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
        let mut client = ClientOptions::new();
        client.security_qos_flags(SECURITY_IDENTIFICATION);
        // Each accepted instance is replaced by the listener. Competing opens
        // can see a busy pipe while that replacement is in flight. Retry only
        // before obtaining a handle, so no request can be sent twice.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match client.open(path) {
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Ok(stream) => {
                    peer_pid(&stream)?;
                    return Ok(stream);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(windows)]
pub use native::{PrivateDir, private_tempdir};
pub use native::{
    PrivateListener, SharedClientStream, SharedListener, SharedServerStream, connect_shared,
    peer_pid,
};

#[cfg(test)]
mod tests {
    use super::PrivateListener;
    use std::io::{Read, Write};

    #[cfg(windows)]
    #[tokio::test]
    async fn busy_shared_pipe_accepts_the_next_client_when_an_instance_is_ready() {
        use super::{SharedListener, connect_shared};
        use std::time::Duration;
        use tokio::net::windows::named_pipe::ClientOptions;
        use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

        let mut listener = SharedListener::bind().unwrap();
        let path = listener.path.clone();
        let _first = ClientOptions::new().open(&path).unwrap();
        // Hold the initial instance until the OS reports the transient error.
        let error = ClientOptions::new().open(&path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(ERROR_PIPE_BUSY as i32));

        tokio::time::timeout(Duration::from_secs(2), async {
            let (client, ()) = tokio::join!(connect_shared(&path), async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _first = listener.accept().await.unwrap();
                let _second = listener.accept().await.unwrap();
            });
            client.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn private_endpoint_round_trip() {
        let endpoint = PrivateListener::bind().unwrap();
        let path = endpoint.path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        #[cfg(unix)]
        let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        #[cfg(windows)]
        let mut stream = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        stream.write_all(b"state").unwrap();
        let mut received = [0; 5];
        endpoint
            .accept()
            .unwrap()
            .read_exact(&mut received)
            .unwrap();
        assert_eq!(&received, b"state");
    }
}

#[cfg(all(test, unix))]
#[tokio::test(flavor = "current_thread")]
async fn client_refuses_each_exposed_endpoint_component() {
    use std::os::unix::fs::PermissionsExt;
    let listener = SharedListener::bind().unwrap();
    let path = &listener.path;
    let parent = path.parent().unwrap();
    for (p, original) in [(parent, 0o700), (path.as_path(), 0o600)] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(original | 0o040)).unwrap();
        let result = connect_shared(path).await;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(original)).unwrap();
        assert_eq!(
            result.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }
    connect_shared(path).await.unwrap();
}
