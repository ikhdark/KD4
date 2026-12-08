//! Checks that a build file is a plain single-link file, and selects the
//! managed Cargo lanes that have expired.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    time::{Duration, SystemTime},
};

const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const SHARE_READ_WRITE: u32 = 3;
const CARGO_IDLE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const LANES_MARKER: &str = ".codex-cargo-lanes-root";
const LANES_MAGIC: &str = "codex-kd cargo lanes root v1";
const LANE_STAMP: &str = ".lane-last-used";
const LANE_RELEASE_TAG: &str = "final-consumer:";

#[repr(C)]
struct FileInformation {
    attributes: u32,
    times: [u32; 6],
    volume: u32,
    size: [u32; 2],
    links: u32,
    index: [u32; 2],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileInformationByHandle(
        handle: std::os::windows::io::RawHandle,
        info: *mut FileInformation,
    ) -> i32;
}

pub fn check_regular(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    let mut info = std::mem::MaybeUninit::uninit();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if !metadata.is_file()
        || metadata.file_attributes() & REPARSE != 0
        || unsafe { info.assume_init() }.links != 1
    {
        return Err(io::Error::other("not a single-link regular build file"));
    }
    Ok(())
}

fn identity(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn regular_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE == 0)
}

// This is selection only. The managed Cargo owner rechecks the generation and
// acquires its existing coordination, reservation and Cargo locks to detach.
#[allow(dead_code)] // stage-zero exposes this selector to the live managed runner
pub fn report_expired_cargo_lanes(checkout: &Path) -> io::Result<()> {
    let root = checkout.join(".local").join("builds").join("targets").join("lanes");
    let ancestors: Vec<_> = root.ancestors().take_while(|path| path.has_root()).collect();
    for path in ancestors.into_iter().rev() {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() && metadata.file_attributes() & REPARSE == 0 => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            _ => return Err(io::Error::other("indirect or unreadable managed Cargo lanes root")),
        }
    }
    let mut marker = open_selection_record(&root.join(LANES_MARKER))?;
    let mut magic = String::new();
    (&mut marker).take(128).read_to_string(&mut magic)?;
    if marker.metadata()?.len() >= 128 || magic.trim_end() != LANES_MAGIC {
        return Err(io::Error::other("unrecognized managed Cargo lanes root"));
    }

    let now = SystemTime::now();
    let mut output = io::stdout().lock();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| managed_lane_name(name)) else {
            continue;
        };
        let path = entry.path();
        if !regular_dir(&path) {
            continue;
        }
        if let Ok(Some(token)) = expired_lane_token(&path, now) {
            writeln!(output, "{name}\t{token}")?;
        }
    }
    Ok(())
}

fn open_selection_record(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    check_regular(&file)?;
    Ok(file)
}

fn managed_lane_name(name: &str) -> bool {
    let Some((base, qualified)) = name.rsplit_once("-ws-") else {
        return false;
    };
    if base.is_empty()
        || !base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return false;
    }
    qualified.split_once('-').map_or_else(
        || identity(qualified),
        |(key, suffix)| {
            identity(key)
                && suffix
                    .parse::<u8>()
                    .is_ok_and(|n| (2..=65).contains(&n) && suffix == n.to_string())
        },
    )
}

fn expired_lane_token(path: &Path, now: SystemTime) -> io::Result<Option<String>> {
    let stamp = open_selection_record(&path.join(LANE_STAMP))?;
    let metadata = stamp.metadata()?;
    if metadata.len() > 128
        || now
            .duration_since(metadata.modified()?)
            .ok()
            .is_none_or(|age| age < CARGO_IDLE_AGE)
    {
        return Ok(None);
    }
    let mut raw = String::new();
    stamp.take(129).read_to_string(&mut raw)?;
    let mut lines = raw.lines();
    if lines
        .next()
        .and_then(|timestamp| timestamp.parse::<f64>().ok())
        .is_none_or(|timestamp| !timestamp.is_finite() || timestamp < 0.0)
    {
        return Ok(None);
    }
    let Some(token) = lines
        .next()
        .and_then(|line| line.strip_prefix(LANE_RELEASE_TAG))
    else {
        return Ok(None);
    };
    if lines.next().is_some()
        || !raw.ends_with('\n')
        || token.len() != 32
        || !token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !direct_storage_tree(path)?
    {
        return Ok(None);
    }
    Ok(Some(token.to_owned()))
}

// Do not select a lane containing a junction or otherwise unrecognized
// descendant. The managed owner also checks its locks before detaching.
fn direct_storage_tree(root: &Path) -> io::Result<bool> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        if !regular_dir(&path) {
            return Ok(false);
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.file_attributes() & REPARSE != 0 {
                return Ok(false);
            }
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if !metadata.is_file() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
