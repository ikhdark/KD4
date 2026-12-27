//! Bounds how long and how much observation journals of ended processes are kept.
//!
//! The unit is one process: its segments name each other and a rollout names the
//! process, so either all of its files stay or none do. A rollout's link is a
//! locator and never promised retention, but anything written in the last day
//! stays whatever its size. A journal that is open anywhere stays too.

use std::collections::HashMap;
use std::fs::File;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use serde_json::Value;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Recorded homes write two gigabytes a day and up to seven on a busy one.
const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024 * 1024;
/// 2026-12-28 00:00 UTC. Journals from before the rule existed are neither counted
/// nor removed: that is the user's decision. A copied home gives them a new creation
/// time but keeps the time of their last write.
const FIRST_GOVERNED_UNIX_SECS: u64 = 1_798_416_000;
const PREFIX: &str = "runtime-";
const CLOCK_ID_LEN: usize = 36;
/// A first row is a few hundred bytes. Never read a whole foreign file.
const FIRST_ROW_BYTES: u64 = super::row_encoding::MAX_ROW_BYTES as u64 + 1;

/// Every file name one process can create, by lane.
const SUFFIXES: [&str; 6] = [
    super::LANE_SUFFIXES[0],
    super::LANE_SUFFIXES[1],
    super::LANE_SUFFIXES[2],
    super::LANE_SUFFIXES[3],
    super::RUNTIME_ASYNC_SUFFIX,
    super::TERMINAL_SUFFIX,
];

struct Journals {
    files: Vec<PathBuf>,
    bytes: u64,
    last_write: Option<SystemTime>,
    governed: bool,
}

/// Runs beside startup. One directory listing decides; files are only opened
/// when a bound is exceeded.
pub(super) fn start(directory: PathBuf, own_clock_id: &'static str) {
    let _ = std::thread::Builder::new()
        .name("observation-retention".into())
        .spawn(move || enforce(&directory, own_clock_id, SystemTime::now()));
}

fn enforce(directory: &Path, own_clock_id: &str, now: SystemTime) {
    let mut processes = processes_in(directory);
    processes.retain(|_, journals| journals.governed);
    let mut total = processes.values().map(|journals| journals.bytes).sum::<u64>();
    processes.retain(|(_, clock_id), journals| {
        clock_id != own_clock_id && age(journals, now).is_some_and(|age| age > DAY)
    });
    let mut oldest_first = processes.into_iter().collect::<Vec<_>>();
    oldest_first.sort_by_key(|(_, journals)| journals.last_write);
    for ((pid, clock_id), journals) in oldest_first {
        let expired = age(&journals, now).is_some_and(|age| age > MAX_AGE);
        if !expired && total <= MAX_TOTAL_BYTES {
            // Everything after this one is newer.
            break;
        }
        if remove(&journals.files, pid, &clock_id) {
            total = total.saturating_sub(journals.bytes);
        }
    }
}

/// `None` when a file has no usable time, which is no evidence of age.
fn age(journals: &Journals, now: SystemTime) -> Option<Duration> {
    now.duration_since(journals.last_write?).ok()
}

fn processes_in(directory: &Path) -> HashMap<(u32, String), Journals> {
    let first_governed = SystemTime::UNIX_EPOCH + Duration::from_secs(FIRST_GOVERNED_UNIX_SECS);
    let mut processes = HashMap::<(u32, String), Journals>::new();
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some((pid, clock_id)) = name.to_str().and_then(writer) else {
            continue;
        };
        let Some(metadata) = entry.metadata().ok().filter(std::fs::Metadata::is_file) else {
            continue;
        };
        let journals = processes.entry((pid, clock_id.to_owned())).or_insert_with(|| Journals {
            files: Vec::new(),
            bytes: 0,
            last_write: None,
            governed: true,
        });
        journals.files.push(entry.path());
        journals.bytes += metadata.len();
        journals.last_write = journals.last_write.max(metadata.modified().ok());
        journals.governed &= [metadata.created(), metadata.modified()]
            .into_iter()
            .all(|time| time.is_ok_and(|time| time >= first_governed));
    }
    processes
}

/// The process that writes a file of this exact name, or `None` for any other file.
fn writer(name: &str) -> Option<(u32, &str)> {
    let (pid, rest) = name.strip_prefix(PREFIX)?.strip_suffix(".jsonl")?.split_once('-')?;
    let (clock_id, lane) = rest.split_at_checked(CLOCK_ID_LEN)?;
    uuid::Uuid::try_parse(clock_id).ok()?;
    let lane = match lane.split_once("-part") {
        Some((lane, segment)) if segment.len() == 6 && segment.bytes().all(|byte| byte.is_ascii_digit()) => lane,
        Some(_) => return None,
        None => lane,
    };
    SUFFIXES.contains(&lane).then_some(())?;
    Some((pid.parse().ok()?, clock_id))
}

/// Removes all files of one process or none of them.
fn remove(files: &[PathBuf], pid: u32, clock_id: &str) -> bool {
    // A lane holds its last segment open until the process ends, so one refused
    // file means the process still runs or someone is reading the journal.
    let Some(open) = files.iter().map(|file| open_unshared(file)).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let named = open.iter().map(|file| names_writer(file, pid, clock_id)).collect::<Option<Vec<_>>>();
    if !named.is_some_and(|named| named.contains(&true)) {
        return false;
    }
    let mut removed = true;
    for file in files {
        removed &= std::fs::remove_file(file).is_ok();
    }
    removed
}

/// Fails while any other handle can read or write the file. Holding the result
/// keeps new readers out, and still lets this process remove the file.
fn open_unshared(path: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_SHARE_DELETE: u32 = 0x4;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    file.metadata().is_ok_and(|metadata| metadata.is_file()).then_some(file)
}

/// Whether the first row names this process. An empty lane names nobody and
/// leaves the proof to the others; `None` means the file is something else.
fn names_writer(file: &File, pid: u32, clock_id: &str) -> Option<bool> {
    let mut line = Vec::new();
    BufReader::new(file).take(FIRST_ROW_BYTES).read_until(b'\n', &mut line).ok()?;
    if line.is_empty() {
        return Some(false);
    }
    let row: Value = serde_json::from_slice(&line).ok()?;
    (row["pid"] == pid && row["clock_id"] == clock_id && row["journal_lane"].is_string()).then_some(true)
}
