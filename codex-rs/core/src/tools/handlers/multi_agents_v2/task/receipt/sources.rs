//! Reconcile a read-only report with the worker's actual source reads before sealing it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use codex_agent_task_store::{AgentTask, ReceiptDraft, ReportReads};
use codex_tool_artifacts::source::encoding::{DecodedFile, decode_for_selection};
use codex_tool_artifacts::source::ranges::{LiveLineRead, ReadGap, SOURCE_READ_ATTEMPTS, SnapshotRead, source_settled};
use codex_tool_artifacts::normalize_byte_ranges_with_fit;
use codex_utils_path_uri::PathUri;
use regex::Regex;
use tokio_util::sync::CancellationToken;

use crate::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tool_history::SnapshotRevision;
use crate::tools::handlers::read_file::{MAX_FILE_BYTES, current_source_bytes};

const NOT_SEALED: &str = "No receipt sealed.";
const READ_GAPS: &str =
    "This attempt's source reads do not support these cited or assigned files:";
const ASSIGNED_PATH_INVALID: &str = "the assigned path is not a valid location.";
const NO_MATCHING_READ: &str =
    "matches no file that this attempt read or was assigned. Cite the full path, and read the file if you have not.";
const AMBIGUOUS_PATH: &str =
    "exists under both the repository and the working directory. Cite the full path.";
const INVALID_LINES: &str = "the cited line range is not valid. Lines start at 1.";
const NOT_READ: &str = "this attempt did not read it.";
const CHANGED: &str =
    "changed after this attempt read it, and not only by an append. Read the cited lines again and check the finding.";
const LINES_NOT_READ: &str =
    "some cited lines were not read completely, or are past the end of the file. Read those lines or correct the citation.";
const NOT_READ_WHOLE: &str =
    "assigned without a cited line, so all of its current content must be read. Read it, or cite the lines that support the report.";
const ONLY_LINES_CHECKED: &str =
    "over 8 MiB, where only cited lines can be checked. Cite the lines that support the report.";
const BEING_WRITTEN: &str =
    "changed during every check. Submit again when its writer is quiet; the earlier reads may still apply.";
const UNREADABLE: &str = "could not be read as text now.";
const NO_OBSERVATION: &str =
    "This attempt has no successful source read, inspection or command result for the directory report.";
const RECOVER_DIRECTORY: &str =
    "Investigate the assigned inputs first. If access is blocked, report needs_main with the missing evidence.";
const RECOVER_READS: &str = concat!(
    "Use read_files or read_file for missing text snapshots or cited lines. ",
    "On oversized UTF-8 files, use native line selections and follow range_recovery for exact text continuations. ",
    "Reads must cover every cited line without gaps. They still count after an append, not after any other change. ",
    "Byte-only reads, binary pages and previews do not qualify. ",
    "If full inspection is required but unsupported, keep the evidence and report needs_main with affected criteria not_run. ",
    "Use full paths for ambiguous references. A command, search hit or hash alone is not a source read. ",
    "If the files cannot be read, report the gap with needs_main and the affected criteria not_run.",
);
const LINES_SHOWN: &str = "KD4 read these lines for you just now:";
/// Every gap was closed by the lines above it.
const CONFIRM_SHOWN: &str = concat!(
    "Check the report against the lines above. It is kept: if they support it as written, give your final answer now and KD4 seals it then. ",
    "If a finding changes, submit the corrected report.",
);
/// A refusal reaches the model whole up to 12 KiB and 200 lines. Only lines that it has seen may count as read.
const SHOWN_BYTES: usize = 8 * 1024;
const SHOWN_LINES: usize = 120;

type Lines = Vec<(usize, usize)>;

/// Files without sufficient reads, by reason.
#[derive(Default)]
struct Gaps(BTreeMap<&'static str, BTreeSet<String>>);

impl Gaps {
    fn add(&mut self, reason: &'static str, path: String) {
        self.0.entry(reason).or_default().insert(path);
    }

    fn message(&self) -> String {
        let mut message = format!("{NOT_SEALED} {READ_GAPS}");
        message.push_str(&self.list());
        message
    }

    fn list(&self) -> String {
        let mut message = String::new();
        for (reason, paths) in &self.0 {
            let paths = paths.iter().map(String::as_str).collect::<Vec<_>>().join(", ");
            message.push_str(&format!("\n- {paths}: {reason}"));
        }
        message
    }
}

/// Current lines of one file that a refusal showed to the worker, by line number.
#[derive(Clone)]
pub(super) struct ShownLines {
    uri: String,
    rows: BTreeMap<usize, String>,
}

pub(super) struct SourceRefusal {
    pub(super) kind: &'static str,
    /// Which reads are missing, without the lines.
    pub(super) gaps: String,
    pub(super) shown: Vec<ShownLines>,
    pub(super) message: String,
    pub(super) next_action: &'static str,
}

// Only explicit file locations are citations. Do not infer scope from prose, counts,
// bare symbols, URLs, or the contents of a directory. Backticks allow spaces.
pub(super) fn citations(text: &str) -> impl Iterator<Item = (regex::Match<'_>, Lines)> {
    static LOCATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:^|[\s(\[{'\x22])(?:\x60((?:[a-zA-Z]:)?[^\x60\r\n:]*[.][\w-]+)\x60?|",
            r"\x60?((?:[a-zA-Z]:)?[\w@./\\+\-]+[.][\w-]+))",
            r"(?::|#| lines? )L?([0-9]+(?:[-–]L?[0-9]+)?(?:,L?[0-9]+(?:[-–]L?[0-9]+)?)*)",
        )).unwrap_or_else(|error| panic!("fixed source location pattern: {error}"))
    });
    LOCATION.captures_iter(text).map(|hit| {
        #[expect(clippy::expect_used, reason = "The pattern requires one of the two path groups")]
        let path = hit.get(1).or_else(|| hit.get(2)).expect("one path alternative");
        let number = |s: &str| s.trim_start_matches('L').parse::<usize>().unwrap_or(0);
        let lines = hit[3].split(',').map(|range| {
            range.split_once(['-', '–']).map_or_else(
                || (number(range), number(range)),
                |(first, last)| (number(first), number(last)),
            )
        }).collect();
        (path, lines)
    })
}

pub(super) async fn reconcile(
    session: &Session,
    step: &StepContext,
    task: &AgentTask,
    repo_root: &str,
    draft: &ReceiptDraft,
    shown: &[ShownLines],
    shows_lines: bool,
) -> Result<ReportReads, SourceRefusal> {
    let history = session.clone_history().await;
    let thread = session.thread_id.to_string();
    let attempt = task.current_attempt.attempt_id;
    let observation = history.tool_history_state_ref().worker_source_ranges(&thread, attempt);
    let live = history.tool_history_state_ref().worker_line_reads(&thread, attempt);
    let observed = observation.is_some();
    let environment = step.environments.primary();
    let root = dunce::simplified(Path::new(repo_root));
    let names = FileNames::new(environment, root);
    let mut reads = BTreeMap::<String, BTreeMap<_, Vec<_>>>::new();
    for (uri, revisions) in observation.unwrap_or_default() {
        let file = reads.entry(names.one(uri).await).or_default();
        for (revision, ranges) in revisions {
            file.entry(revision).or_default().extend(ranges);
        }
    }
    let mut pages = BTreeMap::<String, Vec<_>>::new();
    for (uri, windows) in live {
        pages.entry(names.one(uri.to_owned()).await).or_default().extend(windows);
    }
    let mut needed = BTreeMap::<String, Lines>::new();
    let mut gaps = Gaps::default();
    for scope in &task.assignment.read_scope {
        let Ok(uri) = PathUri::from_host_native_path(root.join(&scope.path)) else {
            gaps.add(ASSIGNED_PATH_INVALID, scope.path.clone());
            continue;
        };
        // Recursion controls scope overlap, not the actual kind of the named input.
        if let Some(env) = environment {
            match env.environment.get_filesystem().get_metadata(&uri).await {
                Ok(metadata) if metadata.is_directory => continue,
                Err(err) if scope.recursive && err.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {}
            }
        }
        needed.entry(names.one(uri.to_string()).await).or_default();
    }
    let evidence = draft.criterion_results.iter().filter_map(|result| result.evidence.as_deref());
    for (path, lines) in std::iter::once(draft.summary.as_str()).chain(evidence).flat_map(citations) {
        let name = path.as_str();
        // Resolve against the two advertised bases first. A matching suffix, even
        // if unique among the reads, says nothing about a file at this location.
        let repo = PathUri::from_host_native_path(root.join(name)).ok();
        let local = environment.and_then(|env| env.cwd().join(name).ok());
        let mut places = Vec::new();
        for place in [repo, local].into_iter().flatten() {
            places.push(names.one(place.to_string()).await);
        }
        let mut matches = places.iter()
            .filter(|uri| reads.contains_key(*uri) || pages.contains_key(*uri) || needed.contains_key(*uri));
        match (matches.next().cloned(), matches.next()) {
            (Some(uri), other) if other.is_none_or(|other| other == &uri) => {
                // A second file at the other advertised base is ambiguous
                // even if the worker read only one of the two.
                if let Some(alternate) = places.iter().find(|place| **place != uri)
                    && let Ok(alternate) = PathUri::parse(alternate)
                    && let Some(env) = environment
                    && match env.environment.get_filesystem().get_metadata(&alternate).await {
                        Ok(metadata) => !metadata.is_directory,
                        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
                    }
                {
                    gaps.add(AMBIGUOUS_PATH, name.to_owned());
                    continue;
                }
                needed.entry(uri).or_default().extend(lines);
            }
            (Some(_), _) => gaps.add(AMBIGUOUS_PATH, name.to_owned()),
            (None, _) => match files_at(environment, &places).await.as_slice() {
                // The file exists and was not read: its lines can still be shown.
                [uri] => needed.entry(uri.clone()).or_default().extend(lines),
                [] => {
                    let known = reads.keys().chain(pages.keys()).chain(needed.keys());
                    match only_file_ending_in(known, name) {
                        Some(uri) => needed.entry(uri).or_default().extend(lines),
                        None => gaps.add(NO_MATCHING_READ, name.to_owned()),
                    }
                }
                _ => gaps.add(AMBIGUOUS_PATH, name.to_owned()),
            },
        }
    }
    if !observed && needed.is_empty() && gaps.0.is_empty() {
        return Err(SourceRefusal {
            kind: "receipt_directory_observation", gaps: format!("\n- {NO_OBSERVATION}"), shown: Vec::new(),
            message: format!("{NOT_SEALED} {NO_OBSERVATION}"), next_action: RECOVER_DIRECTORY,
        });
    }
    let mut verified = Vec::new();
    let mut now_shown = Vec::new();
    let mut text = String::new();
    let mut open = !gaps.0.is_empty();
    for (uri, lines) in needed {
        let name = PathUri::parse(&uri).map(|p| p.inferred_native_path_string()).unwrap_or_else(|_| uri.clone());
        if lines.iter().any(|&(start, end)| start == 0 || start > end) {
            gaps.add(INVALID_LINES, name);
            open = true;
            continue;
        }
        let lines = codex_tool_artifacts::normalize_line_ranges(lines);
        let pages = pages.get(&uri).map(Vec::as_slice);
        match support(environment, &name, &uri, reads.get(&uri), pages, &lines).await {
            Ok((source_sha256, whole)) => verified.push((uri, source_sha256, whole, lines)),
            Err(reason) => {
                let current = match reason {
                    NOT_READ | CHANGED | LINES_NOT_READ | NOT_READ_WHOLE => current_rows(environment, &name, &uri, &lines).await,
                    _ => None,
                };
                let Some((source_sha256, whole, rows)) = current else {
                    gaps.add(reason, name);
                    open = true;
                    continue;
                };
                // The worker has seen these very lines in an earlier refusal and kept its report.
                if shown.iter().any(|file| file.uri == uri && rows.iter().all(|(line, text)| file.rows.get(line) == Some(text))) {
                    verified.push((uri, source_sha256, whole, lines));
                    continue;
                }
                let page = rows.iter().fold(format!("\n{name}"), |page, (line, text)| format!("{page}\n{line}: {}", text.trim_end()));
                let used = now_shown.iter().map(|file: &ShownLines| file.rows.len()).sum::<usize>();
                if shows_lines && text.len() + page.len() <= SHOWN_BYTES && used + rows.len() <= SHOWN_LINES {
                    text.push_str(&page);
                    now_shown.push(ShownLines { uri, rows });
                } else {
                    open = true;
                }
                gaps.add(reason, name);
            }
        }
    }
    if gaps.0.is_empty() {
        return Ok(ReportReads::from_verified(verified));
    }
    let mut message = gaps.message();
    if !text.is_empty() {
        message = format!("{message}\n{LINES_SHOWN}{text}");
    }
    Err(SourceRefusal {
        kind: "receipt_source_reads", gaps: gaps.list(), shown: now_shown, message,
        next_action: if open { RECOVER_READS } else { CONFIRM_SHOWN },
    })
}

/// The files among these places, each once.
async fn files_at(environment: Option<&TurnEnvironment>, places: &[String]) -> Vec<String> {
    let Some(env) = environment else { return Vec::new() };
    let mut files = Vec::new();
    for place in places {
        if let Ok(path) = PathUri::parse(place)
            && !files.contains(place)
            && env.environment.get_filesystem().get_metadata(&path).await.is_ok_and(|found| !found.is_directory)
        {
            files.push(place.clone());
        }
    }
    files
}

/// For a citation that names no existing file from either base, the one file of this attempt that it
/// can mean. The checked receipt names that file in full.
fn only_file_ending_in<'a>(known: impl Iterator<Item = &'a String>, name: &str) -> Option<String> {
    let plain = |path: &str| path.replace('\\', "/").to_lowercase();
    let ending = format!("/{}", plain(name).trim_start_matches("./"));
    let mut matches = known.filter(|uri| PathUri::parse(uri.as_str())
        .is_ok_and(|path| plain(&path.inferred_native_path_string()).ends_with(&ending)))
        .collect::<BTreeSet<_>>().into_iter();
    matches.next().filter(|_| matches.next().is_none()).cloned()
}

/// The cited lines of the current file, or all of it without any, with the hash of the file and whether
/// that is the whole file. None if it is no readable text of snapshot size or a line does not exist.
async fn current_rows(
    environment: Option<&TurnEnvironment>, name: &str, uri: &str, lines: &[(usize, usize)],
) -> Option<(String, bool, BTreeMap<usize, String>)> {
    let (bytes, _) = current_source_bytes(environment, name, uri, false, MAX_FILE_BYTES).await.ok()??;
    let DecodedFile::Text(text, decoded) = decode_for_selection(bytes, MAX_FILE_BYTES).await.ok()? else {
        return None;
    };
    let all = text.split_inclusive('\n').collect::<Vec<_>>();
    let whole = [(1, all.len())];
    let mut rows = BTreeMap::new();
    for &(start, end) in if lines.is_empty() { &whole } else { lines } {
        let cited = all.get(start.checked_sub(1)?..end)?;
        rows.extend((start..).zip(cited.iter().map(|line| (*line).to_owned())));
    }
    let sha256 = decoded.map_or_else(|| crate::tool_history::sha256(text.as_bytes()), |source| source.sha256);
    Some((sha256, rows.len() == all.len(), rows))
}

/// A session can name the folder of its repository by a junction or in another case. Reads, scopes
/// and citations of one file then have two names, and only the file system can tell that it is one.
struct FileNames<'a>(Option<&'a TurnEnvironment>);

impl<'a> FileNames<'a> {
    fn new(environment: Option<&'a TurnEnvironment>, root: &Path) -> Self {
        let root = PathUri::from_host_native_path(root).ok();
        Self(environment.filter(|env| root.is_none_or(|root| !env.cwd().starts_with(&root))))
    }

    /// The same name for every spelling, or the given one if nothing is there.
    async fn one(&self, uri: String) -> String {
        let (Some(env), Ok(path)) = (self.0, PathUri::parse(&uri)) else { return uri };
        env.environment.get_filesystem().canonicalize(&path).await.map_or(uri, |path| path.to_string())
    }
}

/// The hash of the current file and whether all of it was read, if the reads
/// support the lines. Otherwise the reason why they do not.
async fn support(
    environment: Option<&TurnEnvironment>,
    name: &str,
    uri: &str,
    snapshots: Option<&BTreeMap<SnapshotRevision, Vec<(u64, u64)>>>,
    pages: Option<&[&LiveLineRead]>,
    lines: &[(usize, usize)],
) -> Result<(String, bool), &'static str> {
    if snapshots.is_none() && pages.is_none() {
        return Err(NOT_READ);
    }
    let fs = environment.ok_or(UNREADABLE)?.environment.get_filesystem();
    let path = PathUri::parse(uri).map_err(|_| UNREADABLE)?;
    let size = async || fs.get_metadata(&path).await.map(|file| file.size).map_err(|_| UNREADABLE);
    if lines.is_empty() && size().await? > MAX_FILE_BYTES as u64 {
        return Err(ONLY_LINES_CHECKED);
    }
    if let Some(revisions) = snapshots {
        let mut attempt = 1;
        let bytes = loop {
            let current = current_source_bytes(environment, name, uri, false, MAX_FILE_BYTES).await;
            if let Some((bytes, _)) = current.map_err(|_| UNREADABLE)? {
                break Some(bytes);
            }
            // No contents means too large or changed while read. Only decoded text
            // needs the whole file to hold still: the check below follows an append.
            if revisions.keys().all(|revision| revision.source_sha256.is_none())
                || size().await? > MAX_FILE_BYTES as u64
            {
                break None;
            }
            if attempt == SOURCE_READ_ATTEMPTS {
                return Err(BEING_WRITTEN);
            }
            source_settled(&CancellationToken::new()).await;
            attempt += 1;
        };
        if let Some(bytes) = bytes {
            let Ok(DecodedFile::Text(text, decoded)) = decode_for_selection(bytes, MAX_FILE_BYTES).await else {
                return Err(UNREADABLE);
            };
            let (sha256, text) = tokio::task::spawn_blocking(move || (crate::tool_history::sha256(text.as_bytes()), text))
                .await.map_err(|_| UNREADABLE)?;
            let current = SnapshotRevision {
                bytes: text.len() as u64, sha256, source_sha256: decoded.map(|source| source.sha256),
            };
            // Reads under two names of one file can overlap.
            let ranges = revisions.get(&current)
                .map(|ranges| normalize_byte_ranges_with_fit(ranges.clone(), |_, _| true));
            if let Some(whole) = ranges.as_deref().and_then(|ranges| coverage(&text, ranges, lines)) {
                return Ok((current.source_sha256.unwrap_or(current.sha256), whole));
            }
            // Decoded text has other offsets than the file, so it proves no part of a later state.
            if current.source_sha256.is_some() {
                return Err(match ranges {
                    None => CHANGED,
                    Some(_) if lines.is_empty() => NOT_READ_WHOLE,
                    Some(_) => LINES_NOT_READ,
                });
            }
        }
    }
    let snapshots = snapshots.into_iter().flatten().filter(|(revision, _)| revision.source_sha256.is_none())
        .map(|(revision, ranges)| SnapshotRead { sha256: &revision.sha256, bytes: revision.bytes, ranges })
        .collect::<Vec<_>>();
    LiveLineRead::covered_revision(fs.as_ref(), &path, pages.unwrap_or_default(), &snapshots, lines).await
        .map_err(|gap| match gap {
            ReadGap::Changed => CHANGED,
            ReadGap::Changing => BEING_WRITTEN,
            ReadGap::Uncovered if lines.is_empty() => NOT_READ_WHOLE,
            ReadGap::Uncovered => LINES_NOT_READ,
            ReadGap::Unreadable => UNREADABLE,
        })
}
// A full snapshot need not have been delivered in one request. Even on
// full delivery, an out-of-bounds citation is not evidence.
fn coverage(text: &str, ranges: &[(u64, u64)], lines: &[(usize, usize)]) -> Option<bool> {
    let whole = ranges == [(0, text.len() as u64)];
    if lines.is_empty() {
        return whole.then_some(true);
    }
    let mut wanted = lines.iter().copied();
    let mut next = wanted.next()?;
    let mut offset = 0;
    let mut start = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index + 1 == next.0 {
            start = offset;
        }
        offset += line.len() as u64;
        if index + 1 == next.1 {
            if !ranges.iter().any(|&(low, high)| low <= start && high >= offset) {
                return None;
            }
            let Some(more) = wanted.next() else { return Some(whole) };
            next = more;
        }
    }
    None
}
