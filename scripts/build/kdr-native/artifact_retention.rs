//! Owns native generations while commands and Cargo jobs are using them.
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const LEGACY_STAMP: &[u8; 8] = b"KDRB1\0\0\0";
const HANDOFF_STAMP: &[u8; 8] = b"KDRBH2\0\0";
const RUN_STAMP: &[u8; 8] = b"KDRBR2\0\0";
const REPARSE: u32 = 0x400;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const DELETE: u32 = 0x0001_0000;
const SHARE_READ_WRITE: u32 = 3;
const RUN_SUFFIX: &str = "-run-v2";
const GENERATION_STAMP: &str = ".generation-lease";
const TARGET_PREFIX: &str = "local-target-managed-v2-";
const TARGET_STAMP: &str = ".kdr-native-target-v2";
const TARGET_ACTIVE: &[u8; 8] = b"KDRTA2\0\0";
const TARGET_SETTLED: &[u8; 8] = b"KDRTS2\0\0";
const TARGET_UNCONFIRMED: &[u8; 8] = b"KDRTU2\0\0";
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
    fn SetFileInformationByHandle(
        handle: std::os::windows::io::RawHandle,
        class: u32,
        info: *const u8,
        size: u32,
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

fn remove_open_file(file: &File) -> io::Result<()> {
    // FILE_DISPOSITION_INFO has a single BOOLEAN field.
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), 4, &1_u8, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Compatibility for the native application's old exit-time lease refresh.
// Cleanup is independent of the system clock.
#[allow(dead_code)]
pub fn epoch() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

fn identity(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn busy(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

fn regular_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && m.file_attributes() & REPARSE == 0)
}

pub fn validate_store(path: &Path) -> io::Result<()> {
    if !regular_dir(path) || path.parent().is_none_or(|parent| !regular_dir(parent)) {
        return Err(io::Error::other(
            "native build store cannot use redirected directories",
        ));
    }
    Ok(())
}

fn open_record(path: &Path, create: bool, deletion: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(create)
        .share_mode(0)
        .custom_flags(OPEN_REPARSE_POINT);
    if deletion {
        options.access_mode(0xC000_0000 | DELETE); // GENERIC_READ | GENERIC_WRITE
    }
    let file = options.open(path)?;
    check_regular(&file)?;
    Ok(file)
}

fn set_record(file: &mut File, magic: &[u8; 8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.write_all(magic)?;
    file.sync_data()
}

fn record_matches(file: &mut File, magic: &[u8; 8], len: u64) -> io::Result<bool> {
    let mut raw = [0; 8];
    if file.metadata()?.len() != len {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut raw)?;
    Ok(raw == *magic)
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

pub struct GenerationLease {
    // Sharing excludes deletion but permits concurrent KDR commands.
    _image: File,
}

impl GenerationLease {
    #[allow(dead_code)] // Compatibility with the direct executable entry point.
    pub fn refresh(&mut self, _now: u64) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Generation {
    Run,
    Handoff,
}

impl Generation {
    pub fn directory(self, state: &Path, id: &str) -> PathBuf {
        match self {
            Self::Run => state.join(format!("{id}{RUN_SUFFIX}")),
            Self::Handoff => state.join(id),
        }
    }

    fn from_dir(dir: &Path) -> Option<Self> {
        let name = dir.file_name()?.to_str()?;
        if name.strip_suffix(RUN_SUFFIX).is_some_and(identity) {
            Some(Self::Run)
        } else if identity(name) {
            Some(Self::Handoff)
        } else {
            None
        }
    }

    fn magic(self) -> &'static [u8; 8] {
        match self {
            Self::Run => RUN_STAMP,
            Self::Handoff => HANDOFF_STAMP,
        }
    }

    pub fn create(self, dir: &Path) -> io::Result<()> {
        fs::create_dir(dir)?;
        validate_store(dir)?;
        set_record(
            &mut open_record(&dir.join(GENERATION_STAMP), true, false)?,
            self.magic(),
        )
    }

    fn read_record(self, file: &mut File) -> io::Result<bool> {
        Ok(record_matches(file, self.magic(), 8)?
            || (self == Self::Handoff && record_matches(file, LEGACY_STAMP, 16)?))
    }
}

pub fn acquire(image: &Path) -> io::Result<GenerationLease> {
    let dir = image
        .parent()
        .ok_or_else(|| io::Error::other("missing build generation root"))?;
    let kind = Generation::from_dir(dir)
        .ok_or_else(|| io::Error::other("invalid native build generation identity"))?;
    validate_store(dir)?;
    // The record is read-only and shareable across direct executable starts;
    // callers cannot turn a file of unknown ownership into a managed build.
    let mut record = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(dir.join(GENERATION_STAMP))?;
    check_regular(&record)?;
    if !kind.read_record(&mut record)? {
        return Err(io::Error::other("unknown native build generation record"));
    }
    let opened = OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(image)?;
    check_regular(&opened)?;
    Ok(GenerationLease { _image: opened })
}

/// The caller holds the publication lock. Acquiring DELETE is the last-user
/// check, enforced by Windows both for leases and mapped executable images.
pub fn release_generation(dir: &Path) -> io::Result<bool> {
    if Generation::from_dir(dir) != Some(Generation::Run) || !regular_dir(dir) {
        return Ok(false);
    }
    validate_store(dir)?;
    let mut record = match open_record(&dir.join(GENERATION_STAMP), false, true) {
        Ok(file) => file,
        Err(_) => return Ok(false), // unreadable, active or unowned evidence
    };
    if !Generation::Run.read_record(&mut record)? {
        return Ok(false);
    }
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != "kdr-native.exe" && name != GENERATION_STAMP {
            return Ok(false); // preserve unexpected files and directories
        }
    }
    let image = OpenOptions::new()
        .access_mode(0x8000_0000 | DELETE)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(dir.join("kdr-native.exe"));
    match image {
        Ok(image) if check_regular(&image).is_ok() => match remove_open_file(&image) {
            Ok(()) => (),
            Err(e) if busy(&e) => return Ok(false),
            Err(e) => return Err(e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        _ => return Ok(false),
    }
    remove_open_file(&record)?;
    drop(record);
    match fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.raw_os_error(), Some(145 | 32 | 33)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Recover releases interrupted before the final delete. Never reap an
/// explicit executable handoff: a path alone has no observable last user.
pub fn sweep(state: &Path, current: Option<&Path>) -> io::Result<()> {
    validate_store(state)?;
    for entry in fs::read_dir(state)? {
        let dir = entry?.path();
        if current != Some(dir.as_path()) {
            release_generation(&dir)?;
        }
    }
    Ok(())
}

fn is_target(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(TARGET_PREFIX))
        .and_then(|id| id.split_once('-'))
        .is_some_and(|(pid, serial)| pid.parse::<u32>().is_ok() && serial.parse::<u32>().is_ok())
}

fn clear_settled_target(dir: &Path) -> io::Result<()> {
    if !is_target(dir) || !regular_dir(dir) {
        return Ok(());
    }
    validate_store(dir)?;
    let mut record = match open_record(&dir.join(TARGET_STAMP), false, true) {
        Ok(record) => record,
        Err(_) => return Ok(()),
    };
    if !record_matches(&mut record, TARGET_SETTLED, 8)? {
        return Ok(()); // an interrupted or unconfirmed Cargo job may still be using it
    }
    // Keep the owner record until the payload is gone. Windows remove_dir_all
    // does not follow directory links. This applies only to private v2 targets.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == TARGET_STAMP {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    remove_open_file(&record)?;
    drop(record);
    fs::remove_dir(dir)
}

pub fn sweep_targets(state: &Path) -> io::Result<()> {
    validate_store(state)?;
    for entry in fs::read_dir(state)? {
        clear_settled_target(&entry?.path())?;
    }
    Ok(())
}

/// Builds and test runs each keep a target and each have a lock, so that a
/// long test run does not hold up a build.
#[derive(Clone, Copy)]
pub enum Warm {
    Build,
    Test,
}

impl Warm {
    fn prefix(self) -> &'static str {
        match self {
            Self::Build => "warm-target-v1-",
            Self::Test => "warm-test-target-v1-",
        }
    }
}

fn is_warm_target(dir: &Path) -> bool {
    let name = dir.file_name().and_then(|name| name.to_str());
    [Warm::Build, Warm::Test].into_iter().any(|kind| {
        name.and_then(|name| name.strip_prefix(kind.prefix()))
            .is_some_and(|serial| serial.parse::<u32>().is_ok())
    })
}

/// The target kept between runs, so Cargo recompiles only what changed.
/// The caller holds that kind's lock for the whole Cargo run. A record still
/// marked active is therefore from an owner that is gone, and its
/// kill-on-close job with it. Only a target whose owner could not confirm
/// that its job ended is never built in again.
pub fn prepare_warm_target(state: &Path, kind: Warm) -> io::Result<PathBuf> {
    validate_store(state)?;
    for serial in 0..u32::MAX {
        let dir = state.join(format!("{}{serial}", kind.prefix()));
        let stamp = dir.join(TARGET_STAMP);
        match fs::create_dir(&dir) {
            Ok(()) => {
                validate_store(&dir)?;
                set_record(&mut open_record(&stamp, true, false)?, TARGET_ACTIVE)?;
                return Ok(dir);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Unrecognized directories are never adopted.
                if !regular_dir(&dir) {
                    continue;
                }
                let mut tries = 0;
                let record = loop {
                    match open_record(&stamp, false, false) {
                        // A scanner reading the record is not another owner.
                        Err(e) if busy(&e) && tries < 40 => {
                            tries += 1;
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        other => break other,
                    }
                };
                let Ok(mut record) = record else {
                    continue;
                };
                if record_matches(&mut record, TARGET_SETTLED, 8)?
                    || record_matches(&mut record, TARGET_ACTIVE, 8)?
                {
                    set_record(&mut record, TARGET_ACTIVE)?;
                    return Ok(dir);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no available native Cargo target"))
}

fn mark_warm_target(dir: &Path, magic: &[u8; 8]) -> io::Result<()> {
    validate_store(dir)?;
    let mut record = open_record(&dir.join(TARGET_STAMP), false, false)?;
    if !is_warm_target(dir) || !record_matches(&mut record, TARGET_ACTIVE, 8)? {
        return Err(io::Error::other("unknown native Cargo target record"));
    }
    set_record(&mut record, magic)
}

/// Only call after the resource owner confirms the Cargo job has settled.
pub fn finish_warm_target(dir: &Path) -> io::Result<()> {
    mark_warm_target(dir, TARGET_SETTLED)
}

/// The Cargo job could not be confirmed finished. Nothing builds here again
/// and nothing deletes it.
pub fn abandon_warm_target(dir: &Path) -> io::Result<()> {
    mark_warm_target(dir, TARGET_UNCONFIRMED)
}

/// Select a new target rather than adopting an unknown, historical or
/// unconfirmed one. Its caller holds the publication lock for the Cargo run.
#[allow(dead_code)] // builds use the warm target; this stays for scratch targets
pub fn prepare_target(state: &Path) -> io::Result<PathBuf> {
    validate_store(state)?;
    for serial in 0..u32::MAX {
        let dir = state.join(format!("{TARGET_PREFIX}{}-{serial}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => {
                validate_store(&dir)?;
                set_record(
                    &mut open_record(&dir.join(TARGET_STAMP), true, false)?,
                    TARGET_ACTIVE,
                )?;
                return Ok(dir);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no available native Cargo target"))
}

/// Only call after the resource owner confirms the Cargo job has settled.
#[allow(dead_code)] // as for prepare_target
pub fn finish_target(dir: &Path) -> io::Result<()> {
    validate_store(dir)?;
    let mut record = open_record(&dir.join(TARGET_STAMP), false, false)?;
    if !is_target(dir) || !record_matches(&mut record, TARGET_ACTIVE, 8)? {
        return Err(io::Error::other("unknown native Cargo target record"));
    }
    set_record(&mut record, TARGET_SETTLED)?;
    drop(record);
    clear_settled_target(dir)
}

/// In a normal Cargo test executable, there is no generation lease.
#[allow(dead_code)] // stage-zero shares this module, but only the application calls this
pub fn for_current_process() -> io::Result<Option<GenerationLease>> {
    let image = env::current_exe()?;
    if image.file_name().is_none_or(|n| n != "kdr-native.exe")
        || image
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_none_or(|n| n != "kdr-native")
    {
        return Ok(None);
    }
    acquire(&image).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(state: &Path, name: char, kind: Generation) -> PathBuf {
        let dir = kind.directory(state, &name.to_string().repeat(64));
        kind.create(&dir).unwrap();
        let image = dir.join("kdr-native.exe");
        fs::write(&image, b"fixture executable bytes").unwrap();
        image
    }

    #[test]
    fn release_preserves_leases_handoffs_unknown_and_mixed_generations() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("kdr-native");
        fs::create_dir(&state).unwrap();
        let idle = fixture(&state, 'a', Generation::Run);
        let active = fixture(&state, 'b', Generation::Run);
        let handoff = fixture(&state, 'c', Generation::Handoff);
        let mixed = fixture(&state, 'd', Generation::Run);
        let unknown = Generation::Run.directory(&state, &"e".repeat(64));
        fs::create_dir(&unknown).unwrap();
        let unknown = unknown.join("kdr-native.exe");
        fs::write(&unknown, b"unowned").unwrap();
        assert!(acquire(&unknown).is_err());
        fs::write(mixed.with_file_name("evidence.txt"), b"must remain").unwrap();
        let first = acquire(&active).unwrap();
        let second = acquire(&active).unwrap();
        sweep(&state, None).unwrap();
        assert!(!idle.exists());
        drop(first);
        assert!(!release_generation(active.parent().unwrap()).unwrap());
        assert!(active.is_file());
        drop(second);
        assert!(release_generation(active.parent().unwrap()).unwrap());
        for path in [&handoff, &mixed, &unknown] {
            assert!(path.is_file());
        }
    }

    #[test]
    fn scratch_targets_release_only_confirmed_owned_payloads() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("kdr-native");
        fs::create_dir(&state).unwrap();
        let legacy = state.join("local-target-managed-v1");
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("data"), b"unowned").unwrap();
        let pending = prepare_target(&state).unwrap();
        fs::write(pending.join("data"), b"unconfirmed").unwrap();
        let done = prepare_target(&state).unwrap();
        fs::create_dir(done.join("debug")).unwrap();
        fs::write(done.join("debug/output"), b"owned").unwrap();
        sweep_targets(&state).unwrap();
        assert!(done.join("debug/output").is_file());
        finish_target(&done).unwrap();
        assert!(!done.exists());
        assert!(legacy.join("data").is_file());
        assert!(pending.join("data").is_file());
    }

    #[test]
    fn warm_target_is_reused_unless_its_job_was_unconfirmed() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("kdr-native");
        fs::create_dir(&state).unwrap();
        let first = prepare_warm_target(&state, Warm::Build).unwrap();
        fs::write(first.join("output"), b"kept").unwrap();
        finish_warm_target(&first).unwrap();
        assert!(finish_warm_target(&first).is_err());
        // Settled, then left active by an owner that died: both are reused.
        assert_eq!(prepare_warm_target(&state, Warm::Build).unwrap(), first);
        assert_eq!(prepare_warm_target(&state, Warm::Build).unwrap(), first);
        // A test run never takes the build's target.
        let tests = prepare_warm_target(&state, Warm::Test).unwrap();
        assert_ne!(tests, first);
        finish_warm_target(&tests).unwrap();
        abandon_warm_target(&first).unwrap();
        let second = prepare_warm_target(&state, Warm::Build).unwrap();
        assert_ne!(second, first);
        assert_ne!(second, tests);
        sweep_targets(&state).unwrap();
        sweep(&state, None).unwrap();
        assert!(first.join("output").is_file());
        assert!(second.is_dir());
    }

    #[test]
    fn hardlinked_generation_file_and_stamp_are_never_pruned() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("kdr-native");
        fs::create_dir(&state).unwrap();
        let image = fixture(&state, 'a', Generation::Run);
        let dir = image.parent().unwrap();
        fs::hard_link(&image, temp.path().join("shared.exe")).unwrap();
        assert!(!release_generation(dir).unwrap());
        assert!(image.is_file());
        fs::remove_file(temp.path().join("shared.exe")).unwrap();
        fs::hard_link(dir.join(GENERATION_STAMP), temp.path().join("shared-stamp")).unwrap();
        assert!(acquire(&image).is_err());
        assert!(!release_generation(dir).unwrap());
        assert!(image.is_file());
    }
}
