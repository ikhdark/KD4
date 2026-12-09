//! Sticky Cargo diagnostic pins. A pin is a veto, never evidence of expiry eligibility.
use crate::artifact_retention::check_regular;
use std::{
    ffi::{OsStr, c_void},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    mem::{MaybeUninit, size_of},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, RawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};

const STORE: &str = "cargo-diagnostic-retention-v1";
const PINS: &str = "pins";
const LANES_MARKER: &str = ".codex-cargo-lanes-root";
const LANES_MAGIC: &str = "codex-kd cargo lanes root v1";
const ATTR_REPARSE_POINT: u32 = 0x400;
const SHARE_READ: u32 = 1;
const READ_ATTRIBUTES: u32 = 0x80;
const DELETE: u32 = 0x0001_0000;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const WIN_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_OPEN_IF: u32 = 3;
const FILE_DIRECTORY_FILE: u32 = 0x01;
const FILE_WRITE_THROUGH: u32 = 0x02;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const NT_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJ_DONT_REPARSE: u32 = 0x1000;

#[repr(C)]
struct UnicodeString {
    len: u16,
    capacity: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct ObjectAttributes {
    len: u32,
    root: RawHandle,
    name: *mut UnicodeString,
    flags: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    // NTSTATUS/pointer union followed by ULONG_PTR.
    status: usize,
    information: usize,
}

#[repr(C)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        handle: *mut RawHandle,
        access: u32,
        object: *mut ObjectAttributes,
        status: *mut IoStatusBlock,
        allocation: *const i64,
        attributes: u32,
        share: u32,
        disposition: u32,
        options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(file: RawHandle, path: *mut u16, len: u32, flags: u32) -> u32;
    fn GetFileType(file: RawHandle) -> u32;
    fn GetFileInformationByHandleEx(
        file: RawHandle,
        class: i32,
        info: *mut u8,
        len: u32,
    ) -> i32;
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

// Do not canonicalize through links or let Win32 normalize away dot components,
// trailing spaces/dots, or stream syntax before checking the path. The only
// accepted roots are absolute drive and UNC paths (also in verbatim form).
fn absolute_parts(path: &Path) -> io::Result<(PathBuf, Vec<&OsStr>)> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid("Cargo evidence pin requires an absolute Windows path"));
    };
    let verbatim = match prefix.kind() {
        Prefix::Disk(_) | Prefix::UNC(..) => false,
        Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..) => true,
        _ => return Err(invalid("unsupported Cargo evidence path namespace")),
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid("Cargo evidence pin requires a rooted Windows path"));
    }
    let sep = |unit| unit == u16::from(b'\\') || (!verbatim && unit == u16::from(b'/'));
    let mut tail = path
        .as_os_str()
        .encode_wide()
        .skip(prefix.as_os_str().encode_wide().count());
    if tail.next().is_some_and(|unit| !sep(unit)) {
        return Err(invalid("ambiguous Cargo evidence path root"));
    }
    let tail: Vec<_> = tail.collect();
    if !tail.is_empty() {
        for name in tail.split(|&unit| sep(unit)) {
            if name.is_empty()
                || matches!(name.last(), Some(0x20 | 0x2e))
                || name.iter().any(|&unit| {
                    unit < 0x20 || matches!(unit, 0x22 | 0x2a | 0x2f | 0x3a | 0x3c | 0x3e | 0x3f | 0x7c)
                })
            {
                return Err(invalid("ambiguous Cargo evidence path component"));
            }
        }
    }

    let mut root = prefix.as_os_str().to_os_string();
    root.push("\\");
    let names = parts
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(invalid("nonordinary Cargo evidence path component")),
        })
        .collect::<io::Result<_>>()?;
    Ok((PathBuf::from(root), names))
}

// Each call names a single child relative to an already held directory handle.
// No operation resolves the chain again through an ancestor pathname.
fn open_child(
    dir: &File,
    name: &OsStr,
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
) -> io::Result<File> {
    // Callers pass validated single components or fixed internal names.
    let mut buffer: Vec<_> = name.encode_wide().collect();
    let len = u16::try_from(buffer.len() * size_of::<u16>())
        .map_err(|_| invalid("Cargo evidence path component is too long"))?;
    let mut name = UnicodeString {
        len,
        capacity: len,
        buffer: buffer.as_mut_ptr(),
    };
    let mut object = ObjectAttributes {
        len: size_of::<ObjectAttributes>() as u32,
        root: dir.as_raw_handle(),
        name: &mut name,
        flags: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: null_mut(),
        security_quality_of_service: null_mut(),
    };
    let mut handle = null_mut();
    let mut status = MaybeUninit::uninit();
    // Synchronous open; success returns a new owned handle, not a borrowed
    // handle to the directory. All pointed-to data outlives the call.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &mut object,
            status.as_mut_ptr(),
            null(),
            0,
            share,
            disposition,
            options | FILE_SYNCHRONOUS_IO_NONALERT | NT_OPEN_REPARSE_POINT,
            null(),
            0,
        )
    };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(result) as i32
        }));
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

// Normalized (not opened) name with VOLUME_NAME_NT. Compare spelling and reject
// both case aliases and 8.3 aliases before trusting a managed name or key.
fn require_exact_name(file: &File, name: &OsStr) -> io::Result<()> {
    const VOLUME_NAME_NT: u32 = 2;
    let mut path = vec![0u16; 256];
    loop {
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_NT,
            ) as usize
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < path.len() {
            let leaf = path[..len]
                .rsplit(|&unit| unit == u16::from(b'\\'))
                .next()
                .unwrap_or_default();
            return if leaf.iter().copied().eq(name.encode_wide()) {
                Ok(())
            } else {
                Err(invalid("Cargo evidence path uses an alternate name"))
            };
        }
        if len > 32_768 || len == path.len() {
            return Err(invalid("cannot establish the exact Cargo evidence path name"));
        }
        path.resize(len, 0);
    }
}

fn require_directory(dir: &File) -> io::Result<()> {
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & ATTR_REPARSE_POINT != 0 {
        return Err(invalid("Cargo evidence path is not an ordinary directory"));
    }
    Ok(())
}

fn directory(parent: &File, name: &str, create: bool) -> io::Result<File> {
    let name = OsStr::new(name);
    directory_named(parent, name, create)
}

fn directory_named(parent: &File, name: &OsStr, create: bool) -> io::Result<File> {
    let dir = open_child(
        parent,
        name,
        READ_ATTRIBUTES,
        SHARE_READ,
        if create { FILE_OPEN_IF } else { FILE_OPEN },
        FILE_DIRECTORY_FILE,
    )?;
    require_directory(&dir)?;
    require_exact_name(&dir, name)?;
    Ok(dir)
}

fn regular(file: &File, name: &OsStr) -> io::Result<()> {
    const FILE_TYPE_DISK: u32 = 1;
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK {
        return Err(invalid("Cargo evidence path is not a disk file"));
    }
    check_regular(file)?;
    require_exact_name(file, name)
}

fn read_regular(parent: &File, name: &OsStr) -> io::Result<File> {
    open_regular(parent, name, GENERIC_READ, SHARE_READ)
}

fn open_regular(parent: &File, name: &OsStr, access: u32, share: u32) -> io::Result<File> {
    let file = open_child(parent, name, access, share, FILE_OPEN, FILE_NON_DIRECTORY_FILE)?;
    regular(&file, name)?;
    Ok(file)
}

fn open_marker(pins: &File, name: &OsStr) -> io::Result<File> {
    // Contents do not authorize deletion or even determine pin validity.
    open_regular(pins, name, READ_ATTRIBUTES, SHARE_READ)
}

fn file_id(file: &File) -> io::Result<FileId> {
    const FILE_ID_INFO_CLASS: i32 = 18;
    let mut identity = MaybeUninit::<FileId>::uninit();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FILE_ID_INFO_CLASS,
            identity.as_mut_ptr().cast(),
            size_of::<FileId>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { identity.assume_init() })
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// Same producer spelling and collision suffix as the diagnostic census.
fn managed_lane(name: &str) -> bool {
    let Some((base, source)) = name.rsplit_once("-ws-") else {
        return false;
    };
    !base.is_empty()
        && base.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        && source.split_once('-').map_or_else(
            || lower_hex(source, 64),
            |(key, suffix)| {
                lower_hex(key, 64)
                    && suffix
                        .parse::<u8>()
                        .is_ok_and(|n| (2..=65).contains(&n) && suffix == n.to_string())
            },
        )
}

fn hold_lanes_marker(lanes: &File) -> io::Result<File> {
    let marker = read_regular(lanes, OsStr::new(LANES_MARKER))?;
    let mut magic = String::new();
    (&marker).take(128).read_to_string(&mut magic)?;
    if magic.len() == 128 || magic.trim_end() != LANES_MAGIC {
        return Err(invalid("unrecognized managed Cargo lanes root"));
    }
    Ok(marker)
}

struct ManagedPath<'a> {
    root: PathBuf,
    checkout_names: Vec<&'a OsStr>,
    kind: &'static str,
    category: &'static str,
    container: &'static str,
    lane: Option<&'a str>,
    name: &'a str,
    token: &'a str,
}

impl ManagedPath<'_> {
    fn marker_name(&self) -> String {
        format!("{}-{}.pin", self.kind, self.token)
    }

    fn relative_path(&self) -> String {
        let Self { category, container, lane, name, .. } = self;
        match lane {
            Some(lane) => format!(".local/builds/{category}/{container}/{lane}/{name}"),
            None => format!(".local/builds/{category}/{container}/{name}"),
        }
    }
}

fn managed_path<'a>(checkout: &'a Path, evidence: &'a Path) -> io::Result<ManagedPath<'a>> {
    let (root, checkout_names) = absolute_parts(checkout)?;
    let (evidence_root, evidence_names) = absolute_parts(evidence)?;
    let relative = evidence_names
        .strip_prefix(checkout_names.as_slice())
        .filter(|_| root == evidence_root)
        .ok_or_else(|| invalid("Cargo evidence path is outside the canonical checkout"))?;
    let relative: Vec<_> = relative
        .iter()
        .map(|name| name.to_str().ok_or_else(|| invalid("non-Unicode managed Cargo pathname")))
        .collect::<io::Result<_>>()?;
    let (kind, category, container, lane, name, stem, extension) = match relative.as_slice() {
        [".local", "builds", "resources", "receipts", name] => {
            ("resource", "resources", "receipts", None, *name, "", ".json")
        }
        [".local", "builds", "targets", "lanes", lane, name] if managed_lane(lane) => (
            "message",
            "targets",
            "lanes",
            Some(*lane),
            *name,
            ".cargo-messages-",
            ".jsonl",
        ),
        _ => return Err(invalid("path is not canonical managed Cargo evidence")),
    };
    let token = name
        .strip_prefix(stem)
        .and_then(|name| name.strip_suffix(extension))
        .filter(|token| lower_hex(token, 32))
        .ok_or_else(|| invalid("path lacks a canonical Cargo evidence token"))?;
    Ok(ManagedPath { root, checkout_names, kind, category, container, lane, name, token })
}

fn with_evidence<T>(
    path: &ManagedPath<'_>,
    access: u32,
    share: u32,
    work: impl FnOnce(&File, &mut File) -> io::Result<T>,
) -> io::Result<T> {
    let volume = OpenOptions::new()
        .access_mode(READ_ATTRIBUTES)
        .share_mode(SHARE_READ)
        .custom_flags(BACKUP_SEMANTICS | WIN_OPEN_REPARSE_POINT)
        .open(&path.root)?;
    require_directory(&volume)?;
    let mut checkout_handles = vec![volume];
    for name in &path.checkout_names {
        checkout_handles.push(directory_named(checkout_handles.last().unwrap(), name, false)?);
    }
    let checkout = checkout_handles.last().unwrap();
    let local = directory(checkout, ".local", false)?;
    let builds = directory(&local, "builds", false)?;
    let category = directory(&builds, path.category, false)?;
    let container = directory(&category, path.container, false)?;
    let _lanes_marker = path.lane.map(|_| hold_lanes_marker(&container)).transpose()?;
    let lane = path.lane.map(|name| directory(&container, name, false)).transpose()?;
    let mut evidence = open_regular(lane.as_ref().unwrap_or(&container), OsStr::new(path.name), access, share)?;
    work(&builds, &mut evidence)
}

/// Pin one exact canonical managed pathname. Callers supply absolute paths,
/// without filesystem canonicalization that could hide a reparse component.
pub fn pin(checkout: &Path, evidence: &Path) -> io::Result<()> {
    let path = managed_path(checkout, evidence)?;
    // This READ handle denies WRITE/DELETE sharing until after publication.
    with_evidence(&path, GENERIC_READ, SHARE_READ, |builds, evidence| {
        publish(builds, &path, file_id(evidence)?)
    })
}

/// Hold DELETE+READ with no sharing before consulting pins and through a synchronous
/// callback. Pin creation cannot race with this check for the same evidence.
/// A callback must establish expiry eligibility independently and, if authorized,
/// act on this exact handle, never reopen the candidate by pathname. A present
/// ordinary marker yields None; malformed or inaccessible storage is an error.
pub(super) fn with_unpinned_for_expiry<T>(
    checkout: &Path,
    evidence: &Path,
    settle: impl FnOnce(&mut File) -> io::Result<T>,
) -> io::Result<Option<T>> {
    let path = managed_path(checkout, evidence)?;
    with_evidence(&path, GENERIC_READ | DELETE, 0, |builds, evidence| {
        // Keep existing store directories anchored through the callback as well.
        let store = if_present(directory(builds, STORE, false))?;
        let pins = store.as_ref()
            .map(|store| if_present(directory(store, PINS, false)))
            .transpose()?.flatten();
        let key = path.marker_name();
        if let Some(pins) = &pins {
            let marker = if_present(open_marker(pins, OsStr::new(&key)))?;
            if marker.is_some() {
                return Ok(None);
            }
        }
        settle(evidence).map(Some)
    })
}

fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        // Each open names one child of a held parent. A missing child is
        // absence; a missing path, invalid type, or any other failure is not.
        Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => Ok(None),
        Err(err) => Err(err),
    }
}

fn publish(builds: &File, path: &ManagedPath<'_>, identity: FileId) -> io::Result<()> {
    let store = directory(builds, STORE, true)?;
    let pins = directory(&store, PINS, true)?;
    let key = path.marker_name();
    let name = OsStr::new(&key);
    match open_child(
        &pins,
        name,
        GENERIC_READ | GENERIC_WRITE,
        SHARE_READ,
        FILE_CREATE,
        FILE_NON_DIRECTORY_FILE | FILE_WRITE_THROUGH,
    ) {
        Ok(mut marker) => {
            regular(&marker, name)?;
            let kind = path.kind;
            let token = path.token;
            let path = path.relative_path();
            let FileId { volume, id } = identity;
            let id = u128::from_be_bytes(id);
            let record =
                format!("codex-kd cargo diagnostic pin v1\nkind={kind}\ntoken={token}\npath={path}\nvolume={volume:016x}\nfile={id:032x}\n");
            marker.write_all(record.as_bytes())?;
            marker.sync_all()
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            // Existence of an exact ordinary marker is the veto, even if a
            // crash interrupted its contents, or the token collides across
            // lanes. Never overwrite. An active creator can yield a sharing
            // violation instead; do not reinterpret that as absence.
            open_marker(&pins, name)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}
