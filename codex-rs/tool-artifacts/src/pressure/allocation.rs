//! Owns the physical allocation of opened files.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::super::open_regular_artifact;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct BackingId(u64, [u8; 16]);

pub(super) struct Allocation {
    id: BackingId,
    bytes: u64,
    allocated: u64,
    links: u32,
}

#[derive(Default)]
pub(super) struct Storage {
    logical_retained_bytes: u64,
    logical_storage_bytes: u64,
    files: u64,
    backing: BTreeMap<BackingId, (u64, u64, u32, u32)>,
}

impl Storage {
    pub(super) fn add(&mut self, allocation: &Allocation, payload: bool) -> std::io::Result<()> {
        self.logical_storage_bytes = checked_add(self.logical_storage_bytes, allocation.bytes)?;
        if payload {
            self.logical_retained_bytes =
                checked_add(self.logical_retained_bytes, allocation.bytes)?;
        }
        self.files = checked_add(self.files, 1)?;
        let entry = self.backing.entry(allocation.id.clone()).or_insert((
            allocation.bytes,
            allocation.allocated,
            allocation.links,
            0,
        ));
        if (entry.0, entry.1, entry.2) != (allocation.bytes, allocation.allocated, allocation.links)
        {
            return Err(std::io::Error::other(
                "backing changed during storage observation",
            ));
        }
        entry.3 = entry
            .3
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("backing reference count overflowed"))?;
        Ok(())
    }

    pub(super) fn report(&self) -> std::io::Result<Value> {
        let mut physical = 0;
        let mut shared = 0;
        let mut exclusive = 0;
        for (_, allocated, links, _) in self.backing.values() {
            physical = checked_add(physical, *allocated)?;
            if *links > 1 {
                shared = checked_add(shared, *allocated)?;
            }
            if *links == 1 {
                exclusive = checked_add(exclusive, *allocated)?;
            }
        }
        Ok(serde_json::json!({
            "logical_retained_bytes": self.logical_retained_bytes,
            "logical_storage_bytes": self.logical_storage_bytes,
            "physical_storage_bytes": physical,
            "shared_backing_physical_bytes": shared,
            "exclusive_backing_physical_bytes": exclusive,
            "file_references": self.files,
            "unique_backing_files": self.backing.len(),
        }))
    }
}

fn checked_add(left: u64, right: u64) -> std::io::Result<u64> {
    left.checked_add(right)
        .ok_or_else(|| std::io::Error::other("storage byte total overflowed"))
}

// Query the opened object, never content hashes, path identity or file lengths
// as a proxy for physical allocation. No handles survive this observation.
#[cfg(windows)]
pub(super) fn allocation(path: &Path) -> std::io::Result<Allocation> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo,
        GetFileInformationByHandleEx,
    };
    let (file, bytes) =
        open_regular_artifact(path).map_err(|error| std::io::Error::other(error.for_model()))?;
    let mut identity = MaybeUninit::<FILE_ID_INFO>::zeroed();
    let mut standard = MaybeUninit::<FILE_STANDARD_INFO>::zeroed();
    // SAFETY: the file owns the handle and each aligned buffer has the exact
    // size/type required by its information class. Failures are not consumed.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            identity.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                standard.as_mut_ptr().cast(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            ) != 0
    };
    if !success {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both successful queries initialized the complete buffers.
    let (identity, standard) = unsafe { (identity.assume_init(), standard.assume_init()) };
    if standard.AllocationSize < 0
        || standard.EndOfFile < 0
        || standard.EndOfFile as u64 != bytes
        || standard.NumberOfLinks == 0
    {
        return Err(std::io::Error::other("unstable file allocation"));
    }
    Ok(Allocation {
        id: BackingId(identity.VolumeSerialNumber, identity.FileId.Identifier),
        bytes,
        allocated: standard.AllocationSize as u64,
        links: standard.NumberOfLinks,
    })
}

#[cfg(not(windows))]
pub(super) fn allocation(_path: &Path) -> std::io::Result<Allocation> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "physical allocation observation is Windows-only",
    ))
}
