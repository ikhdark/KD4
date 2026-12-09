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

const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const READ_ATTRIBUTES: u32 = 0x80;
const RESOURCE_RECEIPT_OVERRIDE: &str = "CODEX_CARGO_BUILD_RESOURCE_ROOT";
const LANES_ROOT_OVERRIDE: &str = "CODEX_CARGO_LANES_ROOT";
const FALLBACK_LANES_ROOT_OVERRIDE: &str = "KDR_CARGO_FALLBACK_LANES_ROOT";

struct DiagnosticInventory {
    listed_root: bool,
    files: u64,
    bytes: u128,
    issues: usize,
    examples: Vec<String>,
}

impl DiagnosticInventory {
    fn new() -> Self {
        Self {
            listed_root: false,
            files: 0,
            bytes: 0,
            issues: 0,
            examples: Vec::new(),
        }
    }

    fn issue(&mut self, path: &Path, error: &io::Error) {
        self.issues += 1;
        if self.examples.len() < 8 {
            self.examples.push(format!(
                r#"{{"path":{},"error":{}}}"#,
                crate::resources::json_string(&path.to_string_lossy()),
                crate::resources::json_string(&error.to_string())
            ));
        }
    }

    fn list(&mut self, dir: &Path, root: bool, mut visit: impl FnMut(&mut Self, fs::DirEntry)) {
        match fs::read_dir(dir) {
            Ok(entries) => {
                self.listed_root |= root;
                for entry in entries {
                    match entry {
                        Ok(entry) => visit(self, entry),
                        Err(error) => self.issue(dir, &error),
                    }
                }
            }
            Err(error) => self.issue(dir, &error),
        }
    }

    fn file(&mut self, path: &Path) {
        match open_selection_record(path).and_then(|file| file.metadata()) {
            Ok(info) => {
                self.files += 1;
                self.bytes += u128::from(info.len());
            }
            Err(error) => self.issue(path, &error),
        }
    }

    fn report(&self, out: &mut impl Write, root: &Path, scope: &str) -> io::Result<()> {
        let complete = self.listed_root && self.issues == 0;
        let status = if complete {
            "complete"
        } else if self.listed_root {
            "partial"
        } else {
            "unobserved"
        };
        let totals = if complete {
            format!(r#""fileCount":{},"logicalBytes":{}"#, self.files, self.bytes)
        } else {
            r#""fileCount":null,"logicalBytes":null"#.to_owned()
        };
        let observed = if !complete && self.files != 0 {
            format!(
                r#","observedFileCount":{},"observedLogicalBytes":{}"#,
                self.files, self.bytes
            )
        } else {
            String::new()
        };
        write!(
            out,
            r#"{{"root":{},"scope":{},"status":"{status}",{totals}{observed},"issueCount":{},"issueExamples":[{}]}}"#,
            crate::resources::json_string(&root.to_string_lossy()),
            crate::resources::json_string(scope),
            self.issues,
            self.examples.join(","),
        )
    }
}

// Keep each verified component open without FILE_SHARE_DELETE while using the
// pathname below it. Opening with OPEN_REPARSE_POINT checks the component
// itself; a junction must not authorize a scan of its destination.
fn open_diagnostic_dir(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .access_mode(READ_ATTRIBUTES)
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_dir() || info.file_attributes() & REPARSE != 0 {
        return Err(io::Error::other("not a direct directory"));
    }
    Ok(file)
}

fn open_diagnostic_root(path: &Path, inventory: &mut DiagnosticInventory) -> Option<Vec<File>> {
    use std::path::{Component, Prefix};

    let supported = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(),
                Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    );
    if !path.is_absolute()
        || !supported
        || path.components().any(|c| {
            matches!(c, Component::ParentDir)
                || matches!(c, Component::Normal(name) if name.to_str().is_none_or(|s| {
                    s.ends_with(['.', ' ']) || s.contains([':', '/', '\\'])
                }))
        })
    {
        inventory.issue(path, &io::Error::other("not an unambiguous absolute path"));
        return None;
    }

    let ancestors: Vec<_> = path.ancestors().take_while(|p| p.has_root()).collect();
    let mut held = Vec::with_capacity(ancestors.len());
    for part in ancestors.into_iter().rev() {
        match open_diagnostic_dir(part) {
            Ok(dir) => held.push(dir),
            Err(error) => {
                inventory.issue(part, &error);
                return None;
            }
        }
    }
    Some(held)
}

fn diagnostic_token(name: &str, prefix: &str, suffix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(suffix))
        .is_some_and(|token| {
            token.len() == 32
                && token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

fn cargo_resource_inventory(root: &Path) -> DiagnosticInventory {
    let mut inventory = DiagnosticInventory::new();
    if let Some(_held) = open_diagnostic_root(root, &mut inventory) {
        inventory.list(root, true, |inventory, entry| {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| diagnostic_token(name, "", ".json"))
            {
                inventory.file(&entry.path());
            }
        });
    }
    inventory
}

fn cargo_message_inventory(root: &Path) -> DiagnosticInventory {
    let mut inventory = DiagnosticInventory::new();
    if let Some(_held) = open_diagnostic_root(root, &mut inventory) {
        let marker = root.join(LANES_MARKER);
        let validated = (|| {
            let file = open_selection_record(&marker)?;
            let mut magic = String::new();
            file.take(128).read_to_string(&mut magic)?;
            if magic.len() == 128 || magic.trim_end() != LANES_MAGIC {
                return Err(io::Error::other("unrecognized managed Cargo lanes root"));
            }
            Ok(())
        })();
        if let Err(error) = validated {
            inventory.issue(&marker, &error);
            return inventory;
        }
        inventory.list(root, true, |inventory, lane| {
            if !lane.file_name().to_str().is_some_and(managed_lane_name) {
                return;
            }
            let path = lane.path();
            let _held_lane = match open_diagnostic_dir(&path) {
                Ok(dir) => dir,
                Err(error) => {
                    inventory.issue(&path, &error);
                    return;
                }
            };
            inventory.list(&path, false, |inventory, entry| {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| diagnostic_token(name, ".cargo-messages-", ".jsonl"))
                {
                    inventory.file(&entry.path());
                }
            });
        });
    }
    inventory
}

/// Observe canonical KDR storage only. Names identify the census population,
/// not whether a build completed, a log is retained, or a record is unpinned.
/// This is a live walk, not an atomic snapshot or input to deletion.
#[allow(dead_code)] // called by the stage-zero diagnostics entrypoint
pub fn report_cargo_diagnostic_storage(checkout: &Path) -> io::Result<()> {
    let root = crate::resources::canonical_main_root(checkout)
        .join(".local")
        .join("builds");
    let receipts = root.join("resources").join("receipts");
    let lanes = root.join("targets").join("lanes");
    let resource_inventory = cargo_resource_inventory(&receipts);
    let message_inventory = cargo_message_inventory(&lanes);
    let overrides: Vec<_> = [
        RESOURCE_RECEIPT_OVERRIDE,
        LANES_ROOT_OVERRIDE,
        FALLBACK_LANES_ROOT_OVERRIDE,
    ]
    .into_iter()
    .filter(|&name| {
        std::env::var_os(name).is_some_and(|value| {
            name == RESOURCE_RECEIPT_OVERRIDE || !value.to_string_lossy().trim().is_empty()
        })
    })
    .map(crate::resources::json_string)
    .collect();

    let mut out = io::stdout().lock();
    write!(out, r#"{{"schemaVersion":1,"resourceReceipts":"#)?;
    resource_inventory.report(
        &mut out,
        &receipts,
        "<32 lowercase hex>.json directly in receipts",
    )?;
    write!(out, r#","cargoMessageSpools":"#)?;
    message_inventory.report(
        &mut out,
        &lanes,
        ".cargo-messages-<32 lowercase hex>.jsonl directly in managed source-qualified lanes",
    )?;
    writeln!(
        out,
        r#","configuredOverridesNotScanned":[{}],"outsideScope":"legacy pools, alternate roots, and per-command paths are unobserved","basis":"live logical file sizes; no completion, pin, or deletion eligibility inferred"}}"#,
        overrides.join(",")
    )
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

pub(super) fn managed_lane_name(name: &str) -> bool {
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
