//! Reconcile a read-only report with the worker's actual source reads before sealing it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use codex_agent_task_store::{AgentTask, ReceiptDraft, ReportReads};
use codex_tool_artifacts::source::encoding::{DecodedFile, decode_for_selection};
use codex_tool_artifacts::source::ranges::LiveLineRead;
use codex_tool_artifacts::normalize_byte_ranges_with_fit;
use codex_utils_path_uri::PathUri;
use regex::Regex;

use crate::FunctionCallError;
use crate::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::handlers::read_file::{MAX_FILE_BYTES, current_source_bytes};

const READ_GAP: &str =
    "No receipt sealed. Missing, ambiguous, stale or incomplete source reads for: ";
const NO_OBSERVATION: &str =
    "No receipt sealed. This attempt has no successful source read, inspection or command result for the directory report.";
const RECOVER_DIRECTORY: &str =
    "Investigate the assigned inputs first. If access is blocked, report needs_main with the missing evidence.";
const RECOVER_READS: &str = concat!(
    "Use read_files or read_file for missing text snapshots or cited lines. ",
    "On oversized UTF-8 files, use native line selections and follow range_recovery for exact text continuations. ",
    "The same revision must cover every cited line without gaps. Byte-only reads, binary pages and previews do not qualify. ",
    "If full inspection is required but unsupported, keep the evidence and report needs_main with affected criteria not_run. ",
    "Use full paths for ambiguous references. A command, search hit or hash alone is not a source read. ",
    "If the files cannot be read, report the gap with needs_main and the affected criteria not_run.",
);

type Lines = Vec<(usize, usize)>;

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
    arguments: &str,
) -> Result<ReportReads, FunctionCallError> {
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
    let mut gaps = Vec::new();
    for scope in &task.assignment.read_scope {
        let Ok(uri) = PathUri::from_host_native_path(root.join(&scope.path)) else {
            gaps.push(scope.path.clone());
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
    let mut unresolved = std::collections::BTreeSet::new();
    let evidence = draft.criterion_results.iter().filter_map(|result| result.evidence.as_deref());
    for (path, lines) in std::iter::once(draft.summary.as_str()).chain(evidence).flat_map(citations) {
        let name = path.as_str();
        // Resolve only against the two advertised bases. A matching suffix, even
        // if unique among the reads, says nothing about the file at this location.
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
                    unresolved.insert(name.to_owned());
                    continue;
                }
                needed.entry(uri).or_default().extend(lines);
            }
            _ => { unresolved.insert(name.to_owned()); }
        }
    }
    gaps.extend(unresolved.iter().cloned());
    if !observed && needed.is_empty() && gaps.is_empty() {
        return Err(super::receipt_validation_refusal(
            "receipt_directory_observation", NO_OBSERVATION.into(),
            &super::correction::offer(&step.turn, task, arguments, unresolved, RECOVER_DIRECTORY),
        ));
    }
    let mut verified = Vec::new();
    for (uri, lines) in needed {
        let name = PathUri::parse(&uri).map(|p| p.inferred_native_path_string()).unwrap_or_else(|_| uri.clone());
        if lines.iter().any(|&(start, end)| start == 0 || start > end) {
            gaps.push(name);
            continue;
        }
        let lines = codex_tool_artifacts::normalize_line_ranges(lines);
        let covered = async {
            let snapshots = reads.get(&uri);
            let pages = pages.get(&uri);
            if snapshots.is_none() && pages.is_none() { return None; }
            let Some((bytes, _)) = current_source_bytes(environment, &name, &uri, false, MAX_FILE_BYTES)
                .await.ok()? else {
                let fs = environment?.environment.get_filesystem();
                let path = PathUri::parse(&uri).ok()?;
                let hash = LiveLineRead::covered_revision(fs.as_ref(), &path, pages?, &lines).await?;
                return Some((hash, false));
            };
            let revisions = snapshots?;
            let DecodedFile::Text(text, decoded) = decode_for_selection(bytes, MAX_FILE_BYTES).await.ok()? else {
                return None;
            };
            let (hash, text) = tokio::task::spawn_blocking(move || (crate::tool_history::sha256(text.as_bytes()), text))
                .await.ok()?;
            let revision = (hash, decoded.map(|source| source.sha256));
            let ranges = normalize_byte_ranges_with_fit(revisions.get(&revision)?.clone(), |_, _| true);
            let whole = coverage(&text, &ranges, &lines)?;
            Some((revision.1.unwrap_or(revision.0), whole))
        }.await;
        if let Some((source_sha256, whole)) = covered {
            verified.push((uri, source_sha256, whole, lines));
        } else {
            gaps.push(name);
        }
    }
    if gaps.is_empty() {
        return Ok(ReportReads::from_verified(verified));
    }
    gaps.sort();
    gaps.dedup();
    Err(super::receipt_validation_refusal(
        "receipt_source_reads", format!("{READ_GAP}{}", gaps.join(", ")),
        &super::correction::offer(&step.turn, task, arguments, unresolved, RECOVER_READS),
    ))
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
