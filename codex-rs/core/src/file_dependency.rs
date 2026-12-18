//! Bounded, stable file observations shared by Git markers and compilation inputs.
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StableFileIdentity {
    Windows { volume: u64, index: [u8; 16] },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DependencyState {
    Missing,
    Directory {
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
    },
    File {
        len: u64,
        modified: Option<SystemTime>,
        created: Option<SystemTime>,
        stable_id: Option<StableFileIdentity>,
        digest: [u8; 32],
    },
}

pub(crate) fn file_dependency_state(
    mut file: File, max_bytes: Option<u64>, mut read_budget: Option<&mut u64>,
) -> Option<DependencyState> {
    let metadata = file.metadata().ok()?;
    if max_bytes.is_some_and(|limit| metadata.len() > limit) { return None; }
    let stable_id = stable_file_identity(&file);
    let digest = {
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 8192];
        let mut read_bytes = 0u64;
        loop {
            let capacity = max_bytes.map_or(buffer.len(), |limit|
                limit.saturating_sub(read_bytes).saturating_add(1).min(buffer.len() as u64) as usize);
            match file.read(&mut buffer[..capacity]) {
                Ok(0) => break,
                Ok(count) => {
                    if let Some(remaining) = read_budget.as_deref_mut() {
                        *remaining = remaining.saturating_sub(count as u64);
                    }
                    read_bytes = read_bytes.saturating_add(count as u64);
                    if max_bytes.is_some_and(|limit| read_bytes > limit) { return None; }
                    hasher.update(&buffer[..count]);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
        if max_bytes.is_some() {
            let after = file.metadata().ok()?;
            if after.len() != metadata.len() || after.modified().ok() != metadata.modified().ok()
                || stable_file_identity(&file) != stable_id { return None; }
        }
        hasher.finalize().into()
    };
    Some(DependencyState::File {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        created: metadata.created().ok(),
        stable_id,
        digest,
    })
}

fn stable_file_identity(file: &File) -> Option<StableFileIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

    let mut info = MaybeUninit::<FILE_ID_INFO>::zeroed();
    // SAFETY: `file` owns a live handle for this call, and `info` is an aligned
    // FILE_ID_INFO buffer whose exact size is supplied to the matching query class.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return None;
    }
    // SAFETY: the successful FileIdInfo query initialized the complete buffer above.
    let info = unsafe { info.assume_init() };
    let index = info.FileId.Identifier;
    (info.VolumeSerialNumber != 0 || index.iter().any(|byte| *byte != 0)).then_some(
        StableFileIdentity::Windows {
            volume: info.VolumeSerialNumber,
            index,
        },
    )
}
