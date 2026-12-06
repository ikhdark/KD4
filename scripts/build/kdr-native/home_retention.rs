//! Prompt cleanup for *fresh*, single-use KDR runtime homes.
//!
//! This namespace cannot adopt a caller's home or a legacy replay slot. A
//! producer must hold the lease through child shutdown and publish completion
//! only after durable evidence and all consumers no longer depend on the home.
//! Loss of the producer before that point leaves unknown custody, not expiry.
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    mem::size_of,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::{Component, Path, PathBuf, Prefix},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FileDispositionInfo,
    FileDispositionInfoEx, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    GetFileType, SetFileInformationByHandle,
};

const RELEASE_BUDGET: Duration = Duration::from_secs(30);
const ROOT: &str = "ephemeral-homes-v1";
const SLOT_PREFIX: &str = "home-";
const RANDOM_CHARS: usize = 16;
const HOME: &str = "payload";
const LEASE: &str = "lease";
const SEALED: &str = "released-v1.json";
const MAX_RECORD: u64 = 4096;
const MAX_TREE_DEPTH: usize = 128;
const MAX_TREE_HANDLES: usize = 32_768;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn contention(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(32 | 33))
}

// Use verbatim local paths throughout, including when appending names from
// read_dir. DOS normalization must not translate a distinct on-disk name.
fn verbatim(path: &Path) -> io::Result<PathBuf> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(invalid("runtime state must be an absolute local path"));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || components.next() != Some(Component::RootDir)
        || !components.all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(invalid(
            "runtime state must be an absolute local path without traversal",
        ));
    }
    let path: PathBuf = path.components().collect();
    if matches!(prefix.kind(), Prefix::VerbatimDisk(_)) {
        Ok(path)
    } else {
        let mut result = OsString::from(r"\\?\");
        result.push(path);
        Ok(result.into())
    }
}

fn checked(file: &File) -> io::Result<bool> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // The borrowed handle and output buffer are valid for this synchronous call.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(invalid("linked or non-disk runtime home entry"));
    }
    Ok(directory)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    volume: u64,
    file: [u8; 16],
    created: Duration,
}

fn identity(file: &File) -> io::Result<Identity> {
    let mut id = FILE_ID_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Identity {
        volume: id.VolumeSerialNumber,
        file: id.FileId.Identifier,
        created: epoch(file.metadata()?.created()?)?,
    })
}

fn epoch(now: SystemTime) -> io::Result<Duration> {
    now.duration_since(UNIX_EPOCH).map_err(io::Error::other)
}

fn directory(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if !checked(&file)? {
        return Err(invalid("runtime home ancestor must be a directory"));
    }
    Ok(file)
}

struct Root {
    path: PathBuf,
    _pins: Vec<File>,
}

impl Root {
    fn open(state: &Path, create: bool) -> io::Result<Option<Self>> {
        let state = verbatim(state)?;
        let paths: Vec<_> = state
            .ancestors()
            .take_while(|path| path.has_root())
            .collect();
        let mut pins = Vec::with_capacity(paths.len() + 1);
        for path in paths.into_iter().rev() {
            match directory(path) {
                Ok(pin) => pins.push(pin),
                Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        let path = state.join(ROOT);
        if create {
            match fs::create_dir(&path) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
        }
        match directory(&path) {
            Ok(pin) => {
                pins.push(pin);
                Ok(Some(Self { path, _pins: pins }))
            }
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn regular_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    options
}

fn regular(file: File) -> io::Result<File> {
    if checked(&file)? {
        return Err(invalid(
            "runtime home record or lease must be a regular file",
        ));
    }
    Ok(file)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Seal {
    version: u8,
    slot: Identity,
    lease: Identity,
    home: Identity,
    inactive_since: Duration,
}

/// Holds the (non-shared) Windows lease. Dropping without sealing preserves the
/// home; a process exit alone cannot attest that no evidence depends on it.
pub struct HomeLease {
    _root: Root,
    slot: File,
    lease: File,
    home: File,
    path: PathBuf,
}

impl HomeLease {
    /// The state root comes from the owning KDR runtime, not from CODEX_HOME or
    /// a user's supplied home path. Only the fixed subdirectory is managed.
    pub fn create(state: &Path) -> io::Result<Self> {
        let root = Root::open(state, true)?.ok_or_else(|| invalid("runtime home store absent"))?;
        // Do not adopt existing entries or recursively clean up anything after
        // an admission error; the incomplete entry lacks a release seal.
        let path = tempfile::Builder::new()
            .prefix(SLOT_PREFIX)
            .rand_bytes(RANDOM_CHARS)
            .tempdir_in(&root.path)?
            .keep();
        let slot = directory(&path)?;
        let lease = regular(
            regular_options()
                .write(true)
                .create_new(true)
                .open(path.join(LEASE))?,
        )?;
        let path = path.join(HOME);
        fs::create_dir(&path)?;
        let home = directory(&path)?;
        Ok(Self {
            _root: root,
            slot,
            lease,
            home,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Irreversibly end use after the process owner has settled every child and
    /// the evidence consumer has published/validated all retained copies
    /// outside this namespace. Never call on uncertain or partial custody.
    /// A cleanup failure after publication leaves the seal for a later sweep.
    pub fn seal_after_custody(self) -> io::Result<()> {
        self.write_seal(epoch(SystemTime::now())?)?;
        let slot_path = self
            .path
            .parent()
            .expect("newly created payload has a slot")
            .to_path_buf();
        let Self {
            _root,
            slot,
            lease,
            home,
            ..
        } = self;
        drop((home, slot, lease));
        let deadline = Instant::now() + RELEASE_BUDGET;
        match retire(&slot_path, deadline, &mut || budget(deadline))? {
            Outcome::Removed | Outcome::Gone => Ok(()),
            Outcome::Busy => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "released runtime home cleanup is busy",
            )),
            Outcome::Unknown => Err(invalid(
                "released runtime home identity could not be verified",
            )),
        }
        // _root pins the store through retirement. If a pass fails or is
        // interrupted, the stable seal permits the normal sweep to resume.
    }

    fn write_seal(&self, inactive_since: Duration) -> io::Result<()> {
        let seal = Seal {
            version: 1,
            slot: identity(&self.slot)?,
            lease: identity(&self.lease)?,
            home: identity(&self.home)?,
            inactive_since,
        };
        let parent = self
            .path
            .parent()
            .expect("newly created payload has a slot");
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut pending, &seal)?;
        pending.write_all(b"\n")?;
        pending.as_file().sync_all()?;
        pending.persist_noclobber(parent.join(SEALED))?;
        Ok(())
    }
}

#[derive(Default, Debug)]
pub struct SweepReport {
    pub removed: usize,
    pub busy: usize,
    pub unknown: usize,
    pub deadline_reached: bool,
    pub failures: Vec<(PathBuf, io::Error)>,
    pub failures_omitted: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Removed,
    Busy,
    Unknown,
    Gone,
}

fn slot_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(SLOT_PREFIX))
        .is_some_and(|name| {
            name.len() == RANDOM_CHARS && name.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn budget(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "runtime home retention deadline",
        ));
    }
    Ok(())
}

struct Entry {
    file: File,
    directory: bool,
    children: Vec<Entry>,
}

impl Entry {
    fn open(path: &Path) -> io::Result<Self> {
        // A live file reader/writer, external rename, or existing incompatible
        // handle refuses admission. Never clear read-only state through a path.
        let file = OpenOptions::new()
            .access_mode(DELETE | FILE_READ_DATA | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let directory = checked(&file)?;
        Ok(Self {
            file,
            directory,
            children: Vec::new(),
        })
    }

    fn preflight(
        &mut self,
        path: &Path,
        depth: usize,
        remaining: &mut usize,
        deadline: Instant,
    ) -> io::Result<()> {
        budget(deadline)?;
        if depth >= MAX_TREE_DEPTH || *remaining == 0 {
            return Err(invalid("runtime home exceeds the safe preflight limit"));
        }
        *remaining -= 1;
        if self.directory {
            for descendant in fs::read_dir(path)? {
                budget(deadline)?;
                let descendant = descendant?;
                if descendant.file_name().as_encoded_bytes().contains(&b':') {
                    return Err(invalid("ambiguous runtime home child name"));
                }
                let path = descendant.path();
                let mut child = Self::open(&path)?;
                child.preflight(&path, depth + 1, remaining, deadline)?;
                self.children.push(child);
            }
        }
        Ok(())
    }

    fn remove(self, before_delete: &mut impl FnMut() -> io::Result<()>) -> io::Result<()> {
        for child in self.children {
            child.remove(before_delete)?;
        }
        before_delete()?;
        if checked(&self.file)? != self.directory {
            return Err(invalid("runtime home entry changed kind"));
        }
        let legacy = FILE_DISPOSITION_INFO { DeleteFile: true };
        // FileDispositionInfoEx carries a DWORD: DELETE | IGNORE_READONLY_ATTRIBUTE.
        // This removes the exact entry without changing its attributes.
        let readonly = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        let (class, data, len) = if self.file.metadata()?.permissions().readonly() {
            (
                FileDispositionInfoEx,
                (&raw const readonly).cast(),
                size_of::<FILE_DISPOSITION_INFO_EX>(),
            )
        } else {
            (
                FileDispositionInfo,
                (&raw const legacy).cast(),
                size_of::<FILE_DISPOSITION_INFO>(),
            )
        };
        if unsafe { SetFileInformationByHandle(self.file.as_raw_handle(), class, data, len as u32) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(()) // Closing commits deletion of this entry, while ancestors stay pinned.
    }
}

fn retire(
    path: &Path,
    deadline: Instant,
    before_delete: &mut impl FnMut() -> io::Result<()>,
) -> io::Result<Outcome> {
    let slot = directory(path)?;
    let home_path = path.join(HOME);
    match fs::symlink_metadata(&home_path) {
        Ok(_) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Gone),
        Err(error) => return Err(error),
    }
    let lease = match regular_options().write(true).open(path.join(LEASE)) {
        Ok(file) => regular(file)?,
        Err(error) if contention(&error) => return Ok(Outcome::Busy),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Unknown),
        Err(error) => return Err(error),
    };
    let marker = match regular_options().open(path.join(SEALED)) {
        Ok(file) => regular(file)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Outcome::Unknown),
        Err(error) => return Err(error),
    };
    let mut raw = Vec::new();
    (&marker).take(MAX_RECORD + 1).read_to_end(&mut raw)?;
    let Ok(seal) = serde_json::from_slice::<Seal>(&raw) else {
        return Ok(Outcome::Unknown);
    };
    if raw.len() as u64 > MAX_RECORD
        || seal.version != 1
        || identity(&slot)? != seal.slot
        || identity(&lease)? != seal.lease
    {
        return Ok(Outcome::Unknown);
    }
    let mut home = Entry::open(&home_path)?;
    if !home.directory || identity(&home.file)? != seal.home {
        return Ok(Outcome::Unknown);
    }
    let mut remaining = MAX_TREE_HANDLES;
    home.preflight(&home_path, 0, &mut remaining, deadline)?;
    home.remove(before_delete)?;
    // Keep the stable lease and seal. An interrupted sweep can retry the exact
    // remaining payload, and neither admission nor cleanup recycles this slot.
    Ok(Outcome::Removed)
}

/// Run as part of the owner's existing bounded maintenance trigger; an absent
/// store is a no-op. No benchmark/evidence/explicit-user-home paths are scanned.
pub fn sweep(state: &Path, deadline: Instant) -> io::Result<SweepReport> {
    let mut report = SweepReport::default();
    let Some(root) = Root::open(state, false)? else {
        return Ok(report);
    };
    for slot in fs::read_dir(&root.path)? {
        if Instant::now() >= deadline {
            report.deadline_reached = true;
            break;
        }
        let path = slot?.path();
        if !slot_name(&path) {
            continue;
        }
        match retire(&path, deadline, &mut || budget(deadline)) {
            Ok(Outcome::Removed) => report.removed += 1,
            Ok(Outcome::Busy) => report.busy += 1,
            Ok(Outcome::Unknown) => report.unknown += 1,
            Ok(Outcome::Gone) => (),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                report.deadline_reached = true;
                break;
            }
            Err(error) if contention(&error) => report.busy += 1,
            Err(error) if report.failures.len() < 16 => report.failures.push((path, error)),
            Err(_) => report.failures_omitted += 1,
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::windows::{fs::symlink_dir, process::CommandExt},
        sync::mpsc,
        thread,
    };

    fn now() -> Duration {
        epoch(SystemTime::now()).unwrap()
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[test]
    fn released_home_is_removed_immediately_without_adopting_others() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path();
        assert_eq!(sweep(state, deadline()).unwrap().removed, 0);
        assert!(!state.join(ROOT).exists());

        let old = HomeLease::create(state).unwrap();
        let old_path = old.path.clone();
        let disposable = old_path.join("cache");
        fs::create_dir(&disposable).unwrap();
        let read_only = disposable.join("replay");
        fs::write(&read_only, b"cache").unwrap();
        let mut permissions = fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).unwrap();
        old.seal_after_custody().unwrap();
        assert!(!old_path.exists());
        let released = HomeLease::create(state).unwrap();
        let released_path = released.path.clone();
        // Seed a completed seal without running the inline retire, as if the
        // producer stopped between writing the seal and deleting the payload.
        released
            .write_seal(now() + Duration::from_secs(60))
            .unwrap();
        drop(released);
        let active = HomeLease::create(state).unwrap();
        let unknown = HomeLease::create(state).unwrap();
        let unknown_path = unknown.path.clone();
        drop(unknown); // A producer crash does not establish evidence custody.
        let counterfeit = state.join(ROOT).join("home-abcdefghijklmnop");
        fs::create_dir(&counterfeit).unwrap();
        fs::create_dir(counterfeit.join(HOME)).unwrap();
        fs::write(counterfeit.join(LEASE), b"unknown producer").unwrap();
        fs::copy(
            released_path.parent().unwrap().join(SEALED),
            counterfeit.join(SEALED),
        )
        .unwrap();
        let real_home = state.join("user-home");
        fs::create_dir(&real_home).unwrap();
        fs::write(real_home.join("sessions"), b"protected").unwrap();

        let report = sweep(state, deadline()).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!((report.removed, report.busy, report.unknown), (1, 1, 2));
        assert!(!released_path.exists());
        for kept in [active.path(), &unknown_path, &real_home, &counterfeit] {
            assert!(kept.exists(), "{kept:?}");
        }
    }

    #[test]
    fn substituted_payload_and_hardlink_are_never_removed() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path();
        let stamp = now();
        let wrong = HomeLease::create(state).unwrap();
        let wrong_path = wrong.path.clone();
        wrong.write_seal(stamp).unwrap();
        drop(wrong);
        fs::rename(&wrong_path, wrong_path.with_file_name("prior")).unwrap();
        fs::create_dir(&wrong_path).unwrap();
        fs::write(wrong_path.join("stranger"), b"keep").unwrap();

        let linked = HomeLease::create(state).unwrap();
        let linked_path = linked.path.clone();
        let protected = state.join("evidence");
        fs::write(&protected, b"retained evidence").unwrap();
        fs::hard_link(&protected, linked_path.join("hardlink")).unwrap();
        fs::write(linked_path.join("plain"), b"keep as well").unwrap();
        linked.write_seal(stamp).unwrap();
        drop(linked);

        let report = sweep(state, deadline()).unwrap();
        assert_eq!(
            (report.removed, report.unknown, report.failures.len()),
            (0, 1, 1)
        );
        assert!(wrong_path.join("stranger").exists());
        assert!(linked_path.join("plain").exists());
        assert!(linked_path.join("hardlink").exists());
        assert_eq!(fs::read(&protected).unwrap(), b"retained evidence");
    }

    #[test]
    fn a_reparse_descendant_blocks_the_entire_home() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path();
        let target = state.join("retain");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("sentinel"), b"keep").unwrap();
        let home = HomeLease::create(state).unwrap();
        let path = home.path.clone();
        // Directory symlinks need Developer Mode or privilege. Use a
        // directory junction as the ordinary Windows checkout fallback.
        let relative = path.strip_prefix(verbatim(state).unwrap()).unwrap();
        let link = state.join(relative).join("redirect");
        if symlink_dir(&target, &link).is_err() {
            let status = std::process::Command::new("cmd.exe")
                .arg("/C")
                .raw_arg(format!(
                    r#"mklink /J "{}" "{}""#,
                    link.display(),
                    target.display()
                ))
                .status()
                .unwrap();
            assert!(status.success());
        }
        fs::write(path.join("plain"), b"keep too").unwrap();
        let stamp = now();
        home.write_seal(stamp).unwrap();
        drop(home);

        let report = sweep(state, deadline()).unwrap();
        assert_eq!((report.removed, report.failures.len()), (0, 1));
        assert!(link.exists());
        assert!(path.join("plain").exists());
        assert_eq!(fs::read(target.join("sentinel")).unwrap(), b"keep");
    }

    #[test]
    fn concurrent_sweep_cannot_claim_partial_removal_and_later_pass_recovers() {
        let fixture = tempfile::tempdir().unwrap();
        let state = fixture.path();
        let home = HomeLease::create(state).unwrap();
        let path = home.path.clone();
        fs::write(path.join("one"), b"one").unwrap();
        fs::write(path.join("two"), b"two").unwrap();
        let stamp = now();
        home.write_seal(stamp).unwrap();
        drop(home);
        let (ready, paused) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        thread::scope(|scope| {
            let slot_path = path.parent().unwrap();
            let first = scope.spawn(move || {
                let mut step = 0;
                retire(slot_path, deadline(), &mut || {
                    step += 1;
                    if step == 2 {
                        ready.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(10)).unwrap();
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                })
            });
            paused.recv_timeout(Duration::from_secs(10)).unwrap();
            let concurrent = sweep(state, deadline()).unwrap();
            assert_eq!((concurrent.removed, concurrent.busy), (0, 1));
            resume.send(()).unwrap();
            assert_eq!(
                first.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
        });
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        let recovery = sweep(state, deadline()).unwrap();
        assert_eq!(recovery.removed, 1, "{:?}", recovery.failures);
        assert!(!path.exists());
        assert!(path.parent().unwrap().join(LEASE).exists());
        assert!(path.parent().unwrap().join(SEALED).exists());
        assert_eq!(sweep(state, deadline()).unwrap().removed, 0);
    }
}
