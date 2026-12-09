//! Crash gate for the legacy Cargo seed materializer.
//!
//! These calls are synchronous and run inside the process holding the lane
//! lease. A crash cannot release that lease while a helper keeps mutating the
//! lane. Absence of the pending record is the committed state.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

const PENDING: &str = ".lane-seed-pending";
const STAGE: &str = ".lane-seed-pending.tmp";
const ACTIVE: &str = ".lane-active.lock";
const REPARSE: u32 = 0x400;
const DIRECTORY: u32 = 0x10;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
const INVALID_DATA: i32 = 13;
const INVALID_PARAMETER: i32 = 87;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
}

fn invalid() -> io::Error {
    io::Error::from_raw_os_error(INVALID_DATA)
}

fn missing_ok<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn direct_file(info: &fs::Metadata) -> bool {
    info.is_file() && info.file_attributes() & REPARSE == 0
}

fn direct_ancestry(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if let Some(info) = missing_ok(fs::symlink_metadata(ancestor))? {
            if !info.is_dir() || info.file_attributes() & REPARSE != 0 {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn is_seed_control(name: &std::ffi::OsStr) -> bool {
    // Fresh seeding and crash recovery preserve the same custody records.
    const KEEP: &[&str] = &[
        ACTIVE,
        ".lane-last-used",
        ".lane-cleanup-unconfirmed",
        ".cargo-lock",
        ".cargo-build-lock",
        ".cargo-artifact-lock",
        ".rust-test-runner.lock",
        "test-runner-logs",
        PENDING,
        STAGE,
    ];
    name.to_str().is_some_and(|name| {
        KEEP.iter().any(|kept| name.eq_ignore_ascii_case(kept))
            // Spools and any companion retirement metadata stay in the lane.
            || name.get(..".cargo-messages-".len()).is_some_and(|prefix| {
                prefix.eq_ignore_ascii_case(".cargo-messages-")
            })
    })
}

fn clear_seed_child(path: &Path) -> io::Result<()> {
    let name = path.file_name().ok_or_else(invalid)?;
    if !is_seed_control(name) {
        remove_entry(path)?;
    }
    Ok(())
}

fn restore_cold(lane: &Path, state: &Path) -> io::Result<()> {
    // Snapshot the directory before deleting children; a live Windows
    // enumeration is not required to report every entry during mutation.
    let entries = fs::read_dir(lane)?.collect::<io::Result<Vec<_>>>()?;
    for entry in entries {
        clear_seed_child(&entry.path())?;
    }
    remove_entry(&state.with_extension(""))?;
    missing_ok(fs::remove_file(state))?;
    Ok(())
}

fn remove_entry(path: &Path) -> io::Result<()> {
    let Some(info) = missing_ok(fs::symlink_metadata(path))? else {
        return Ok(());
    };
    let attributes = info.file_attributes();
    if attributes & DIRECTORY == 0 {
        fs::remove_file(path)
    } else if attributes & REPARSE != 0 {
        // Delete the link, never its referent.
        fs::remove_dir(path)
    } else {
        // On Windows remove_dir_all does not follow descendant reparse points.
        fs::remove_dir_all(path)
    }
}

fn record(lane: &Path, state: &Path) -> Vec<u8> {
    let mut expected = b"kdr-lane-seed-v1\n".to_vec();
    for path in [lane, state] {
        for ch in path.as_os_str().encode_wide().chain([0]) {
            expected.extend(ch.to_le_bytes());
        }
    }
    expected
}

fn matches_pending(pending: &Path, expected: &[u8]) -> io::Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(pending)?;
    if !direct_file(&file.metadata()?) {
        return Err(invalid());
    }
    let mut actual = Vec::new();
    file.take(expected.len() as u64 + 1).read_to_end(&mut actual)?;
    if actual != expected {
        return Err(invalid());
    }
    Ok(())
}

fn publish_pending(stage: &Path, pending: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(info) = missing_ok(fs::symlink_metadata(stage))? {
        if !direct_file(&info) {
            return Err(invalid());
        }
        // A crash before publication may leave this reserved staging file.
        fs::remove_file(stage)?;
    }
    let mut file = File::create_new(stage)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    // Same directory, no replacement: readers see either no marker or the
    // complete bound record. No seed mutation can precede successful publish.
    // Use the verbatim directory returned by canonicalize for long paths.
    let parent = stage.parent().ok_or_else(invalid)?.canonicalize()?;
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let name = path.file_name().ok_or_else(invalid)?;
        Ok(parent.join(name).as_os_str().encode_wide().chain([0]).collect())
    };
    let from = wide(stage)?;
    let to = wide(pending)?;
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn advance(action: u32, lane: &Path, state: &Path) -> io::Result<()> {
    let path = lane;
    if !absolute_path(path) {
        return Err(invalid());
    }
    // For a fresh clear, the supplied path is one child of the lane. Keep
    // per-child cancellation at the adapter, and authenticate the live
    // pending record before each destructive native call.
    let lane = if action == 3 {
        path.parent().ok_or_else(invalid)?
    } else {
        path
    };
    let parent = state.parent().ok_or_else(invalid)?;
    let is_state_name = state
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.len() == 16 && stem.bytes().all(|ch| ch.is_ascii_hexdigit()));
    if !absolute_path(lane)
        || !absolute_path(state)
        || !is_state_name
        || state.extension().is_none_or(|ext| ext != "json")
        || parent.starts_with(lane)
        || lane.starts_with(state.with_extension(""))
    {
        return Err(invalid());
    }
    direct_ancestry(lane)?;
    direct_ancestry(parent)?;
    if !direct_file(&fs::symlink_metadata(lane.join(ACTIVE))?)
        || missing_ok(fs::symlink_metadata(state))?.is_some_and(|info| !direct_file(&info))
    {
        return Err(invalid());
    }
    let pending = lane.join(PENDING);
    let expected = record(lane, state);
    match action {
        0 => {
            matches_pending(&pending, &expected)?;
            restore_cold(lane, state)?;
            // Keep it pending until every removal succeeded. Repeating an
            // interrupted restore is safe; reopening as warm is not.
            fs::remove_file(pending)
        }
        1 => publish_pending(&lane.join(STAGE), &pending, &expected),
        2 => {
            matches_pending(&pending, &expected)?;
            // The caller has already returned from fingerprint invalidation.
            fs::remove_file(pending)
        }
        3 => {
            matches_pending(&pending, &expected)?;
            clear_seed_child(path)
        }
        _ => Err(io::Error::from_raw_os_error(INVALID_PARAMETER)),
    }
}

/// The dispatch ABI borrows caller-owned UTF-16 buffers for this call only.
///
/// # Safety
/// Both pointers must address aligned buffers with the specified lengths.
/// The caller must hold the lane's active lock throughout the call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn kdr_lane_seed_recovery(
    action: u32,
    lane: *const u16,
    lane_len: usize,
    state: *const u16,
    state_len: usize,
) -> u32 {
    if lane.is_null() || state.is_null() || lane_len > 32_767 || state_len > 32_767 {
        return INVALID_PARAMETER as u32;
    }
    let lane = unsafe { std::slice::from_raw_parts(lane, lane_len) };
    let state = unsafe { std::slice::from_raw_parts(state, state_len) };
    if lane.contains(&0) || state.contains(&0) {
        return INVALID_PARAMETER as u32;
    }
    let lane = PathBuf::from(OsString::from_wide(lane));
    let state = PathBuf::from(OsString::from_wide(state));
    match advance(action, &lane, &state) {
        Ok(()) => 0,
        Err(error) => error.raw_os_error().unwrap_or(INVALID_DATA) as u32,
    }
}
