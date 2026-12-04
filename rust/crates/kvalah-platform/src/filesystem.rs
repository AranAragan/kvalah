//! Operating-system measurements for an already-open local filesystem handle.
use std::{fs::File, io};

pub struct VolumeSpace {
    pub total: u128,
    pub free: u128,
    pub available: u128,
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
