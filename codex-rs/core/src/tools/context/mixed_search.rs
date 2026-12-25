//! Supplemental evidence only. A mixed result is still a failed search.
use super::ExecCommandToolOutput;
use crate::unified_exec::ProcessOutputSnapshot;
use codex_code_mode::command_outcome::{CommandExit, CommandResult};
use codex_command_analysis::command_search::RgRecordKind;
use codex_command_analysis::command_search::RgRecordScope;
use codex_utils_pty::environment_receipt::SearchRoot;
use codex_utils_pty::process_observation::ProcessStartSnapshot;
use serde_json::Value;
use serde_json::json;
use std::path::Path;

const SEARCH_ATTRIBUTION: &str = "direct rg argv and output format; executable identity unverified";

impl ExecCommandToolOutput {
    /// Only point at complete, original UTF-8 pipes in this result, never a
    /// projected transcript, earlier poll, or reinterpreted binary stream.
    pub(super) fn mixed_search(&self, stdout: &str, stderr: &str) -> Option<Value> {
        let scope = self.search_scope.as_ref()?;
        let snapshot = self.process_output.as_ref()?;
        if self.exit_code != Some(2)
            || !self.process_exited
            || self.process_id.is_some()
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

/// The collector and watcher each decide whether they have a terminal,
/// failure-free observation. Only those observations may supply a snapshot.
pub(crate) struct CommandExitEvidence<'a> {
    pub(crate) code: Option<i32>,
    pub(crate) classified_search: bool,
    pub(crate) snapshot: Option<&'a ProcessOutputSnapshot>,
}

impl CommandExitEvidence<'_> {
    pub(crate) fn result(&self, scope: Option<&BoundSearch>) -> Option<CommandResult> {
        scope?.outcome(self.code, self.snapshot?)
    }

    pub(crate) fn classify(&self, result: Option<CommandResult>) -> CommandExit {
        // PowerShell can map native rg errors to exit 1 too. A classified
        // command alone cannot turn stderr or lost streams into a search miss.
        let search_miss = result == Some(CommandResult::NoMatch)
            || (self.classified_search
                && self.snapshot.is_some_and(|s| s.streams_are_exact && s.stderr.is_empty()));
        CommandExit::classify(self.code.map(i64::from), search_miss, result)
    }
}

/// The ledger can retain exact terminal pipes independently of a live
/// process. Bind operand identity to that incarnation before registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BoundSearch {
    Rg { kind: RgRecordKind, roots: Vec<SearchRoot>, indices: Vec<Option<usize>> },
    ExitOne(codex_command_analysis::command_search::ExitOne),
}

impl BoundSearch {
    pub(crate) fn bind(argv: &[String], scope: Option<RgRecordScope>, receipt: &ProcessStartSnapshot) -> Option<Self> {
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
        if environment.launcher_kind != "direct_executable" || environment.shell.is_some() {
            return None;
        }
        let Some(scope) = scope else {
            return codex_command_analysis::command_search::exit_one_candidate(argv, image).map(Self::ExitOne);
        };
        let roots = environment.search_roots.as_ref()?;
        if !image.eq_ignore_ascii_case("rg.exe")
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

        Some(Self::Rg {
            kind: scope.kind,
            roots: roots.clone(),
            indices: scope.operands.into_iter().map(|(_, index)| index).collect(),
        })
    }

    fn outcome(&self, exit: Option<i32>, snapshot: &ProcessOutputSnapshot) -> Option<CommandResult> {
        use codex_command_analysis::command_search::ExitOne;
        if !snapshot.output_closed || !snapshot.streams_are_exact { return None; }
        if exit == Some(1) {
            match self {
                Self::ExitOne(ExitOne::Differences | ExitOne::GitNoIndex) if snapshot.stderr.is_empty() =>
                    return Some(CommandResult::Differences),
                Self::ExitOne(ExitOne::GitNoIndex) if snapshot.stdout.starts_with(b"diff --git ")
                    && git_eol_warnings_only(&snapshot.stderr) =>
                    return Some(CommandResult::Differences),
                Self::ExitOne(ExitOne::NoMatch) if snapshot.stdout.is_empty() && snapshot.stderr.is_empty() =>
                    return Some(CommandResult::NoMatch),
                Self::ExitOne(ExitOne::FormatCheck) if snapshot.stdout.starts_with(b"Diff in ")
                    && rustfmt_config_warnings_only(&snapshot.stderr) =>
                    return Some(CommandResult::FormatDifferences),
                _ => {}
            }
        }
        if exit != Some(2) { return None; }
        let mixed = self.diagnostic(std::str::from_utf8(&snapshot.stdout).ok()?,
            std::str::from_utf8(&snapshot.stderr).ok()?)?;
        (mixed["other_stderr_lines"] == 0).then_some(CommandResult::PartialPaths)
    }

    pub(crate) fn diagnostic(&self, stdout: &str, stderr: &str) -> Option<Value> {
        let Self::Rg { kind, roots, indices } = self else { return None };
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
            let Some(args_index) = indices[index] else {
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
            let (original, line) = record_path(*kind, row)?;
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
        let kind = match kind {
            RgRecordKind::ListedPath => "listed_path",
            RgRecordKind::MatchingPath => "matching_path",
            RgRecordKind::NumberedHit => "numbered_hit",
        };
        Some(json!({
            "coverage": "incomplete", "status": 2,
            "attribution":SEARCH_ATTRIBUTION,
            "first_positive_record": {"kind":kind, "stdout_line":first + 1,
                "path":spelling_on_pipe, "source_line":source_line},
            "stdout_ref":"stdout", "missing_operands":missing, "other_stderr_lines":other,
        }))
    }
}

// Git for Windows may warn once per input. Never ignore an access error
// alongside a real patch or infer a difference from a warning alone.
fn git_eol_warnings_only(stderr: &[u8]) -> bool {
    stderr.ends_with(b"\n") && std::str::from_utf8(stderr).is_ok_and(|text| {
        text.lines().all(|line| {
            let Some(body) = line.strip_prefix("warning: in the working copy of '") else {
                return false;
            };
            body.strip_suffix("', LF will be replaced by CRLF the next time Git touches it")
                .or_else(|| body.strip_suffix("', CRLF will be replaced by LF the next time Git touches it"))
                .is_some_and(|path| !path.is_empty() && !path.chars().any(char::is_control))
        })
    })
}

// Stable rustfmt can emit a diff and warn about nightly-only configuration.
// Keep any other diagnostic unclassified. A diff still fails the check.
fn rustfmt_config_warnings_only(stderr: &[u8]) -> bool {
    std::str::from_utf8(stderr).is_ok_and(|text| {
        text.lines().all(|line| {
            line.strip_prefix("Warning: can't set `")
                .and_then(|setting| setting.strip_suffix("`, unstable features are only available in nightly channel."))
                .is_some_and(|setting| setting.contains(" = ") && !setting.contains(['`', '\r']))
        })
    })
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
