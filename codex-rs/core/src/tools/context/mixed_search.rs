//! Supplemental evidence only. A mixed result is still a failed search.
use super::ExecCommandToolOutput;
use codex_command_analysis::command_search::RgRecordKind;
use codex_command_analysis::command_search::RgRecordScope;
use codex_utils_pty::environment_receipt::SearchRoot;
use codex_utils_pty::process_observation::ProcessStartSnapshot;
use serde_json::Value;
use serde_json::json;
use std::path::Path;

impl ExecCommandToolOutput {
    /// Only point at complete, original UTF-8 pipes in this result, never a
    /// projected transcript, earlier poll, or reinterpreted binary stream.
    pub(super) fn mixed_search(&self, stdout: &str, stderr: &str) -> Option<Value> {
        let scope = self.search_scope.as_ref()?;
        let snapshot = self.process_output.as_ref()?;
        if self.exit_code != Some(2)
            || !self.process_exited
            || self.process_id.is_some()
            || self.sandbox_denied
            || self.error.is_some()
            || !snapshot.output_closed
            || !snapshot.streams_are_exact
            || stdout.is_empty()
            || stderr.is_empty()
            || stdout.as_bytes() != snapshot.stdout.as_slice()
            || stderr.as_bytes() != snapshot.stderr.as_slice()
        {
            return None;
        }
        scope.diagnostic(stdout, stderr)
    }

    // Non-script responses carry a merged transcript rather than two
    // addressable pipes. Supply the record location, not a dangling reference.
    pub(super) fn mixed_search_summary(&self) -> Option<Value> {
        let [stdout, stderr] = self.stream_chunks.as_ref()?;
        let mut summary = self.mixed_search(stdout, stderr)?;
        summary.as_object_mut()?.remove("stdout_ref");
        Some(summary)
    }
}

/// The ledger can retain exact terminal pipes independently of a live
/// process. Bind operand identity to that incarnation before registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundSearch {
    kind: RgRecordKind,
    roots: Vec<SearchRoot>,
    indices: Vec<Option<usize>>,
}

impl BoundSearch {
    pub(crate) fn bind(scope: RgRecordScope, receipt: &ProcessStartSnapshot) -> Option<Self> {
        if receipt.dropped_details != 0 || receipt.requested_root_starts_observed != 1 {
            return None;
        }
        let mut launches = receipt
            .roots
            .iter()
            .filter(|root| root.environment.is_some());
        let (Some(launch), None) = (launches.next(), launches.next()) else {
            return None;
        };
        let image = Path::new(launch.resolved_executable.as_ref()?)
            .file_name()?
            .to_str()?;
        let environment = launch.environment.as_ref()?;
        let roots = environment.search_roots.as_ref()?;
        if !image.eq_ignore_ascii_case("rg.exe")
            || environment.launcher_kind != "direct_executable"
            || environment.shell.is_some()
            || roots.len() != scope.operands.len()
            || roots.iter().map(|root| {
                root.requested.len() + root.resolved.as_ref().map_or(0, String::len)
            }).sum::<usize>() > 32 * 1024
            || roots.iter().zip(&scope.operands).any(|(root, (path, _))| {
                root.requested != *path
                    || path.is_empty()
                    || path.contains(['\r', '\n'])
                    || root.error.is_some()
                    || root.resolved.as_deref().is_none_or(str::is_empty)
            })
        {
            return None;
        }

        Some(Self {
            kind: scope.kind,
            roots: roots.clone(),
            indices: scope.operands.into_iter().map(|(_, index)| index).collect(),
        })
    }

    pub(crate) fn diagnostic(&self, stdout: &str, stderr: &str) -> Option<Value> {
        let roots = &self.roots;
        let mut missing = Vec::new();
        let mut other = 0;
        let mut failed = vec![false; roots.len()];
        let mut path_bytes = 0;
        for (line, message) in stderr.lines().enumerate() {
            let Some((index, code)) = missing_root(roots, message) else {
                other += 1;
                continue;
            };
            failed[index] = true;
            let Some(args_index) = self.indices[index] else {
                other += 1;
                continue;
            };
            let root = &roots[index];
            path_bytes += root.requested.len() + root.resolved.as_ref()?.len();
            // Do not silently truncate the list or imply that omitted errors
            // were classified. Leave large cases to the original streams.
            if missing.len() >= 32 || path_bytes > 8192 {
                return None;
            }
            missing.push(json!({
                "args_index": args_index, "requested": root.requested, "resolved": root.resolved,
                "stderr_line": line + 1, "windows_error": code,
            }));
        }
        if missing.is_empty() {
            return None;
        }

        let prefixes: Vec<_> = roots
            .iter()
            .zip(failed)
            .filter(|(_, failed)| !failed)
            .map(|(root, _)| spelling(&root.requested))
            .collect();
        let (first, spelling_on_pipe, source_line) = stdout.lines().enumerate().find_map(|(i, row)| {
            let (original, line) = record_path(self.kind, row)?;
            if original.len() > 2048 {
                return None;
            }
            let path = spelling(original);
            let in_scope = !path.is_empty()
                && prefixes.iter().any(|prefix| {
                    !prefix.is_empty()
                        && prefix != "."
                        && (path == *prefix
                            || path.strip_prefix(prefix.as_str()).is_some_and(|suffix| {
                                let relative = if prefix.ends_with('/') {
                                    suffix
                                } else if let Some(relative) = suffix.strip_prefix('/') {
                                    relative
                                } else {
                                    return false;
                                };
                                relative
                                    .split('/')
                                    .all(|part| !matches!(part, "" | "." | ".."))
                            }))
                });
            in_scope.then_some((i, original, line))
        })?;
        let kind = match self.kind {
            RgRecordKind::ListedPath => "listed_path",
            RgRecordKind::MatchingPath => "matching_path",
            RgRecordKind::NumberedHit => "numbered_hit",
        };
        Some(json!({
            "coverage": "incomplete", "status": 2,
            "attribution":"direct rg argv and output format; executable identity unverified",
            "first_positive_record": {"kind":kind, "stdout_line":first + 1,
                "path":spelling_on_pipe, "source_line":source_line},
            "stdout_ref":"stdout", "missing_operands":missing, "other_stderr_lines":other,
        }))
    }
}

fn missing_root(roots: &[SearchRoot], message: &str) -> Option<(usize, u8)> {
    let (operand, reason) = message.strip_prefix("rg: ")?.split_once(": ")?;
    if reason.contains(": ") || reason.contains('\r') {
        return None;
    }
    let code = if reason.ends_with(" (os error 2)") {
        2
    } else if reason.ends_with(" (os error 3)") {
        3
    } else {
        return None;
    };
    let mut candidates = roots
        .iter()
        .enumerate()
        .filter(|(_, root)| root.requested == operand);
    let (index, _) = candidates.next()?;
    candidates.next().is_none().then_some((index, code))
}

// Normalize separators and a literal leading current-directory component.
// Never trim dots or slashes from parent, rooted, UNC or drive paths.
fn spelling(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    match normalized.strip_prefix("./") {
        Some(rest) if !rest.starts_with('/') => rest.to_owned(),
        _ => normalized,
    }
}

fn record_path(kind: RgRecordKind, row: &str) -> Option<(&str, Option<u64>)> {
    // A one-letter relative filename also produces e.g. "x:12:...".
    let drive = row.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && row.as_bytes().get(1) == Some(&b':')
        && matches!(row.as_bytes().get(2), Some(b'/' | b'\\'));
    let rest = if drive { row.get(2..)? } else { row };
    let (path, line) = if kind == RgRecordKind::NumberedHit {
        let (file, tail) = rest.split_once(':')?;
        let (number, _) = tail.split_once(':')?;
        if file.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let line = number.parse::<u64>().ok().filter(|n| *n > 0)?;
        (&row[..row.len() - tail.len() - 1], Some(line))
    } else {
        if rest.contains(':') {
            return None;
        }
        (row, None)
    };
    (!path.chars().any(char::is_control)).then_some((path, line))
}
