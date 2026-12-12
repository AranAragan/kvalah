use std::{io, net::SocketAddrV4};

pub struct ListenerProcess {
    pub pid: u32,
    pub created: u64,
    pub executable: String,
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn local_listener(_address: SocketAddrV4) -> io::Result<Option<ListenerProcess>> {
    Ok(None)
}

#[cfg(windows)]
pub fn local_listener(address: SocketAddrV4) -> io::Result<Option<ListenerProcess>> {
    local_endpoint(address, None)
}

/// Identify the server side of an already connected loopback socket before
/// sending a request. A listener lookup alone cannot bind an accepted socket.
#[cfg(windows)]
pub fn local_connection(
    server: SocketAddrV4,
    client: SocketAddrV4,
) -> io::Result<Option<ListenerProcess>> {
    local_endpoint(server, Some(client))
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn local_connection(
    _server: SocketAddrV4,
    _client: SocketAddrV4,
) -> io::Result<Option<ListenerProcess>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
pub fn local_listener(address: SocketAddrV4) -> io::Result<Option<ListenerProcess>> {
    apple_endpoint(address, None)
}

#[cfg(target_os = "macos")]
pub fn local_connection(
    server: SocketAddrV4,
    client: SocketAddrV4,
) -> io::Result<Option<ListenerProcess>> {
    apple_endpoint(server, Some(client))
}

#[cfg(target_os = "macos")]
fn apple_endpoint(
    server: SocketAddrV4,
    client: Option<SocketAddrV4>,
) -> io::Result<Option<ListenerProcess>> {
    use std::ffi::{CStr, c_char};

    unsafe extern "C" {
        fn kvalah_macos_loopback_owner(
            address: u32,
            port: u16,
            peer_address: u32,
            peer_port: u16,
            pid: *mut u32,
            created: *mut u64,
            executable: *mut c_char,
            executable_capacity: usize,
        ) -> std::ffi::c_int;
    }

    if !server.ip().is_loopback() || client.is_some_and(|peer| !peer.ip().is_loopback()) {
        return Ok(None);
    }
    let (peer_ip, peer_port) = client.map_or((0, 0), |peer| ((*peer.ip()).into(), peer.port()));
    let mut executable = [0u8; 1024];
    let mut pid = 0;
    let mut created = 0;
    // SAFETY: the shim receives only scalar addresses and writable outputs of
    // their declared sizes. It uses the platform SDK to inspect local socket records.
    let status = unsafe {
        kvalah_macos_loopback_owner(
            (*server.ip()).into(),
            server.port(),
            peer_ip,
            peer_port,
            &mut pid,
            &mut created,
            executable.as_mut_ptr().cast(),
            executable.len(),
        )
    };
    if status != 1 || pid == 0 || created == 0 {
        return Ok(None);
    }
    let name = CStr::from_bytes_until_nul(&executable)
        .ok()
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::other("loopback process has no valid executable name"))?;
    Ok(Some(ListenerProcess {
        pid,
        created,
        executable: name.to_owned(),
    }))
}

#[cfg(windows)]
fn local_endpoint(
    address: SocketAddrV4,
    peer: Option<SocketAddrV4>,
) -> io::Result<Option<ListenerProcess>> {
    use std::{net::Ipv4Addr, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR},
        NetworkManagement::IpHelper::{
            GetExtendedTcpTable, MIB_TCP_STATE_ESTAB, TCP_TABLE_OWNER_PID_CONNECTIONS,
            TCP_TABLE_OWNER_PID_LISTENER,
        },
        Networking::WinSock::AF_INET,
    };

    if !address.ip().is_loopback() || peer.is_some_and(|socket| !socket.ip().is_loopback()) {
        return Ok(None);
    }
    let class = if peer.is_some() {
        TCP_TABLE_OWNER_PID_CONNECTIONS
    } else {
        TCP_TABLE_OWNER_PID_LISTENER
    };
    let mut bytes = 0u32;
    // SAFETY: the documented size query only writes to bytes.
    let status = unsafe {
        GetExtendedTcpTable(ptr::null_mut(), &mut bytes, 0, u32::from(AF_INET), class, 0)
    };
    if status != ERROR_INSUFFICIENT_BUFFER {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    if !(4..=4 * 1024 * 1024).contains(&bytes) {
        return Err(io::Error::other("invalid TCP listener table size"));
    }
    let mut table = vec![0u32; (bytes as usize).div_ceil(4)];
    // SAFETY: the aligned writable table is at least bytes long.
    let status = unsafe {
        GetExtendedTcpTable(
            table.as_mut_ptr().cast(),
            &mut bytes,
            0,
            u32::from(AF_INET),
            class,
            0,
        )
    };
    if status != NO_ERROR {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // MIB_TCPTABLE_OWNER_PID contains a DWORD count followed by rows of
    // six DWORDs. Network addresses and the low two port bytes are big endian.
    let count = table[0] as usize;
    if count > (table.len() - 1) / 6 {
        return Err(io::Error::other("truncated TCP listener table"));
    }
    let mut owner = None;
    let (rows, _) = table[1..].as_chunks::<6>();
    let port = |raw: u32| u16::from_be_bytes(raw.to_ne_bytes()[..2].try_into().unwrap());
    for row in rows.iter().take(count) {
        let ip = Ipv4Addr::from(row[1].to_ne_bytes());
        let matching = match peer {
            Some(peer) => {
                row[0] == MIB_TCP_STATE_ESTAB as u32
                    && ip == *address.ip()
                    && Ipv4Addr::from(row[3].to_ne_bytes()) == *peer.ip()
                    && port(row[4]) == peer.port()
            }
            None => ip == *address.ip() || ip.is_unspecified(),
        };
        if port(row[2]) == address.port() && matching {
            if owner.is_some_and(|previous| previous != row[5]) {
                return Ok(None);
            }
            owner = Some(row[5]);
        }
    }
    owner.map(process_identity).transpose()
}

#[cfg(windows)]
fn process_identity(pid: u32) -> io::Result<ListenerProcess> {
    use std::path::Path;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE},
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    };

    struct Process(HANDLE);
    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: this wrapper owns one valid, non-inheritable process handle.
            unsafe { CloseHandle(self.0) };
        }
    }

    // SAFETY: OpenProcess accepts the numeric PID and returns an owned handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let handle = Process(handle);
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the handle is valid and each out-parameter is distinct.
    if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut image = vec![0; 32768];
    let mut length = image.len() as u32;
    // SAFETY: length is the buffer capacity in UTF-16 code units.
    if unsafe { QueryFullProcessImageNameW(handle.0, 0, image.as_mut_ptr(), &mut length) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let image = String::from_utf16(&image[..length as usize]).map_err(io::Error::other)?;
    let executable = Path::new(&image)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("process has no executable name"))?
        .to_owned();
    Ok(ListenerProcess {
        pid,
        created: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        executable,
    })
}

#[cfg(windows)]
pub fn windows_process_generation(pid: u32) -> io::Result<u64> {
    process_identity(pid).map(|process| process.created)
}

#[cfg(all(test, any(windows, target_os = "macos")))]
#[test]
fn loopback_listener_is_bound_to_the_actual_process() {
    use std::net::{SocketAddr, TcpListener};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        panic!("expected IPv4")
    };
    let process = local_listener(address).unwrap().unwrap();
    assert_eq!(process.pid, std::process::id());
    assert_ne!(process.created, 0);
    let socket = std::net::TcpStream::connect(address).unwrap();
    let (_accepted, remote) = listener.accept().unwrap();
    let SocketAddr::V4(client) = remote else {
        panic!("expected IPv4");
    };
    let connected = local_connection(address, client).unwrap().unwrap();
    assert_eq!(connected.pid, process.pid);
    assert_eq!(connected.created, process.created);
    assert!(local_connection(address, address).unwrap().is_none());
    drop(socket);
    drop(listener);
    assert!(local_listener(address).unwrap().is_none());
}
