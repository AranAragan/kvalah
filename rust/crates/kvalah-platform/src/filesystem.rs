//! Operating-system measurements for an already-open local filesystem handle.
use std::{fs::File, io};

pub struct VolumeSpace {
    pub total: u128,
    pub free: u128,
    pub available: u128,
}

/// Atomically publish a sibling directory without replacing any destination.
/// Both names must be single directory entries relative to the open parent.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn publish_directory(directory: &File, from: &str, to: &str) -> io::Result<()> {
    use std::{ffi::CString, os::fd::AsRawFd};
    let names = [from, to].map(CString::new);
    let [Ok(from), Ok(to)] = names else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let parent = directory.as_raw_fd();
    // SAFETY: the descriptor stays open and both C strings stay alive.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            parent,
            from.as_ptr(),
            parent,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: as above. RENAME_EXCL prohibits replacement on Darwin.
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            parent,
            from.as_ptr(),
            parent,
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub fn publish_directory(directory: &File, from: &str, to: &str) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    let mut path = vec![0u16; 32_768];
    // SAFETY: directory is open and path is writable for the stated size.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            directory.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            0,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length >= path.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    path.truncate(length);
    if path.last() != Some(&u16::from(b'\\')) {
        path.push(u16::from(b'\\'));
    }
    let join = |name: &str| -> Vec<u16> {
        path.iter()
            .copied()
            .chain(name.encode_utf16())
            .chain([0])
            .collect()
    };
    let (from, to) = (join(from), join(to));
    // SAFETY: both paths are owned, NUL-terminated strings. Omitting
    // MOVEFILE_REPLACE_EXISTING makes destination creation exclusive.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn publish_directory(_: &File, _: &str, _: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "macos")]
pub fn volume_space(directory: &File) -> io::Result<VolumeSpace> {
    use std::{mem::MaybeUninit, os::fd::AsRawFd};
    let mut raw = MaybeUninit::<libc::statfs>::uninit();
    // Match the block counts and allocation unit returned by Node's statfs
    // while keeping the scan tied to its already-open directory.
    // SAFETY: the descriptor is valid and raw has the Darwin statfs layout.
    if unsafe { libc::fstatfs(directory.as_raw_fd(), raw.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs completed successfully and initialized the output.
    let facts = unsafe { raw.assume_init() };
    let unit = u128::from(facts.f_bsize);
    Ok(VolumeSpace {
        total: u128::from(facts.f_blocks) * unit,
        free: u128::from(facts.f_bfree) * unit,
        available: u128::from(facts.f_bavail) * unit,
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn volume_space(directory: &File) -> io::Result<VolumeSpace> {
    use std::{mem::MaybeUninit, os::fd::AsRawFd};
    let mut raw = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the descriptor is valid for this call and raw has the statvfs layout.
    if unsafe { libc::fstatvfs(directory.as_raw_fd(), raw.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs completed successfully and initialized the output.
    let facts = unsafe { raw.assume_init() };
    let unit = u128::from(facts.f_bsize);
    Ok(VolumeSpace {
        total: u128::from(facts.f_blocks) * unit,
        free: u128::from(facts.f_bfree) * unit,
        available: u128::from(facts.f_bavail) * unit,
    })
}

#[cfg(windows)]
pub fn volume_space(directory: &File) -> io::Result<VolumeSpace> {
    use std::{mem::size_of, os::windows::io::AsRawHandle};
    use windows_sys::{
        Wdk::{
            Storage::FileSystem::{FileFsFullSizeInformation, NtQueryVolumeInformationFile},
            System::SystemServices::FILE_FS_FULL_SIZE_INFORMATION,
        },
        Win32::System::IO::IO_STATUS_BLOCK,
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut facts = FILE_FS_FULL_SIZE_INFORMATION::default();
    // SAFETY: directory supplies a live synchronous handle. Both output buffers
    // have the layouts and lengths the selected information class expects.
    let code = unsafe {
        NtQueryVolumeInformationFile(
            directory.as_raw_handle(),
            &mut status,
            (&mut facts as *mut FILE_FS_FULL_SIZE_INFORMATION).cast(),
            size_of::<FILE_FS_FULL_SIZE_INFORMATION>() as u32,
            FileFsFullSizeInformation,
        )
    };
    if code != 0 {
        return Err(io::Error::other("could not measure volume space"));
    }
    let bytes = |units: i64| {
        u128::try_from(units)
            .map(|n| {
                n * u128::from(facts.SectorsPerAllocationUnit) * u128::from(facts.BytesPerSector)
            })
            .map_err(|_| io::Error::other("invalid disk allocation units"))
    };
    Ok(VolumeSpace {
        total: bytes(facts.TotalAllocationUnits)?,
        free: bytes(facts.ActualAvailableAllocationUnits)?,
        available: bytes(facts.CallerAvailableAllocationUnits)?,
    })
}

#[cfg(windows)]
pub fn file_allocation(file: &File) -> io::Result<u64> {
    use std::{mem::size_of, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };
    let mut facts = FILE_STANDARD_INFO::default();
    // SAFETY: the file handle is borrowed and the class writes one initialized
    // FILE_STANDARD_INFO into the correctly sized output buffer.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut facts as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if facts.Directory {
        return Err(io::Error::other("allocation requires a regular file"));
    }
    // Match the 512-byte unit exposed as stat.blocks by the Node oracle.
    u64::try_from(facts.AllocationSize)
        .map(|n| n / 512 * 512)
        .map_err(|_| io::Error::other("invalid file allocation"))
}
