//! Checkout-owned, single-use scratch homes for the stage-zero Windows launcher.
//! A producer can release only an allocated token, after settling all users and
//! retaining required evidence elsewhere. Process exit alone is not custody.

use crate::{artifact_retention::check_regular, resources::canonical_main_root};
use std::{
    ffi::{OsString, c_void},
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, RawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STORE: &str = "private-homes-v1";
const SLOT_PREFIX: &str = "home-";
const PAYLOAD: &str = "payload";
const RECORD: &str = "owner-v1";
const OWNED: &[u8; 8] = b"KDRPH01\0";
const RELEASED: &[u8; 8] = b"KDRPHR1\0";
const TOKEN_LEN: usize = 32;
const ID_LEN: usize = 32;
const HEADER: usize = OWNED.len() + TOKEN_LEN + 3 * ID_LEN;
const FOOTER: usize = RELEASED.len() + 16;
const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const INLINE_BUDGET: Duration = Duration::from_secs(5);
const SWEEP_BUDGET: Duration = Duration::from_millis(750);
const MAX_DEPTH: usize = 128;
const MAX_ENTRIES: usize = 32_768;

const REPARSE: u32 = 0x400;
const READ_DATA: u32 = 1; // FILE_LIST_DIRECTORY for a directory
const READ_ATTRIBUTES: u32 = 0x80;
const DELETE: u32 = 0x0001_0000;
const SHARE_READ_WRITE: u32 = 3;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFileType(file: RawHandle) -> u32;
    fn GetFileInformationByHandleEx(file: RawHandle, class: i32, info: *mut u8, size: u32) -> i32;
    fn SetFileInformationByHandle(file: RawHandle, class: u32, info: *const u8, size: u32) -> i32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: *mut c_void, buffer: *mut u8, length: u32, flags: u32) -> i32;
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[derive(Debug)]
enum RetirementLimit {
    Depth,
    EntryCount,
}

impl fmt::Display for RetirementLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Depth => write!(f, "retirement depth limit ({MAX_DEPTH}) exceeded"),
            Self::EntryCount => write!(f, "retirement entry limit ({MAX_ENTRIES}) exceeded"),
        }
    }
}

impl std::error::Error for RetirementLimit {}

impl RetirementLimit {
    fn error(self) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, self)
    }
}

fn token_name(name: &str) -> bool {
    name.len() == TOKEN_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn token() -> io::Result<String> {
    let mut bytes = [0; TOKEN_LEN / 2];
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG, with no algorithm handle.
    let status = unsafe {
        BCryptGenRandom(std::ptr::null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, 2)
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "private home RNG failed: {status:#x}"
        )));
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn content_kind(file: &File) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if unsafe { GetFileType(file.as_raw_handle()) } != 1
        || metadata.file_attributes() & REPARSE != 0
    {
        return Err(invalid("linked or non-disk private home entry"));
    }
    if metadata.is_dir() {
        return Ok(true);
    }
    check_regular(file)?; // Includes single-link enforcement for ordinary files.
    Ok(false)
}

fn identity(file: &File) -> io::Result<[u8; ID_LEN]> {
    // FILE_ID_INFO starts with a u64 volume serial, followed by a 128-bit ID.
    let mut info = [0u64; 3];
    if unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), 18, info.as_mut_ptr().cast(), 24)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut bytes = [0; ID_LEN];
    for (chunk, word) in bytes[..24].chunks_exact_mut(8).zip(info) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    bytes[24..].copy_from_slice(&file.metadata()?.creation_time().to_le_bytes());
    Ok(bytes)
}

fn open_path(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(share)
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
        .open(path)
}

fn dir(path: &Path, access: u32, share: u32) -> io::Result<File> {
    let file = open_path(path, access, share)?;
    if !content_kind(&file)? {
        return Err(invalid("expected an ordinary private home directory"));
    }
    Ok(file)
}

fn create_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn pin_checkout(root: &Path, pins: &mut Vec<File>) -> io::Result<PathBuf> {
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(invalid(
            "private home checkout must be an absolute local path",
        ));
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || components.next() != Some(Component::RootDir)
        || !components.all(|part| {
            matches!(part, Component::Normal(name) if name.to_str().is_some_and(|s| {
                !s.is_empty()
                    && !s.ends_with(['.', ' '])
                    && !s.chars().any(|c| c == ':' || c.is_control())
            }))
        })
    {
        return Err(invalid("invalid private home checkout path"));
    }
    // Do not normalize DOS aliases while constructing or enumerating paths.
    let mut raw = OsString::from(r"\\?\");
    if matches!(prefix.kind(), Prefix::VerbatimDisk(_)) {
        raw = root.as_os_str().to_owned();
    } else {
        raw.push(root);
    }
    let path = PathBuf::from(raw);
    let ancestors: Vec<_> = path.ancestors().take_while(|p| p.has_root()).collect();
    for ancestor in ancestors.into_iter().rev() {
        pins.push(dir(ancestor, READ_ATTRIBUTES, SHARE_READ_WRITE)?);
    }
    Ok(path)
}

struct Store {
    path: PathBuf,
    visible_path: PathBuf,
    _pins: Vec<File>,
}

impl Store {
    fn open(root: &Path, create: bool) -> io::Result<Option<Self>> {
        let root = std::path::absolute(root)?;
        let owner = canonical_main_root(&root);
        let mut pins = Vec::new();
        let mut path = pin_checkout(&root, &mut pins)?;
        if owner != root {
            let workspace_local = path.join(".local");
            path = pin_checkout(owner, &mut pins)?;
            let owner_local = dir(&path.join(".local"), READ_ATTRIBUTES, SHARE_READ_WRITE)?;
            let link = open_path(&workspace_local, READ_ATTRIBUTES, SHARE_READ_WRITE)?;
            let link_metadata = link.metadata()?;
            let wrong_store =
                || invalid("KDR workspace does not link to the canonical local store");
            if !link_metadata.is_dir() || link_metadata.file_attributes() & REPARSE == 0 {
                return Err(wrong_store());
            }
            // Follow only this workspace alias for the identity check. All
            // create, open and retirement paths below use the pinned owner.
            let linked_local = OpenOptions::new()
                .access_mode(READ_ATTRIBUTES)
                .share_mode(SHARE_READ_WRITE)
                .custom_flags(BACKUP_SEMANTICS)
                .open(&workspace_local)?;
            if !content_kind(&linked_local)? || identity(&linked_local)? != identity(&owner_local)? {
                return Err(wrong_store());
            }
            pins.extend([owner_local, link, linked_local]);
        }
        for part in [".local", "scratch", STORE] {
            path.push(part);
            if create {
                create_dir(&path)?;
            }
            match dir(&path, READ_ATTRIBUTES, SHARE_READ_WRITE) {
                Ok(pin) => pins.push(pin),
                Err(error) if !create && error.kind() == io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Self {
            path,
            visible_path: owner.join(".local").join("scratch").join(STORE),
            _pins: pins,
        }))
    }

    fn create(&self) -> io::Result<(String, PathBuf)> {
        // Do not adopt an existing slot, even if an RNG collision occurs.
        let (token, path) = loop {
            let token = token()?;
            let path = self.path.join(format!("{SLOT_PREFIX}{token}"));
            match fs::create_dir(&path) {
                Ok(()) => break (token, path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let slot = dir(&path, READ_ATTRIBUTES, SHARE_READ_WRITE)?;
        let home = path.join(PAYLOAD);
        fs::create_dir(&home)?;
        let home = dir(&home, READ_ATTRIBUTES, SHARE_READ_WRITE)?;
        let mut record = record(&path, true)?;
        record.write_all(OWNED)?;
        record.write_all(token.as_bytes())?;
        let identities = [identity(&slot)?, identity(&record)?, identity(&home)?];
        for id in identities {
            record.write_all(&id)?;
        }
        record.sync_all()?;
        let visible = self
            .visible_path
            .join(format!("{SLOT_PREFIX}{token}"))
            .join(PAYLOAD);
        Ok((token, visible))
    }
}

fn record(slot: &Path, create: bool) -> io::Result<File> {
    // One exclusive record serializes seal, inline retirement and later sweep.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(0xc000_0000 | DELETE) // GENERIC_READ | GENERIC_WRITE | DELETE
        .share_mode(0)
        .create_new(create)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(slot.join(RECORD))?;
    if content_kind(&file)? {
        return Err(invalid("expected a private home ownership record"));
    }
    Ok(file)
}

fn timestamp() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos()
        .try_into()
        .map_err(io::Error::other)
}

struct Slot {
    path: PathBuf,
    dir: File,
    record: File,
    home_id: [u8; ID_LEN],
    released: Option<u64>,
}

impl Slot {
    fn open(store: &Store, token: &str) -> io::Result<Self> {
        let path = store.path.join(format!("{SLOT_PREFIX}{token}"));
        let dir = dir(&path, READ_ATTRIBUTES | DELETE, 0)?;
        let mut record = record(&path, false)?;
        let mut bytes = [0; HEADER + FOOTER + 1];
        // File::read is allowed to return a short read; read to the bounded
        // end instead of treating a prefix as a complete ownership record.
        let mut end = 0;
        while end < bytes.len() {
            let read = record.read(&mut bytes[end..])?;
            if read == 0 {
                break;
            }
            end += read;
        }
        let slot_id_start = OWNED.len() + TOKEN_LEN;
        let record_id_start = slot_id_start + ID_LEN;
        let home_id_start = record_id_start + ID_LEN;
        if (end != HEADER && end != HEADER + FOOTER)
            || &bytes[..OWNED.len()] != OWNED
            || &bytes[OWNED.len()..slot_id_start] != token.as_bytes()
            || bytes[slot_id_start..record_id_start] != identity(&dir)?
            || bytes[record_id_start..home_id_start] != identity(&record)?
        {
            return Err(invalid("unrecognized private home ownership record"));
        }
        let released = if end == HEADER {
            None
        } else {
            let footer = &bytes[HEADER..end];
            let stamp = u64::from_le_bytes(footer[8..16].try_into().unwrap());
            let inverse = u64::from_le_bytes(footer[16..24].try_into().unwrap());
            if &footer[..8] != RELEASED || stamp != !inverse {
                return Err(invalid("incomplete private home release record"));
            }
            Some(stamp)
        };
        Ok(Self {
            path,
            dir,
            record,
            home_id: bytes[home_id_start..HEADER].try_into().unwrap(),
            released,
        })
    }

    fn seal(&mut self) -> io::Result<()> {
        if self.released.is_some() {
            return Ok(());
        }
        let home = dir(&self.path.join(PAYLOAD), READ_ATTRIBUTES, SHARE_READ_WRITE)?;
        if identity(&home)? != self.home_id {
            return Err(invalid("private home payload was substituted"));
        }
        let stamp = timestamp()?;
        let mut footer = [0; FOOTER];
        footer[..8].copy_from_slice(RELEASED);
        footer[8..16].copy_from_slice(&stamp.to_le_bytes());
        footer[16..].copy_from_slice(&(!stamp).to_le_bytes());
        self.record.seek(SeekFrom::Start(HEADER as u64))?;
        self.record.write_all(&footer)?;
        self.record.sync_all()?;
        self.released = Some(stamp);
        Ok(())
    }

    fn retire(self, deadline: Instant) -> io::Result<()> {
        debug_assert!(self.released.is_some());
        let path = self.path.join(PAYLOAD);
        match Entry::open(&path) {
            Ok(mut home) => {
                if !home.directory || identity(&home.file)? != self.home_id {
                    return Err(invalid("private home payload was substituted"));
                }
                let mut left = MAX_ENTRIES;
                home.preflight(&path, 0, &mut left, deadline)?;
                home.remove(deadline)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Only retire the known record and slot, never unrecognized siblings.
        // An interruption before payload deletion preserves the release record.
        remove_entry(&self.record, false)?;
        drop(self.record);
        remove_entry(&self.dir, true)
    }
}

fn check_budget(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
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
        // No data sharing: a reader that shares delete is still active. The
        // directory is enumerated by this same handle, not a second path open.
        let file = open_path(path, READ_DATA | READ_ATTRIBUTES | DELETE, 0)?;
        let directory = content_kind(&file)?;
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
        left: &mut usize,
        deadline: Instant,
    ) -> io::Result<()> {
        check_budget(deadline)?;
        if depth >= MAX_DEPTH {
            return Err(RetirementLimit::Depth.error());
        }
        if *left == 0 {
            return Err(RetirementLimit::EntryCount.error());
        }
        *left -= 1;
        if self.directory {
            for name in child_names(&self.file, *left, deadline)? {
                let path = path.join(name);
                let mut child = Self::open(&path)?;
                child.preflight(&path, depth + 1, left, deadline)?;
                self.children.push(child);
            }
        }
        Ok(())
    }

    fn remove(self, deadline: Instant) -> io::Result<()> {
        for child in self.children {
            child.remove(deadline)?;
        }
        check_budget(deadline)?;
        remove_entry(&self.file, self.directory)
    }
}

fn child_names(dir: &File, max: usize, deadline: Instant) -> io::Result<Vec<OsString>> {
    // GetFileInformationByHandleEx fills an aligned chain of FILE_FULL_DIR_INFO
    // records. FileName starts at byte 68, and FileNameLength (byte 60) is
    // measured in bytes, with no terminator.
    let mut buffer = [0u64; 1024];
    let mut class = 15; // FileFullDirectoryRestartInfo
    let mut names = Vec::new();
    loop {
        check_budget(deadline)?;
        let len = std::mem::size_of_val(&buffer);
        if unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                class,
                buffer.as_mut_ptr().cast(),
                len as u32,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(18) {
                // ERROR_NO_MORE_FILES
                Ok(names)
            } else {
                Err(error)
            };
        }
        class = 14; // FileFullDirectoryInfo: continue the same enumeration.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), len) };
        let mut offset = 0;
        loop {
            let data = bytes
                .get(offset..)
                .filter(|data| data.len() >= 68)
                .ok_or_else(|| invalid("invalid private home directory enumeration"))?;
            let next = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
            let size = u32::from_le_bytes(data[60..64].try_into().unwrap()) as usize;
            if size == 0
                || size % 2 != 0
                || size > data.len() - 68
                || (next != 0 && (next < 68 + size || next > data.len()))
            {
                return Err(invalid("invalid private home directory entry"));
            }
            let wide: Vec<_> = data[68..68 + size]
                .chunks_exact(2)
                .map(|ch| u16::from_le_bytes([ch[0], ch[1]]))
                .collect();
            if wide != [46] && wide != [46, 46] {
                if wide.iter().any(|&ch| matches!(ch, 0 | 47 | 58 | 92)) {
                    return Err(invalid("ambiguous private home child name"));
                }
                if names.len() >= max {
                    return Err(RetirementLimit::EntryCount.error());
                }
                names.push(OsString::from_wide(&wide));
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
}

fn remove_entry(file: &File, directory: bool) -> io::Result<()> {
    if content_kind(file)? != directory {
        return Err(invalid("private home entry changed kind"));
    }
    // Set the disposition on the checked handle, never on a re-resolved path.
    let readonly = file.metadata()?.permissions().readonly();
    let legacy = 1u8; // FILE_DISPOSITION_INFO.DeleteFile (BOOLEAN)
    let extended = 0x11u32; // FILE_DISPOSITION_FLAG_DELETE | IGNORE_READONLY_ATTRIBUTE
    let (class, bytes, len) = if readonly {
        (21, (&raw const extended).cast(), 4) // FileDispositionInfoEx
    } else {
        (4, &raw const legacy, 1) // FileDispositionInfo
    };
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), class, bytes, len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn sweep(store: &Store) -> io::Result<()> {
    let deadline = Instant::now() + SWEEP_BUDGET;
    let now = timestamp()?;
    let mut deferred = Vec::new();
    for entry in fs::read_dir(&store.path)? {
        if Instant::now() >= deadline {
            break;
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(token) = name
            .to_str()
            .and_then(|name| name.strip_prefix(SLOT_PREFIX))
        else {
            continue;
        };
        if !token_name(token) {
            continue;
        }
        if let Ok(slot) = Slot::open(store, token)
            && let Some(released) = slot.released
            && let Some(age) = now.checked_sub(released)
            && Duration::from_nanos(age) >= RETENTION
        {
            // Keep the release record and report authenticated slots where
            // bounded retirement cannot finish. Busy or unsafe slots remain
            // pending without being mistaken for a structural limit.
            if let Err(error) = slot.retire(deadline)
                && (error.kind() == io::ErrorKind::TimedOut
                    || error.get_ref().is_some_and(|cause| cause.is::<RetirementLimit>()))
            {
                deferred.push(format!("{SLOT_PREFIX}{token}: {error}"));
            }
        }
    }
    if deferred.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "released private homes still pending: {}",
            deferred.join("; ")
        )))
    }
}

fn release_token(arguments: &[OsString]) -> io::Result<String> {
    let token = if let [token] = arguments {
        token.to_str().map(str::to_owned)
    } else {
        // The thin cmd dispatcher passes only fixed arguments. The producer
        // writes its opaque token on stdin and closes it before waiting.
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take((TOKEN_LEN + 2) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        String::from_utf8(bytes).ok()
    };
    token
        .filter(|s| token_name(s))
        .ok_or_else(|| invalid("invalid private home token"))
}

pub(crate) fn command(root: &Path, arguments: &[OsString]) -> io::Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match arguments {
        [action] if action == "create" => {
            let store = Store::open(root, true)?.expect("created private home store");
            let (token, path) = store.create()?;
            let path = path
                .to_str()
                .ok_or_else(|| invalid("non-Unicode private home path"))?;
            writeln!(out, "{token}\t{path}")
        }
        [action, token @ ..] if action == "release" && token.len() <= 1 => {
            let token = release_token(token)?;
            let store =
                Store::open(root, false)?.ok_or_else(|| invalid("private home store absent"))?;
            let mut slot = Slot::open(&store, &token)?;
            slot.seal()?;
            match slot.retire(Instant::now() + INLINE_BUDGET) {
                Ok(()) => writeln!(out, "removed"),
                Err(error) => {
                    eprintln!("KDR: released private home cleanup deferred: {error}");
                    writeln!(out, "pending")
                }
            }
        }
        [action] if action == "sweep" => {
            if let Some(store) = Store::open(root, false)? {
                sweep(&store)?;
            }
            Ok(())
        }
        _ => Err(invalid(
            "usage: --private-home create | release [TOKEN; otherwise stdin] | sweep",
        )),
    }
}
