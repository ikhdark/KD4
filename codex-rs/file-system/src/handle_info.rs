//! Windows handle queries shared by output binding, directory guards and mutations.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;
use std::time::SystemTime;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows_sys::Win32::Storage::FileSystem::FILE_BASIC_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
use windows_sys::Win32::Storage::FileSystem::FileBasicInfo;
use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

pub(super) fn file_information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file owns the handle and a successful call initializes info.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, info.as_mut_ptr()) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded.
    Ok(unsafe { info.assume_init() })
}

/// Query the same opened handle without inferring identity or a link policy.
pub fn file_link_count(file: &File) -> io::Result<u32> {
    Ok(file_information(file)?.nNumberOfLinks)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeFileIdentity {
    pub volume_serial_number: u64,
    pub file_id: [u8; 16],
}

/// Raw FileIdInfo, without a legacy fallback. Keep an all-zero ID distinct
/// from a failed query: snapshots, retention and output binding differ here.
pub fn native_file_identity(file: &File) -> io::Result<NativeFileIdentity> {
    let mut info = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: the open handle is valid and FileIdInfo fills this exact structure on success.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded.
    let info = unsafe { info.assume_init() };
    Ok(NativeFileIdentity {
        volume_serial_number: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
    })
}

/// When the content or attributes last changed. A copy or an archive tool can set
/// the write time back, but not this one.
pub fn file_change_time(file: &File) -> io::Result<SystemTime> {
    const SECONDS_FROM_WINDOWS_TO_UNIX_EPOCH: u64 = 11_644_473_600;
    const TICKS_PER_SECOND: u64 = 10_000_000;
    let mut info = std::mem::MaybeUninit::<FILE_BASIC_INFO>::uninit();
    // SAFETY: the open handle is valid and FileBasicInfo fills this exact structure on success.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileBasicInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded.
    let ticks = unsafe { info.assume_init() }.ChangeTime;
    u64::try_from(ticks)
        .ok()
        .and_then(|ticks| {
            let seconds =
                (ticks / TICKS_PER_SECOND).checked_sub(SECONDS_FROM_WINDOWS_TO_UNIX_EPOCH)?;
            let nanos = (ticks % TICKS_PER_SECOND) as u32 * 100;
            SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "filesystem did not provide a change time",
            )
        })
}

/// Full 128-bit file ID (ReFS needs it). Filesystems without FileIdInfo, such
/// as FAT, fall back to the 64-bit index; an all-zero ID cannot identify a file.
pub fn file_identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    let (volume, id) = if let Ok(info) = native_file_identity(file) {
        (info.volume_serial_number, info.file_id)
    } else {
        let info = file_information(file)?;
        let mut id = [0u8; 16];
        id[..4].copy_from_slice(&info.nFileIndexLow.to_le_bytes());
        id[4..8].copy_from_slice(&info.nFileIndexHigh.to_le_bytes());
        (u64::from(info.dwVolumeSerialNumber), id)
    };
    if id == [0; 16] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filesystem did not provide an output file ID",
        ));
    }
    Ok((volume, id))
}
