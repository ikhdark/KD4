//! Prospective expiry of settled managed Cargo evidence. Historical files,
//! unsupported roots, and anything with uncertain custody are left alone.
use crate::{artifact_retention, cargo_diagnostic_pins, checksum::Sha256, resources::Fields};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{fs::{MetadataExt, OpenOptionsExt}, io::{AsRawHandle, RawHandle}},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REPARSE: u32 = 0x400;
const NO_FOLLOW: u32 = 0x0020_0000;
const DIRECTORY_MODE: u32 = 0x0200_0000;
const SHARE_READ_WRITE: u32 = 3;
const MIN_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const RECEIPT_LIMIT: u64 = 4 * 1024 * 1024;
const INPUT_LIMIT: u64 = 4 * 1024 * 1024;
const MAX_CASE_PINS: usize = 128;
const MAX_ENTRIES: usize = 16384;
const SCAN_BUDGET: Duration = Duration::from_secs(5);
const WRITER_GUARD: &str = ".local/audit-state/locks/cargo-evidence-retention.lock";

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetFileInformationByHandle(file: RawHandle, class: u32, info: *const u8, size: u32) -> i32;
}

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

fn local(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    matches!(parts.next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && parts.next() == Some(Component::RootDir)
        && parts.all(|part| matches!(part, Component::Normal(name)
            if name.to_str().is_some_and(|name| {
                !name.ends_with(['.', ' '])
                    && !name.chars().any(|ch| ch == ':' || ch.is_control())
            })))
}

// Keep locations fixed through the handle use. Missing and redirected
// directory chains have different meanings and cannot share a fallback.
fn pin_dirs(path: &Path) -> io::Result<Option<Vec<File>>> {
    if !local(path) {
        return Err(invalid("Cargo diagnostic custody requires a local drive path"));
    }
    let mut pins = Vec::new();
    let paths: Vec<_> = path.ancestors().filter(|p| p.has_root()).collect();
    for directory in paths.into_iter().rev() {
        let file = match OpenOptions::new()
            .access_mode(0x80)
            .share_mode(SHARE_READ_WRITE)
            .custom_flags(DIRECTORY_MODE | NO_FOLLOW)
            .open(directory)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_dir() || metadata.file_attributes() & REPARSE != 0 {
            return Err(invalid("indirect Cargo diagnostic custody directory"));
        }
        pins.push(file);
    }
    Ok(Some(pins))
}

const CASE_RECORDS: [&str; 2] = ["current-findings.txt", "audit-tracker.md"];

type References = (BTreeSet<String>, BTreeSet<String>);

/// Lowercase case record text, or None when it cannot be classified:
/// oversized, NUL-bearing (UTF-16 or binary), or not an ordinary file.
fn case_record_text(file: &mut File) -> io::Result<Option<String>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & REPARSE != 0 || metadata.len() > INPUT_LIMIT {
        return Ok(None);
    }
    let mut data = Vec::new();
    (&mut *file).take(INPUT_LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > INPUT_LIMIT || data.contains(&0) {
        return Ok(None);
    }
    // Locators are ASCII, so replacement characters cannot hide one.
    Ok(Some(String::from_utf8_lossy(&data).to_ascii_lowercase()))
}

/// Exhaustive point-in-time classification of open-case references, taken
/// under the case publication guard. Any directory below an active-case
/// parent may hold cases and any directory below that may be a case; files
/// there are not cases. As with pin admission, case records name evidence.
/// None means the population could not be fully classified.
fn open_case_references(root: &Path, deadline: Instant) -> io::Result<Option<References>> {
    let mut receipts = BTreeSet::new();
    let mut spools = BTreeSet::new();
    let mut left = MAX_ENTRIES;
    for parent in [root.join("open-cases"), root.join("audits/active-cases")] {
        let Some(_parents) = pin_dirs(&parent)? else { continue };
        for section in fs::read_dir(&parent)? {
            let section = section?;
            if section.file_type()?.is_file() {
                continue;
            }
            let Some(_section) = pin_dirs(&section.path())? else {
                return Err(invalid("active case section changed during retirement admission"));
            };
            for case in fs::read_dir(section.path())? {
                if left == 0 || Instant::now() >= deadline {
                    return Ok(None);
                }
                left -= 1;
                let case = case?;
                if case.file_type()?.is_file() {
                    continue;
                }
                let Some(_case) = pin_dirs(&case.path())? else { return Ok(None) };
                for record in CASE_RECORDS {
                    let mut file = match OpenOptions::new()
                        .read(true).share_mode(SHARE_READ_WRITE).custom_flags(NO_FOLLOW)
                        .open(case.path().join(record))
                    {
                        Ok(file) => file,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    };
                    let Some(text) = case_record_text(&mut file)? else { return Ok(None) };
                    let (mut found_receipts, mut found_spools) = (BTreeSet::new(), BTreeSet::new());
                    if case_references(&text, &mut found_receipts, &mut found_spools, MAX_ENTRIES).is_err() {
                        return Ok(None);
                    }
                    receipts.extend(found_receipts.into_iter().map(str::to_owned));
                    spools.extend(found_spools.into_iter().map(str::to_owned));
                    if receipts.len() + spools.len() > MAX_ENTRIES {
                        return Ok(None);
                    }
                }
            }
        }
    }
    Ok(Some((receipts, spools)))
}

fn mark_delete(file: &File) -> io::Result<()> {
    // Use the checked handle under no sharing, never a pathname. Read-only
    // attributes are a refusal; this does not change ownership or permissions.
    let delete = 1u8;
    if unsafe { SetFileInformationByHandle(file.as_raw_handle(), 4, &raw const delete, 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn small_text(file: &mut File, limit: u64) -> io::Result<Option<String>> {
    if file.metadata()?.len() > limit {
        return Ok(None);
    }
    let mut data = Vec::new();
    (&mut *file).take(limit + 1).read_to_end(&mut data)?;
    if (data.len() as u64) > limit {
        return Ok(None);
    }
    Ok(String::from_utf8(data).ok())
}

fn terminal_unpinned_age(fields: &Fields<'_>, now: Duration) -> bool {
    (|| -> io::Result<bool> {
        if fields.raw("version")? != "1" || fields.raw("caseBound")? != "false" {
            return Ok(false);
        }
        let Ok(completed) = fields.raw("completedUnixSeconds")?.parse() else { return Ok(false) };
        Ok(completed != 0
            && now.checked_sub(Duration::from_secs(completed)).is_some_and(|age| age >= MIN_AGE))
    })()
    .unwrap_or(false)
}

fn receipt_is_aged(file: &mut File, now: Duration) -> io::Result<bool> {
    let Some(raw) = small_text(file, RECEIPT_LIMIT)? else { return Ok(false) };
    let Ok(document) = Fields::parse(&raw) else { return Ok(false) };
    let Ok(eligibility) = document.raw("diagnosticRetention").and_then(Fields::parse) else {
        // Pre-policy resource rows do not grant authority to delete.
        return Ok(false);
    };
    Ok(terminal_unpinned_age(&eligibility, now)
        && document.raw("receiptStatus").ok() == Some("\"published\"")
        && document.raw("finalizationStatus").ok() == Some("\"complete\"")
        && !document.raw("releaseDeferred").is_ok_and(|value| value != "false")
        && document.raw("cargoExitCode").ok().and_then(|raw| raw.parse::<i64>().ok()).is_some())
}

fn spool_is_aged(evidence: &Path, file: &mut File, now: Duration, limit: Instant) -> io::Result<bool> {
    let Some(name) = evidence.file_name().and_then(|name| name.to_str()) else { return Ok(false) };
    match fs::symlink_metadata(evidence.with_file_name(".lane-cleanup-unconfirmed")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Ok(_) => return Ok(false),
        Err(error) => return Err(error),
    }
    let sidecar = evidence.with_file_name(format!("{name}.retention.json"));
    let mut sidecar = match OpenOptions::new()
        .read(true).share_mode(1).custom_flags(NO_FOLLOW).open(sidecar)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    artifact_retention::check_regular(&sidecar)?;
    let Some(raw) = small_text(&mut sidecar, 4096)? else { return Ok(false) };
    let Ok(document) = Fields::parse(&raw) else { return Ok(false) };
    if !terminal_unpinned_age(&document, now) {
        return Ok(false);
    }
    let Some(bytes) = document.raw("fileBytes").ok().and_then(|raw| raw.parse::<u64>().ok()) else {
        return Ok(false);
    };
    if file.metadata()?.len() != bytes {
        return Ok(false);
    }
    let expected = document.raw("fileSha256")?;
    if expected.len() != 66 || !expected.starts_with('"') || !expected.ends_with('"') {
        return Ok(false);
    }
    let mut digest = Sha256::new()?;
    let mut chunk = [0; 64 * 1024];
    file.seek(SeekFrom::Start(0))?;
    loop {
        if Instant::now() >= limit {
            return Ok(false);
        }
        let amount = file.read(&mut chunk)?;
        if amount == 0 {
            break;
        }
        digest.update(&chunk[..amount])?;
    }
    Ok(&expected[1..65] == crate::hex(digest.finish()?))
}

fn valid_token(input: &str) -> bool {
    input.len() == 32
        && input.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn token_in_name(name: &str, spool: bool) -> Option<&str> {
    if spool {
        name.strip_prefix(".cargo-messages-")?.strip_suffix(".jsonl").filter(|id| valid_token(id))
    } else {
        name.strip_suffix(".json").filter(|id| valid_token(id))
    }
}

fn visit_diagnostics(
    checkout: &Path,
    deadline: Instant,
    mut visit: impl FnMut(&Path, bool) -> io::Result<()>,
) -> io::Result<bool> {
    let mut left = MAX_ENTRIES;
    let mut check = || {
        if left == 0 || Instant::now() >= deadline {
            return false;
        }
        left -= 1;
        true
    };
    let builds = checkout.join(".local/builds");
    let receipts = builds.join("resources/receipts");
    if let Some(_pins) = pin_dirs(&receipts)? {
        for entry in fs::read_dir(&receipts)? {
            if !check() { return Ok(false) }
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(|name| token_in_name(name, false).is_some()) {
                visit(&entry.path(), false)?;
            }
        }
    }
    let lanes = builds.join("targets/lanes");
    if let Some(_pins) = pin_dirs(&lanes)? {
        for entry in fs::read_dir(&lanes)? {
            if !check() { return Ok(false) }
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(artifact_retention::managed_lane_name) {
                continue;
            }
            let Some(_lane) = pin_dirs(&entry.path())? else { continue };
            for spool in fs::read_dir(entry.path())? {
                if !check() { return Ok(false) }
                let spool = spool?;
                if spool.file_name().to_str().is_some_and(|name| token_in_name(name, true).is_some()) {
                    visit(&spool.path(), true)?;
                }
            }
        }
    }
    Ok(true)
}

/// Canonical receipt and spool IDs named by lowercase case text.
fn case_references<'a>(
    content: &'a str,
    receipts: &mut BTreeSet<&'a str>,
    spools: &mut BTreeSet<&'a str>,
    limit: usize,
) -> io::Result<()> {
    for (offset, _) in content.match_indices(".json") {
        let Some(start) = offset.checked_sub(32) else { continue };
        let Some(id) = content.get(start..offset).filter(|id| valid_token(id)) else { continue };
        let prefix = &content[..start];
        let suffix = &content[offset..];
        if suffix.starts_with(".jsonl") && prefix.ends_with(".cargo-messages-") {
            spools.insert(id);
        } else if !suffix.starts_with(".jsonl") && prefix.trim_end_matches(['/', '\\']).ends_with("receipts") {
            receipts.insert(id);
        }
        if receipts.len() + spools.len() > limit {
            return Err(invalid("too many distinct Cargo evidence locators in case input"));
        }
    }
    Ok(())
}

/// Input is the exact UTF-8 case definition already admitted by its owner.
/// Preserve any matching canonical artifact IDs. Ambiguous IDs conservatively
/// protect every same-kind match and never authorize deleting anything.
pub fn pin_case_references(checkout: &Path) -> io::Result<()> {
    let mut bytes = Vec::new();
    io::stdin().lock().take(INPUT_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > INPUT_LIMIT {
        return Err(invalid("case evidence pin admission exceeds the input bound"));
    }
    let content = std::str::from_utf8(&bytes)
        .map_err(|_| invalid("case evidence input is not UTF-8"))?
        .to_ascii_lowercase();
    let mut receipts = BTreeSet::new();
    let mut spools = BTreeSet::new();
    case_references(&content, &mut receipts, &mut spools, MAX_CASE_PINS)?;
    if receipts.is_empty() && spools.is_empty() {
        return Ok(());
    }

    let complete = visit_diagnostics(checkout, Instant::now() + SCAN_BUDGET, |path, spool| {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if token_in_name(name, spool).is_some_and(|id| {
            if spool { spools.contains(id) } else { receipts.contains(id) }
        }) {
            cargo_diagnostic_pins::pin(checkout, path)?;
        }
        Ok(())
    })?;
    if !complete {
        return Err(invalid("case evidence pin admission did not finish its managed storage scan"));
    }
    Ok(())
}

/// Called by owner maintenance, never the read-only disk command. While
/// holding the case publication guard, classify every open case's record
/// references and keep that evidence; an unclassifiable population defers.
/// Record edits that land during the guarded sweep are not observed; pin
/// admission at open and reopen remains the durable veto.
pub fn expire(checkout: &Path) -> io::Result<()> {
    let guard_path = checkout.join(WRITER_GUARD);
    let Some(mut _parents) = pin_dirs(checkout)? else {
        return Err(invalid("missing KDR checkout for Cargo diagnostic expiry"));
    };
    let mut directory = checkout.to_path_buf();
    for piece in [".local", "audit-state", "locks"] {
        directory.push(piece);
        match fs::create_dir(&directory) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error),
        }
        let Some(mut pins) = pin_dirs(&directory)? else {
            return Err(invalid("case-custody directory disappeared during initialization"));
        };
        _parents.append(&mut pins);
    }
    let _guard = match OpenOptions::new()
        .read(true).write(true).create(true).share_mode(0).custom_flags(NO_FOLLOW).open(&guard_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(32) => {
            eprintln!("Cargo diagnostic expiry deferred: case-custody guard is absent or in use");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    artifact_retention::check_regular(&_guard)?;
    // One budget covers classification and the sweep; case writers wait
    // only briefly for this guard.
    let deadline = Instant::now() + SCAN_BUDGET;
    let Some((receipts, spools)) = open_case_references(checkout, deadline)? else {
        eprintln!("Cargo diagnostic expiry deferred: open case references are not fully classified");
        return Ok(());
    };
    let observed = SystemTime::now();
    let now = observed.duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    let mut expired = 0usize;
    let mut referenced = 0usize;
    let mut deferred = 0usize;
    let complete = visit_diagnostics(checkout, deadline, |path, spool| {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        if token_in_name(name, spool).is_some_and(|id| {
            if spool { spools.contains(id) } else { receipts.contains(id) }
        }) {
            referenced += 1;
            return Ok(());
        }
        let result = cargo_diagnostic_pins::with_unpinned_for_expiry(checkout, path, |file| {
            if !observed.duration_since(file.metadata()?.modified()?)
                .is_ok_and(|age| age >= MIN_AGE)
            {
                return Ok(false);
            }
            let aged = if spool {
                spool_is_aged(path, file, now, deadline)?
            } else {
                receipt_is_aged(file, now)?
            };
            if aged {
                mark_delete(file)?;
            }
            Ok(aged)
        });
        match result {
            Ok(Some(true)) => expired += 1,
            Ok(_) => (),
            Err(_) => deferred += 1,
        }
        Ok(())
    })?;
    writeln!(io::stderr().lock(), "Cargo diagnostic expiry: {expired} expired; {referenced} referenced by open cases; {deferred} unavailable; scan_complete={complete}")?;
    Ok(())
}
