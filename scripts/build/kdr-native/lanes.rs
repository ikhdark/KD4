//! Windows lane filesystem protocol shared with KD4's lane launcher.
//! Selection is not process supervision, resource admission, or live-lane GC;
//! callers must co-own the returned lock until their process tree has stopped.
#![cfg(windows)]

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK,
    LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

pub const ROOT_MARKER: &str = ".codex-cargo-lanes-root";
const ROOT_MARKER_TEXT: &str = "codex-kd cargo lanes root v1";
const COORDINATION_LOCK: &str = ".lane-coordination.lock";
const ACTIVE_LOCK: &str = ".lane-active.lock";
const RUNNER_LOCK: &str = ".rust-test-runner.lock";
const QUARANTINE: &str = ".lane-cleanup-unconfirmed";
const LAST_USED: &str = ".lane-last-used";
const WORKER_LOCK: &str = ".cargo-lane-trash-cleanup.lock";
const LAUNCH_GUARD: &str = ".maintenance-launch.lock";
const LAUNCH_RECORD: &str = ".maintenance-launch.json";
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];
const FULL_SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const LEASE_AGE: Duration = Duration::from_secs(60);

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn is_trash_name(name: &str) -> bool {
    static TRASH: OnceLock<Regex> = OnceLock::new();
    TRASH
        .get_or_init(|| Regex::new(r"(?i-u:\.trash-)\d{17}\z").unwrap())
        .is_match(name)
}

/// Validate every name before it can reach Windows path handling.
pub fn validate_lane_name(name: &str) -> io::Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    let protocol_name = [
        ROOT_MARKER,
        COORDINATION_LOCK,
        WORKER_LOCK,
        LAUNCH_GUARD,
        LAUNCH_RECORD,
        ".trash-cleanup.log",
        ".gc-stamp",
        ".gc-retry",
    ]
    .iter()
    .any(|reserved| name.eq_ignore_ascii_case(reserved));
    if name.is_empty()
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        || name.ends_with('.')
        || is_trash_name(name)
        || protocol_name
        || device
    {
        return Err(invalid(format!(
            "invalid or reserved Cargo lane name {name:?}"
        )));
    }
    Ok(())
}

/// The caller supplies the normalized source identity used by its build owner.
pub fn qualify_lane_name(base: &str, source_identity: &str) -> io::Result<String> {
    validate_lane_name(base)?;
    let name = format!("{base}-ws-{:x}", Sha256::digest(source_identity.as_bytes()));
    validate_lane_name(&name)?;
    Ok(name)
}

#[derive(Debug, PartialEq)]
pub struct LaneArguments {
    pub lane: String,
    pub lanes_root: Option<PathBuf>,
    pub isolate_cargo_home: bool,
    pub fetch: bool,
    pub allow_cold_overflow: bool,
    pub warm_wait_seconds: f64,
    pub maintenance_only: bool,
    pub command: Vec<OsString>,
}

impl LaneArguments {
    /// Parse KD4 lane options without translating, quoting, or consuming the command tail.
    pub fn parse(args: &[OsString]) -> io::Result<Self> {
        let mut parsed = Self {
            lane: String::new(),
            lanes_root: None,
            isolate_cargo_home: false,
            fetch: false,
            allow_cold_overflow: false,
            warm_wait_seconds: 0.0,
            maintenance_only: false,
            command: Vec::new(),
        };
        let mut lane = None;
        let mut i = 0;
        while let Some(arg) = args.get(i) {
            let Some(text) = arg.to_str() else {
                if lane.is_none() {
                    return Err(invalid("the lane name must be ASCII"));
                }
                break;
            };
            if text == "--" {
                i += 1;
                break;
            }
            let option = text.to_ascii_lowercase();
            match option.as_str() {
                "-lane" | "-lanesroot" | "-warmwaitseconds" => {
                    i += 1;
                    let value = args
                        .get(i)
                        .ok_or_else(|| invalid(format!("{text} requires a value")))?;
                    match option.as_str() {
                        "-lane" => {
                            let value = value
                                .to_str()
                                .ok_or_else(|| invalid("the lane name must be ASCII"))?;
                            if value.starts_with('-') {
                                return Err(invalid(
                                    "-Lane requires a value that does not start with '-'",
                                ));
                            }
                            lane = Some(value);
                        }
                        "-lanesroot" => parsed.lanes_root = root_argument(value),
                        _ => {
                            parsed.warm_wait_seconds = value
                                .to_str()
                                .and_then(|s| s.trim().parse::<f64>().ok())
                                .filter(|v| v.is_finite() && *v >= 0.0)
                                .ok_or_else(|| {
                                    invalid("-WarmWaitSeconds requires a finite nonnegative number")
                                })?;
                        }
                    }
                }
                "-isolatecargohome" => parsed.isolate_cargo_home = true,
                "-fetch" => parsed.fetch = true,
                "-allowcoldoverflow" => parsed.allow_cold_overflow = true,
                "-maintenanceonly" => parsed.maintenance_only = true,
                _ if option.starts_with("-lane:") => lane = Some(&text["-Lane:".len()..]),
                _ if option.starts_with("-lanesroot:") => {
                    parsed.lanes_root = root_argument(OsStr::new(&text["-LanesRoot:".len()..]));
                }
                _ if lane.is_none() && !text.starts_with('-') => {
                    let leaf = Path::new(text)
                        .file_stem()
                        .and_then(OsStr::to_str)
                        .unwrap_or(text);
                    if text.contains(['/', '\\'])
                        || ["cargo", "just", "rustup", "powershell", "pwsh"]
                            .iter()
                            .any(|command| leaf.eq_ignore_ascii_case(command))
                    {
                        return Err(invalid(format!(
                            "first argument {text:?} looks like a command; pass -Lane first"
                        )));
                    }
                    lane = Some(text);
                }
                _ => break,
            }
            i += 1;
        }
        let lane = lane
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| invalid("-Lane is required"))?;
        if lane.starts_with('-') {
            return Err(invalid(
                "-Lane requires a value that does not start with '-'",
            ));
        }
        validate_lane_name(lane)?;
        parsed.lane = lane.into();
        parsed.command = args[i..].to_vec();
        Ok(parsed)
    }
}

fn root_argument(value: &OsStr) -> Option<PathBuf> {
    (!value.to_str().is_some_and(|s| s.trim().is_empty())).then(|| PathBuf::from(value))
}

fn observed(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn indirect(info: &Metadata) -> bool {
    info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn directory(info: &Metadata) -> bool {
    info.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}

fn check_ancestors(path: &Path) -> io::Result<()> {
    // Start at the volume, not at the leaf reached through an unchecked junction.
    for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if let Some(info) = observed(part)?
            && (!directory(&info) || indirect(&info))
        {
            return Err(invalid(format!(
                "not a direct Cargo lanes directory: {}",
                part.display()
            )));
        }
    }
    Ok(())
}

fn lane_path(path: &Path) -> io::Result<PathBuf> {
    // Validate the supplied spelling first; lexical '..' must not hide an
    // indirect ancestor. Reject drive-relative and device namespace paths.
    let original = if path.is_absolute() {
        path.to_owned()
    } else if path
        .components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(invalid(format!(
            "ambiguous Cargo lanes root: {}",
            path.display()
        )));
    } else {
        std::env::current_dir()?.join(path)
    };
    match original.components().next() {
        Some(Component::Prefix(prefix))
            if matches!(
                prefix.kind(),
                std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_)
            ) =>
        {
            return Err(invalid(format!(
                "device namespace is not a Cargo lanes root: {}",
                original.display()
            )));
        }
        _ => {}
    }
    check_ancestors(&original)?;
    let resolved = std::path::absolute(original)?;
    if resolved.parent().is_none() {
        return Err(invalid("a filesystem root is not a Cargo lanes root"));
    }
    check_ancestors(&resolved)?;
    Ok(resolved)
}

type Identity = (u32, u64);

fn file_info(handle: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    // SAFETY: both pointers are valid for this synchronous query.
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle().cast(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn identity(handle: &File) -> io::Result<Identity> {
    let info = file_info(handle)?;
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

fn open_dir(path: &Path, share: u32) -> io::Result<File> {
    let handle = OpenOptions::new()
        .read(true)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = handle.metadata()?;
    if !directory(&meta) || indirect(&meta) {
        return Err(invalid(format!(
            "not a direct directory: {}",
            path.display()
        )));
    }
    Ok(handle)
}

fn regular(path: &Path, write: bool, create: bool, share: u32) -> io::Result<File> {
    // Do not even open through a known indirect path; the flag also prevents
    // following a link if the final name changes between metadata and open.
    if let Some(info) = observed(path)?
        && (!info.is_file() || indirect(&info))
    {
        return Err(invalid(format!(
            "not a direct regular file: {}",
            path.display()
        )));
    }
    let handle = OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = handle.metadata()?;
    if !meta.is_file() || indirect(&meta) || write && file_info(&handle)?.nNumberOfLinks != 1 {
        return Err(invalid(format!(
            "not a direct regular file: {}",
            path.display()
        )));
    }
    Ok(handle)
}

fn read_record(path: &Path) -> io::Result<String> {
    let mut data = String::new();
    regular(path, false, false, FULL_SHARE)?
        .take(65_537)
        .read_to_string(&mut data)?;
    if data.len() > 65_536 {
        return Err(invalid(format!(
            "oversized lane record: {}",
            path.display()
        )));
    }
    Ok(data)
}

fn marker_is_valid(path: &Path) -> io::Result<bool> {
    match read_record(&path.join(ROOT_MARKER)) {
        Ok(text) => Ok(text.trim_start_matches('\u{feff}').trim() == ROOT_MARKER_TEXT),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn lock_contention(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(32 | 33))
}

fn cancel(cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Cargo lane operation cancelled",
        ));
    }
    Ok(())
}

fn cancellable_sleep(delay: Duration, cancelled: &mut impl FnMut() -> bool) -> io::Result<()> {
    let start = Instant::now();
    loop {
        cancel(cancelled)?;
        let remaining = delay.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

fn lock_until(
    path: &Path,
    wait: Duration,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<Option<File>> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(2);
    loop {
        cancel(cancelled)?;
        match regular(path, true, true, 0) {
            Ok(file) => return Ok(Some(file)),
            Err(err) if lock_contention(&err) => {
                let remaining = wait.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Ok(None);
                }
                cancellable_sleep(delay.min(remaining), cancelled)?;
                delay = (delay * 2).min(Duration::from_millis(50));
            }
            Err(err) => return Err(err),
        }
    }
}

fn byte_lock(handle: &File) -> io::Result<()> {
    // SAFETY: synchronous handle; request exactly the first byte as KD4,
    // Cargo and KDR's managed Python probe do. The handle owns its lock.
    let mut position = unsafe { std::mem::zeroed::<OVERLAPPED>() };
    if unsafe {
        LockFileEx(
            handle.as_raw_handle().cast(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut position,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn busy(path: &Path) -> bool {
    match regular(path, true, false, FULL_SHARE) {
        Ok(handle) => byte_lock(&handle).is_err(),
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

fn present(path: &Path) -> bool {
    !matches!(observed(path), Ok(None))
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn replace_text(path: &Path, text: &str) -> io::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    temp.write_all(text.as_bytes())?;
    temp.persist(path)?;
    Ok(())
}

#[derive(Debug)]
pub struct LaneRoot {
    path: PathBuf,
    identity: Identity,
}

#[derive(Debug)]
pub struct LaneInfo {
    pub name: String,
    pub path: PathBuf,
    pub warm: bool,
    pub quarantined: bool,
}

impl LaneRoot {
    /// Inspect an existing marked root. This does not create a root or a lock.
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = lane_path(path)?;
        let dir = open_dir(&path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        let identity = identity(&dir)?;
        if !marker_is_valid(&path)? {
            return Err(invalid(format!(
                "missing or invalid Cargo lanes root marker: {}",
                path.display()
            )));
        }
        Ok(Self { path, identity })
    }

    /// Adopt only an empty custom root, or the caller's established default
    /// root. Existing marked roots never queue just to re-read their marker.
    pub fn initialize(
        path: &Path,
        default_root: &Path,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<Self> {
        cancel(&mut cancelled)?;
        let path = lane_path(path)?;
        let default = std::path::absolute(default_root)?;
        fs::create_dir_all(&path)?;
        check_ancestors(&path)?;
        let dir = open_dir(&path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        let own_identity = identity(&dir)?;
        if !marker_is_valid(&path)? {
            let _lock = lock_until(
                &path.join(COORDINATION_LOCK),
                Duration::from_secs(1),
                &mut cancelled,
            )?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Cargo lanes root initialization is busy",
                )
            })?;
            cancel(&mut cancelled)?;
            let marker = path.join(ROOT_MARKER);
            if observed(&marker)?.is_none() {
                let is_default = path == default
                    || check_ancestors(&default)
                        .and_then(|()| open_dir(&default, FULL_SHARE))
                        .and_then(|candidate| identity(&candidate))
                        .is_ok_and(|id| own_identity == id);
                if !is_default {
                    for entry in fs::read_dir(&path)? {
                        if !entry?.file_name().eq_ignore_ascii_case(COORDINATION_LOCK) {
                            return Err(invalid(format!(
                                "custom Cargo lanes root must be empty or marked: {}",
                                path.display()
                            )));
                        }
                    }
                }
                let mut temp = tempfile::NamedTempFile::new_in(&path)?;
                writeln!(temp, "{ROOT_MARKER_TEXT}")?;
                temp.persist_noclobber(&marker)?;
            }
            if !marker_is_valid(&path)? {
                return Err(invalid(format!(
                    "invalid Cargo lanes root marker: {}",
                    path.display()
                )));
            }
        }
        Ok(Self {
            path,
            identity: own_identity,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn verified(&self) -> io::Result<File> {
        check_ancestors(&self.path)?;
        let dir = open_dir(&self.path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
        if identity(&dir)? != self.identity || !marker_is_valid(&self.path)? {
            return Err(invalid(
                "Cargo lanes root was replaced or its marker changed",
            ));
        }
        Ok(dir)
    }

    /// List only real lane directories; no reservation, timestamps or maintenance.
    pub fn list(&self) -> io::Result<Vec<LaneInfo>> {
        let _root = self.verified()?;
        let mut lanes = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if validate_lane_name(&name).is_err() {
                continue;
            }
            let path = entry.path();
            if !observed(&path)?.is_some_and(|info| directory(&info) && !indirect(&info)) {
                continue;
            }
            lanes.push(LaneInfo {
                name,
                warm: warm(&path),
                quarantined: present(&path.join(QUARANTINE)),
                path,
            });
        }
        lanes.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(lanes)
    }
}

fn real_dirs(path: &Path) -> io::Result<Vec<PathBuf>> {
    if !observed(path)?.is_some_and(|info| directory(&info) && !indirect(&info)) {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if observed(&path)?.is_some_and(|meta| directory(&meta) && !indirect(&meta)) {
            dirs.push(path);
        }
    }
    Ok(dirs)
}

fn real_dir(path: &Path) -> bool {
    observed(path).is_ok_and(|info| info.is_some_and(|info| directory(&info) && !indirect(&info)))
}

fn warm_profile(path: &Path) -> bool {
    let build = path.join("build");
    (real_dir(&path.join(".fingerprint"))
        && real_dir(&path.join("deps"))
        && (real_dir(&build) || real_dir(&path.join("incremental"))))
        || real_dirs(&build).unwrap_or_default().iter().any(|package| {
            real_dirs(package)
                .unwrap_or_default()
                .iter()
                .any(|unit| real_dir(&unit.join("fingerprint")))
        })
}

fn warm(path: &Path) -> bool {
    real_dirs(path).unwrap_or_default().iter().any(|child| {
        warm_profile(child)
            || real_dirs(child)
                .unwrap_or_default()
                .iter()
                .any(|profile| warm_profile(profile))
    })
}

fn gn_source_link(path: &Path) -> bool {
    if path.file_name() != Some(OsStr::new("gn_root")) || !path.is_symlink() {
        return false;
    }
    let Ok(target) = path.read_link() else {
        return false;
    };
    let Some(package) = target.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let Some(hash_dir) = target.parent() else {
        return false;
    };
    let Some(registry) = hash_dir.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let Some((index, digest)) = registry.rsplit_once('-') else {
        return false;
    };
    static V8: OnceLock<Regex> = OnceLock::new();
    target.is_absolute()
        && hash_dir
            .parent()
            .is_some_and(|p| p.ends_with(Path::new("registry").join("src")))
        && !index.is_empty()
        && index
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && digest.len() == 16
        && digest
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        && V8
            .get_or_init(|| Regex::new(r"^v8-\d+\.\d+\.\d+(?:[-+][\w.-]+)?\z").unwrap())
            .is_match(package)
        && ["gn_out", ".fingerprint", "deps"]
            .iter()
            .all(|name| real_dir(&path.with_file_name(name)))
}

/// Visit direct profile directories and target/profile directories. Any read
/// failure or unexpected reparse point fails the admission/deletion closed.
fn profiles_match(path: &Path, admission: bool, check: impl Fn(&Path) -> bool) -> io::Result<bool> {
    for child in fs::read_dir(path)? {
        let child = child?.path();
        let Some(info) = observed(&child)? else {
            return Ok(true);
        };
        if !directory(&info) {
            continue;
        }
        if indirect(&info) || check(&child) {
            return Ok(true);
        }
        for profile in fs::read_dir(child)? {
            let profile = profile?.path();
            let Some(info) = observed(&profile)? else {
                return Ok(true);
            };
            if directory(&info) {
                if indirect(&info) && admission && gn_source_link(&profile) {
                    continue;
                }
                if indirect(&info) || check(&profile) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn cargo_busy(path: &Path) -> bool {
    let cargo_lock = |dir: &Path| CARGO_LOCKS.iter().any(|name| busy(&dir.join(name)));
    busy(&path.join(RUNNER_LOCK))
        || cargo_lock(path)
        || profiles_match(path, true, cargo_lock).unwrap_or(true)
}

fn modified(path: &Path) -> Option<SystemTime> {
    observed(path)
        .ok()
        .flatten()
        .filter(|info| !indirect(info))
        .and_then(|meta| meta.modified().ok())
}

fn last_use(path: &Path) -> SystemTime {
    modified(&path.join(LAST_USED)).unwrap_or_else(|| {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| modified(&entry.path()))
            .chain(modified(path))
            .max()
            .unwrap_or(UNIX_EPOCH)
    })
}

fn family(name: &str, base: &str) -> bool {
    name.eq_ignore_ascii_case(base)
        || name
            .get(..base.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(base))
            && name
                .get(base.len()..)
                .and_then(|s| s.strip_prefix('-'))
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
}

#[derive(Debug, Default)]
pub struct ReservationOptions {
    pub allow_cold_overflow: bool,
    pub warm_wait_seconds: f64,
    pub max_active_lanes: Option<usize>,
    pub excluded_names: HashSet<String>,
}

#[derive(Debug)]
pub struct LaneReservation {
    name: String,
    target_dir: PathBuf,
    _root: File,
    _target: File,
    lock: File,
    stamp_on_drop: bool,
}

impl LaneReservation {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    /// Duplicate the exclusive Windows file handle for the owning process
    /// supervisor if it must co-hold the lane beyond this Rust value.
    pub fn try_clone_lock(&self) -> io::Result<File> {
        self.lock.try_clone()
    }

    pub fn quarantine(&self) -> io::Result<()> {
        replace_text(
            &self.target_dir.join(QUARANTINE),
            "owned process tree not confirmed stopped\n",
        )
    }

    pub fn finish(mut self) -> io::Result<()> {
        self.stamp_on_drop = false;
        stamp(&self.target_dir)
    }
}

impl Drop for LaneReservation {
    fn drop(&mut self) {
        if self.stamp_on_drop {
            let _ = stamp(&self.target_dir);
        }
    }
}

fn stamp(path: &Path) -> io::Result<()> {
    replace_text(&path.join(LAST_USED), &format!("{}\n", now_seconds()))
}

impl LaneRoot {
    /// Queue until a same-family lane can be reserved, or the caller cancels.
    /// 'base' has already been source-qualified by the caller.
    /// The owning launcher must resolve authenticated inherited custody before
    /// calling this queue. Excluded names only govern candidate eligibility.
    pub fn reserve(
        &self,
        base: &str,
        options: &ReservationOptions,
        mut cancelled: impl FnMut() -> bool,
    ) -> io::Result<LaneReservation> {
        validate_lane_name(base)?;
        if !options.warm_wait_seconds.is_finite()
            || options.warm_wait_seconds < 0.0
            || options.max_active_lanes == Some(0)
        {
            return Err(invalid("invalid Cargo lane reservation limits"));
        }
        cancel(&mut cancelled)?;
        let root = self.verified()?;
        let started = Instant::now();
        let cap = options
            .max_active_lanes
            .or(options.allow_cold_overflow.then_some(8));
        let excluded: HashSet<_> = options
            .excluded_names
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let mut delay = Duration::from_millis(10);
        loop {
            if let Some(_coordination) = lock_until(
                &self.path.join(COORDINATION_LOCK),
                Duration::from_secs(1),
                &mut cancelled,
            )? {
                let allow_cold = options.allow_cold_overflow
                    && started.elapsed().as_secs_f64() >= options.warm_wait_seconds;
                if let Some((name, target_dir, target, lock)) =
                    self.try_reserve(base, allow_cold, cap, &excluded, &mut cancelled)?
                {
                    return Ok(LaneReservation {
                        name,
                        target_dir,
                        _root: root,
                        _target: target,
                        lock,
                        stamp_on_drop: true,
                    });
                }
            }
            cancellable_sleep(delay, &mut cancelled)?;
            delay = (delay + delay / 2).min(Duration::from_millis(250));
        }
    }

    fn try_reserve(
        &self,
        base: &str,
        allow_cold: bool,
        cap: Option<usize>,
        excluded: &HashSet<String>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> io::Result<Option<(String, PathBuf, File, File)>> {
        let mut preferred = Vec::new();
        let mut in_use = 0;
        let mut quarantined = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            cancel(cancelled)?;
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !family(&name, base) || validate_lane_name(&name).is_err() {
                continue;
            }
            let path = entry.path();
            if !real_dir(&path) {
                continue;
            }
            let quarantine = path.join(QUARANTINE);
            let has_quarantine = present(&quarantine);
            if let Some(cap) = cap {
                if busy(&path.join(ACTIVE_LOCK)) || cargo_busy(&path) {
                    in_use += 1;
                    if in_use >= cap {
                        return Ok(None); // Real or unobservable lock occupancy fills the cap.
                    }
                } else if has_quarantine {
                    quarantined.push(quarantine);
                }
            }
            if !has_quarantine && warm(&path) {
                preferred.push((last_use(&path), name));
            }
        }
        if cap.is_some_and(|cap| in_use + quarantined.len() >= cap) {
            // An unlocked target can still have descendants that are not
            // taking Cargo locks. Legacy marker text gives no custody proof.
            return Err(io::Error::other(format!(
                "Cargo lane family {base} is at capacity with unconfirmed cleanup; verify the owning process trees before recovering these markers: {quarantined:?}"
            )));
        }
        preferred.sort_by(|(a_time, a_name), (b_time, b_name)| {
            b_time
                .cmp(a_time)
                .then_with(|| {
                    a_name
                        .to_ascii_lowercase()
                        .cmp(&b_name.to_ascii_lowercase())
                })
                .then_with(|| a_name.cmp(b_name))
        });
        let names = preferred
            .into_iter()
            .map(|(_, name)| (name, true))
            .chain(std::iter::once((base.to_owned(), false)))
            .chain((2..=65).map(|slot| (format!("{base}-{slot}"), false)));
        let mut seen = HashSet::new();
        let mut busy_reusable = false;
        let mut unsafe_paths = Vec::new();
        for (name, warm) in names {
            cancel(cancelled)?;
            let folded = name.to_ascii_lowercase();
            if !seen.insert(folded.clone()) {
                continue;
            }
            let path = self.path.join(&name);
            if observed(&path)?.is_some_and(|info| !directory(&info) || indirect(&info))
                || present(&path.join(QUARANTINE))
            {
                unsafe_paths.push(path);
                continue;
            }
            if excluded.contains(&folded) {
                busy_reusable = true;
                continue;
            }
            if busy_reusable && !warm && !allow_cold {
                return Ok(None);
            }
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            let target = open_dir(&path, FILE_SHARE_READ | FILE_SHARE_WRITE)?;
            let Some(lock) = lock_until(&path.join(ACTIVE_LOCK), Duration::ZERO, cancelled)? else {
                busy_reusable = true;
                continue;
            };
            if cargo_busy(&path) {
                busy_reusable = true;
                continue;
            }
            cancel(cancelled)?;
            stamp(&path)?;
            return Ok(Some((name, path, target, lock)));
        }
        if !busy_reusable && !unsafe_paths.is_empty() {
            return Err(invalid(format!(
                "no safe Cargo lane slots; inspect indirect or quarantined paths: {unsafe_paths:?}"
            )));
        }
        Ok(None)
    }
}

#[derive(Debug, Clone)]
pub struct MaintenanceTicket {
    generation: String,
}

impl MaintenanceTicket {
    pub fn generation(&self) -> &str {
        &self.generation
    }
}

#[derive(Debug)]
pub struct MaintenanceOptions {
    pub prune: bool,
    pub max_passes: usize,
    pub retry_delay: Duration,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        Self {
            prune: false,
            max_passes: 3,
            retry_delay: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Default)]
pub struct MaintenanceReport {
    pub removed: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, io::Error)>,
    pub prune_error: Option<io::Error>,
}

enum LaunchRecord {
    MissingOrStaleMalformed,
    FreshMalformed,
    Valid { generation: String, expires_at: f64 },
}

fn launch_record(path: &Path) -> io::Result<LaunchRecord> {
    let Some(info) = observed(path)? else {
        return Ok(LaunchRecord::MissingOrStaleMalformed);
    };
    if !info.is_file() || indirect(&info) {
        return Err(invalid(format!(
            "not a direct launch record: {}",
            path.display()
        )));
    }
    let parsed = read_record(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(parsed) = parsed
        && let Some(generation) = parsed
            .get("generation")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        && let Some(expires_at) = parsed
            .get("expires_at")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
    {
        return Ok(LaunchRecord::Valid {
            generation: generation.to_owned(),
            expires_at,
        });
    }
    if info.modified()?.elapsed().unwrap_or_default() < LEASE_AGE {
        Ok(LaunchRecord::FreshMalformed)
    } else {
        Ok(LaunchRecord::MissingOrStaleMalformed)
    }
}

fn release_generation(
    root: &Path,
    token: &str,
    guard_wait: Duration,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<bool> {
    let Some(_guard) = lock_until(&root.join(LAUNCH_GUARD), guard_wait, cancelled)? else {
        return Ok(false);
    };
    let path = root.join(LAUNCH_RECORD);
    if matches!(launch_record(&path)?, LaunchRecord::Valid { generation, .. } if generation == token)
    {
        fs::remove_file(path)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

impl LaneRoot {
    /// Claim at most one startup generation. A claim alone never owns deletion.
    /// Trash-only launches are throttled; a caller's live-lane GC due policy
    /// determines 'prune' separately.
    pub fn claim_maintenance(&self, prune: bool) -> io::Result<Option<MaintenanceTicket>> {
        let _root = self.verified()?;
        let worker = self.path.join(WORKER_LOCK);
        if !prune
            && (modified(&worker)
                .is_some_and(|seen| seen.elapsed().unwrap_or_default() < LEASE_AGE)
                || !fs::read_dir(&self.path)?
                    .filter_map(Result::ok)
                    .any(|entry| {
                        entry.file_name().to_str().is_some_and(is_trash_name)
                            && real_dir(&entry.path())
                    }))
        {
            return Ok(None);
        }
        let Some(_guard) =
            lock_until(&self.path.join(LAUNCH_GUARD), Duration::ZERO, &mut || false)?
        else {
            return Ok(None);
        };
        // Never wait on the worker while holding the launch guard. A worker
        // holds its own lock first, and may wait for this guard for handoff.
        let Some(_worker) = lock_until(&worker, Duration::ZERO, &mut || false)? else {
            return Ok(None);
        };
        let path = self.path.join(LAUNCH_RECORD);
        match launch_record(&path)? {
            LaunchRecord::FreshMalformed => return Ok(None),
            LaunchRecord::Valid { expires_at, .. } if expires_at > now_seconds() => {
                return Ok(None);
            }
            _ => {}
        }
        let mut temp = tempfile::Builder::new()
            .prefix(".maintenance-launch-")
            .rand_bytes(24)
            .tempfile_in(&self.path)?;
        let generation = temp
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let record = json!({ "generation": generation, "launcher_pid": std::process::id(),
            "expires_at": now_seconds() + LEASE_AGE.as_secs_f64() });
        writeln!(temp, "{record}")?;
        temp.persist(&path)?;
        Ok(Some(MaintenanceTicket { generation }))
    }

    /// Nonblocking launcher rollback; stale tokens cannot erase a successor.
    pub fn cancel_maintenance_launch(&self, token: &str) -> io::Result<bool> {
        let _root = self.verified()?;
        release_generation(&self.path, token, Duration::ZERO, &mut || false)
    }

    /// Run a caller-supplied native spawn operation, rolling back only this
    /// generation if the spawn fails. The worker validates its token again.
    pub fn launch_maintenance(
        &self,
        prune: bool,
        spawn: impl FnOnce(&Path, &str) -> io::Result<()>,
    ) -> io::Result<bool> {
        let Some(ticket) = self.claim_maintenance(prune)? else {
            return Ok(false);
        };
        if let Err(err) = spawn(&self.path, ticket.generation()) {
            let _ = self.cancel_maintenance_launch(ticket.generation());
            return Err(err);
        }
        Ok(true)
    }

    /// The optional live-lane prune callback uses the caller's existing GC
    /// owner. Failure there is advisory and never disables detached cleanup.
    pub fn run_maintenance(
        &self,
        token: Option<&str>,
        options: &MaintenanceOptions,
        mut cancelled: impl FnMut() -> bool,
        prune: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<Option<MaintenanceReport>> {
        cancel(&mut cancelled)?;
        let _root = self.verified()?;
        if options.max_passes == 0 {
            return Ok(None);
        }
        let Some(worker) =
            lock_until(&self.path.join(WORKER_LOCK), Duration::ZERO, &mut cancelled)?
        else {
            return Ok(None);
        };
        if let Some(token) = token
            && !release_generation(&self.path, token, Duration::from_secs(5), &mut cancelled)?
        {
            return Ok(None);
        }
        // The worker lock stays at a stable pathname after use. Update only
        // the handle's mtime (the trash-only launch cooldown), not its data.
        worker.set_modified(SystemTime::now())?;
        cancel(&mut cancelled)?;
        let mut report = MaintenanceReport::default();
        if options.prune {
            report.prune_error = prune(&self.path).err();
        }
        let _root_after_prune = self.verified()?;
        self.clean_trash(options, &mut cancelled, &mut report)?;
        Ok(Some(report))
    }

    fn clean_trash(
        &self,
        options: &MaintenanceOptions,
        cancelled: &mut impl FnMut() -> bool,
        report: &mut MaintenanceReport,
    ) -> io::Result<()> {
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            cancel(cancelled)?;
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(is_trash_name) {
                continue;
            }
            let path = entry.path();
            match open_dir(&path, FULL_SHARE).and_then(|dir| identity(&dir)) {
                Ok(id) => candidates.push((modified(&path).unwrap_or(UNIX_EPOCH), path, id)),
                Err(_) => report.skipped.push(path),
            }
        }
        candidates.sort();
        for pass in 1..=options.max_passes {
            let mut retry = Vec::new();
            for (time, path, id) in candidates {
                cancel(cancelled)?;
                match remove_trash(&path, id, cancelled) {
                    Ok(true) => report.removed.push(path),
                    Ok(false) => report.skipped.push(path),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => return Err(err),
                    Err(err) if pass == options.max_passes => report.failed.push((path, err)),
                    Err(_) => retry.push((time, path, id)),
                }
            }
            if retry.is_empty() {
                break;
            }
            candidates = retry;
            cancellable_sleep(options.retry_delay, cancelled)?;
        }
        Ok(())
    }
}

fn remove_trash(
    path: &Path,
    expected: Identity,
    cancelled: &mut impl FnMut() -> bool,
) -> io::Result<bool> {
    let Ok(dir) = open_dir(path, FULL_SHARE) else {
        return Ok(false);
    };
    if identity(&dir)? != expected
        || present(&path.join(QUARANTINE))
        || present(&path.join("test-runner-logs"))
    {
        return Ok(false);
    }
    let mut locks = Vec::new();
    for name in [ACTIVE_LOCK, RUNNER_LOCK] {
        // Do not create a probe file. Deny new read/write handles during
        // removal, but share delete so the cleanup can remove the entry.
        match regular(&path.join(name), true, false, FILE_SHARE_DELETE) {
            Ok(lock) => locks.push(lock),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Ok(false),
        }
    }
    // KDR's legacy whole-lane trash may contain a Cargo inode already held
    // by a waiter. Preserve such trees even if all byte-range probes pass.
    let has_cargo_lock = |dir: &Path| CARGO_LOCKS.iter().any(|name| present(&dir.join(name)));
    if has_cargo_lock(path) || profiles_match(path, false, has_cargo_lock).unwrap_or(true) {
        return Ok(false);
    }
    cancel(cancelled)?;
    let Ok(current) = open_dir(path, FULL_SHARE) else {
        return Ok(false);
    };
    if identity(&current)? != expected {
        return Ok(false);
    }
    // std's Windows implementation does not traverse directory junctions or
    // symlinks, including replacements encountered during recursive removal.
    fs::remove_dir_all(path)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStringExt;
    use std::process::Command;

    fn sandbox() -> (tempfile::TempDir, LaneRoot) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("lanes with spaces");
        let lanes = LaneRoot::initialize(&root, &temp.path().join("default"), || false).unwrap();
        (temp, lanes)
    }

    fn make_warm(path: &Path) {
        fs::create_dir_all(path.join("debug/.fingerprint")).unwrap();
        fs::create_dir_all(path.join("debug/deps")).unwrap();
        fs::create_dir_all(path.join("debug/build")).unwrap();
    }

    fn trash(root: &LaneRoot, name: &str) -> PathBuf {
        let path = root.path().join(format!("{name}.trash-20261204120102003"));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("disposable-payload"), b"disposable").unwrap();
        path
    }

    fn make_junction(parent: &Path, link: &str, target: &str) {
        let output = Command::new("cmd.exe")
            .current_dir(parent)
            .args(["/d", "/c", "mklink", "/j", link, target])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "junction fixture failed: {output:?}"
        );
    }

    #[test]
    fn lane_arguments_preserve_tail_and_reject_windows_aliases() {
        let mut args = [
            "-lAnE:check",
            "-LanesRoot",
            "Z:\\lane root",
            "-Fetch",
            "-IsolateCargoHome",
            "-AllowColdOverflow",
            "-WarmWaitSeconds",
            "2.5",
            "-MaintenanceOnly",
            "--",
            "cargo.exe",
            "check",
            "",
            "--",
            "\"quoted\"",
        ]
        .map(OsString::from)
        .to_vec();
        args.push(OsString::from_wide(&[0xd800]));
        let parsed = LaneArguments::parse(&args).unwrap();
        assert_eq!(parsed.lane, "check");
        assert_eq!(parsed.lanes_root, Some(PathBuf::from("Z:\\lane root")));
        assert!(
            parsed.fetch
                && parsed.isolate_cargo_home
                && parsed.allow_cold_overflow
                && parsed.maintenance_only
        );
        assert_eq!(parsed.warm_wait_seconds, 2.5);
        assert_eq!(parsed.command, args[10..]);
        assert_eq!(
            LaneArguments::parse(&["dev".into(), "cargo".into(), "check".into()])
                .unwrap()
                .command,
            [OsString::from("cargo"), OsString::from("check")]
        );
        for bad in [
            "",
            "abc/def",
            "abc\\def",
            "K",
            "...",
            "dir.",
            "con.txt",
            "NUL",
            "LPT9",
            "build.TRASH-20261204120102003",
            ".MAINTENANCE-LAUNCH.JSON",
        ] {
            assert!(validate_lane_name(bad).is_err(), "{bad}");
        }
        for bad in ["NaN", "-1", "inf", "1e9999"] {
            assert!(
                LaneArguments::parse(&["ok".into(), "-WarmWaitSeconds".into(), bad.into()])
                    .is_err()
            );
        }
        assert!(LaneArguments::parse(&["cargo.exe".into(), "check".into()]).is_err());
        assert!(LaneArguments::parse(&["-Lane:-dev".into()]).is_err());
        assert_eq!(
            qualify_lane_name("check", "abc").unwrap(),
            "check-ws-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn lane_root_listing_is_read_only_and_refuses_unowned_or_indirect_roots() {
        let (temp, root) = sandbox();
        fs::remove_file(root.path().join(COORDINATION_LOCK)).unwrap();
        let known = root.path().join("case");
        make_warm(&known);
        fs::write(known.join(QUARANTINE), "").unwrap();
        let _detached = trash(&root, "junk");
        let missing = temp.path().join("never-create");
        assert!(LaneRoot::open(&missing).is_err());
        assert!(!missing.exists());

        let outside = temp.path().join("outside");
        let outside_child = outside.join("child");
        fs::create_dir_all(&outside_child).unwrap();
        fs::write(outside_child.join(ROOT_MARKER), ROOT_MARKER_TEXT).unwrap();
        make_junction(temp.path(), "junction", "outside");
        assert!(LaneRoot::open(&temp.path().join("junction/child")).is_err());
        assert!(
            LaneRoot::initialize(&temp.path().join("junction/new"), &missing, || false).is_err()
        );
        assert!(!outside.join("new").exists());

        assert!(LaneRoot::initialize(&outside, &missing, || false).is_err());
        assert!(!outside.join(ROOT_MARKER).exists());
        let default = LaneRoot::initialize(&outside, &outside, || false).unwrap();
        assert!(default.path().join(ROOT_MARKER).is_file());

        let listed = LaneRoot::open(root.path()).unwrap().list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "case");
        assert!(listed[0].warm && listed[0].quarantined);
        for control in [
            ACTIVE_LOCK,
            LAST_USED,
            COORDINATION_LOCK,
            WORKER_LOCK,
            LAUNCH_GUARD,
            LAUNCH_RECORD,
        ] {
            assert!(!root.path().join(control).exists());
            assert!(!known.join(control).exists());
        }
    }

    #[test]
    fn lane_reservation_reuses_warm_sibling_and_keeps_exclusivity_until_final_handle_drops() {
        let (_temp, root) = sandbox();
        let sibling = root.path().join("Dev-4");
        fs::create_dir_all(sibling.join("target/windows/build/pkg/unit/fingerprint")).unwrap();
        let first = root
            .reserve("dev", &ReservationOptions::default(), || false)
            .unwrap();
        assert_eq!(first.name(), "Dev-4");
        let co_owner = first.try_clone_lock().unwrap();
        first.finish().unwrap();
        let start = Instant::now();
        assert_eq!(
            root.reserve("dev", &ReservationOptions::default(), || start.elapsed()
                >= Duration::from_millis(50))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!root.path().join("dev").exists());
        let overflow = root
            .reserve(
                "dev",
                &ReservationOptions {
                    allow_cold_overflow: true,
                    ..Default::default()
                },
                || false,
            )
            .unwrap();
        assert_eq!(overflow.name(), "dev");
        overflow.quarantine().unwrap();
        drop(co_owner);
        let reused = root
            .reserve("dev", &ReservationOptions::default(), || false)
            .unwrap();
        assert_eq!(reused.target_dir(), sibling);
        drop(reused);
        assert!(sibling.join(LAST_USED).is_file());
    }

    #[test]
    fn lane_reservation_probes_real_cargo_profile_byte_range_and_cancellation_releases_coordination()
     {
        let (_temp, root) = sandbox();
        let profile = root.path().join("dev/target/debug");
        fs::create_dir_all(&profile).unwrap();
        let path = profile.join(".cargo-build-lock");
        let cargo = regular(&path, true, true, FULL_SHARE).unwrap();
        byte_lock(&cargo).unwrap();

        let start = Instant::now();
        assert_eq!(
            root.reserve("dev", &ReservationOptions::default(), || start.elapsed()
                >= Duration::from_millis(50))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!root.path().join("dev-2").exists());
        let other = root
            .reserve("other", &ReservationOptions::default(), || false)
            .unwrap();
        assert_eq!(other.name(), "other");
        drop(cargo);

        let start = Instant::now();
        let admitted = root
            .reserve("dev", &ReservationOptions::default(), || {
                start.elapsed() >= Duration::from_secs(2)
            })
            .unwrap();
        assert_eq!(admitted.name(), "dev");
    }

    #[test]
    fn lane_maintenance_generations_fence_stale_and_failed_launches() {
        let (_temp, root) = sandbox();
        let record = root.path().join(LAUNCH_RECORD);
        let initial = trash(&root, "target");
        fs::write(&record, "invalid partial write").unwrap();
        assert!(root.claim_maintenance(true).unwrap().is_none());
        File::options()
            .write(true)
            .open(&record)
            .unwrap()
            .set_modified(SystemTime::now() - LEASE_AGE - Duration::from_secs(1))
            .unwrap();
        let first = root.claim_maintenance(true).unwrap().unwrap();
        assert!(root.claim_maintenance(true).unwrap().is_none());
        assert!(
            !root
                .cancel_maintenance_launch(&first.generation().to_ascii_uppercase())
                .unwrap()
        );
        let mut expired: Value =
            serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
        expired["expires_at"] = json!(0);
        replace_text(&record, &expired.to_string()).unwrap();
        let next = root.claim_maintenance(true).unwrap().unwrap();
        assert_ne!(first.generation(), next.generation());
        assert!(!root.cancel_maintenance_launch(first.generation()).unwrap());
        assert!(
            root.run_maintenance(
                Some(first.generation()),
                &MaintenanceOptions::default(),
                || false,
                |_| Ok(())
            )
            .unwrap()
            .is_none()
        );
        assert!(initial.exists());
        assert!(root.cancel_maintenance_launch(next.generation()).unwrap());

        assert!(
            root.launch_maintenance(true, |path, token| {
                assert_eq!(path, root.path());
                assert!(!token.is_empty());
                Err(io::Error::other("synthetic spawn failure"))
            })
            .is_err()
        );
        assert!(!record.exists());
        let owner = regular(&root.path().join(WORKER_LOCK), true, true, 0).unwrap();
        assert!(root.claim_maintenance(true).unwrap().is_none());
        drop(owner);
        let current = root.claim_maintenance(true).unwrap().unwrap();
        let report = root
            .run_maintenance(
                Some(current.generation()),
                &MaintenanceOptions::default(),
                || false,
                |_| Ok(()),
            )
            .unwrap()
            .unwrap();
        assert_eq!(report.removed, [initial]);
        assert!(!record.exists());
        assert!(root.path().join(WORKER_LOCK).exists());
    }

    #[test]
    fn lane_maintenance_retains_evidence_locks_quarantine_and_junctions_when_prune_fails() {
        let (temp, root) = sandbox();
        let safe = trash(&root, "safe");
        let evidence = trash(&root, "evidence");
        fs::create_dir(evidence.join("test-runner-logs")).unwrap();
        let quarantined = trash(&root, "quarantine");
        fs::write(quarantined.join(QUARANTINE), b"unknown descendants").unwrap();
        let locked = trash(&root, "locked");
        let lock = regular(&locked.join(ACTIVE_LOCK), true, true, 0).unwrap();
        let legacy = trash(&root, "legacy");
        let profile = legacy.join("windows/debug");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join(".cargo-artifact-lock"), "").unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"outside").unwrap();
        let linked = trash(&root, "linked");
        make_junction(&linked, "junction", "..\\..\\outside");
        let live = root.path().join("not-trash");
        make_warm(&live);

        let options = MaintenanceOptions {
            prune: true,
            ..Default::default()
        };
        let report = root
            .run_maintenance(
                None,
                &options,
                || false,
                |_| Err(io::Error::other("synthetic prune failure")),
            )
            .unwrap()
            .unwrap();
        assert_eq!(report.removed, [safe]);
        assert!(report.failed.is_empty());
        assert!(report.prune_error.is_some());
        for retained in [evidence, quarantined, locked.clone(), legacy, linked, live] {
            assert!(
                retained.is_dir(),
                "deleted retained path {}",
                retained.display()
            );
        }
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"outside");
        assert!(root.claim_maintenance(false).unwrap().is_none());
        drop(lock);
        let report = root
            .run_maintenance(None, &MaintenanceOptions::default(), || false, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(report.removed, [locked]);
    }
}
