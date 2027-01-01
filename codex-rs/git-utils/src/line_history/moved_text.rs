//! Owns finding uncommitted lines that already existed elsewhere at the commit.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;

use super::Baseline;
use super::mapping::FileLines;
use super::mapping::LineSegment;
use super::mapping::SegmentKind;
use super::mapping::one_based;
use super::mapping::split_lines;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command_with_input;

/// A shorter line is not searched for by itself.
const MIN_PROBE_CHARACTERS: usize = 20;
/// Shorter runs, such as an import or a common call, match by accident.
const MIN_RUN_LINES: usize = 3;
const MIN_RUN_CHARACTERS: usize = 40;
/// One long line, such as a prompt clause, is distinctive by itself.
const MIN_SINGLE_LINE_CHARACTERS: usize = 60;
/// A line found in more places than this says nothing about where the text came from.
const MAX_PLACES: usize = 24;
/// The most distinctive lines of one range, looked up in one search of the committed tree.
const MAX_PROBES: usize = 200;
const MAX_SEARCH_BYTES: usize = 1024 * 1024;

struct Place {
    path: String,
    line: usize,
}

/// Where each probed line, without its indentation, exists at the commit.
type Places = BTreeMap<Vec<u8>, Vec<Place>>;

struct Match {
    path: String,
    committed: Range<usize>,
    lines: Range<usize>,
}

fn alphanumeric(line: &[u8]) -> usize {
    line.iter().filter(|byte| byte.is_ascii_alphanumeric() || !byte.is_ascii()).count()
}

fn distinctive(run: &[&[u8]]) -> bool {
    let characters = run.iter().map(|line| alphanumeric(line)).collect::<Vec<_>>();
    let total = characters.iter().sum::<usize>();
    let filled = characters.iter().filter(|count| **count > 0).count();
    total >= MIN_SINGLE_LINE_CHARACTERS && filled <= 2
        || total >= MIN_RUN_CHARACTERS && filled >= MIN_RUN_LINES
}

impl Baseline {
    /// Split uncommitted segments where their text is found at the commit; false when the
    /// search left distinctive lines out. The replaced lines of an edited segment stay with the
    /// part that was not found, or are reported as removed.
    pub(super) fn trace_moved_text(
        &self,
        file: &FileLines,
        segments: &mut Vec<LineSegment>,
    ) -> Result<bool, String> {
        let lines = file.lines();
        let mut probes = segments
            .iter()
            .filter(|segment| uncommitted(segment.kind))
            .filter_map(|segment| segment.lines.as_ref())
            .flat_map(|range| &lines[range.start - 1..range.end])
            .map(|line| line.trim_ascii())
            .filter(|line| alphanumeric(line) >= MIN_PROBE_CHARACTERS)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if probes.is_empty() {
            return Ok(true);
        }
        probes.sort_by_key(|line| std::cmp::Reverse(alphanumeric(line)));
        let mut complete = probes.len() <= MAX_PROBES;
        probes.truncate(MAX_PROBES);
        let (places, parsed) = self.places(&probes)?;
        let mut blobs = BTreeMap::new();
        let mut traced = Vec::new();
        for segment in std::mem::take(segments) {
            let Some(range) = segment.lines.as_ref().filter(|_| uncommitted(segment.kind)) else {
                traced.push(segment);
                continue;
            };
            let whole = range.start - 1..range.end;
            let mut pending = vec![whole.clone()];
            let mut found = Vec::<Match>::new();
            while let Some(part) = pending.pop() {
                self.control.check().map_err(|error| error.to_string())?;
                let probe = part
                    .clone()
                    .filter(|line| places.contains_key(lines[*line].trim_ascii()))
                    .max_by_key(|line| alphanumeric(lines[*line]));
                let Some(probe) = probe else {
                    continue;
                };
                let places = &places[lines[probe].trim_ascii()];
                let matched = if places.len() > MAX_PLACES {
                    // Ambiguous is not evidence that these lines are new.
                    complete = false;
                    None
                } else {
                    self.longest_run(&lines, part.clone(), probe, places, &mut blobs)
                };
                let known = match matched {
                    Some(matched) => {
                        let known = matched.lines.clone();
                        found.push(matched);
                        known
                    }
                    None => probe..probe + 1,
                };
                pending.push(part.start..known.start);
                pending.push(known.end..part.end);
            }
            found.sort_by_key(|matched| matched.lines.start);
            split_segment(segment, whole, found, &mut traced);
        }
        *segments = traced;
        Ok(complete && parsed && blobs.values().all(Option::is_some))
    }

    /// The longest run around line `probe` of `part` that exists at the commit.
    fn longest_run(
        &self,
        lines: &[&[u8]],
        part: Range<usize>,
        probe: usize,
        places: &[Place],
        blobs: &mut BTreeMap<String, Option<Vec<u8>>>,
    ) -> Option<Match> {
        let mut best: Option<Match> = None;
        for place in places {
            // Remember failed reads separately from empty blobs. Other candidates
            // can still provide useful spans, but the row is not exhaustive.
            let blob = blobs.entry(place.path.clone())
                .or_insert_with(|| self.blob(&format!("{}:{}", self.commit, place.path)).ok());
            let Some(blob) = blob.as_deref() else {
                continue;
            };
            let committed = split_lines(blob);
            let same = |line: usize, old: usize| {
                committed
                    .get(old)
                    .is_some_and(|text| text.trim_ascii() == lines[line].trim_ascii())
            };
            if !same(probe, place.line) {
                continue;
            }
            let above = (1..=(probe - part.start).min(place.line))
                .take_while(|step| same(probe - step, place.line - step))
                .count();
            let below = (1..part.end - probe)
                .take_while(|step| same(probe + step, place.line + step))
                .count();
            let run = probe - above..probe + below + 1;
            if distinctive(&lines[run.clone()])
                && best.as_ref().is_none_or(|best| best.lines.len() < run.len())
            {
                best = Some(Match {
                    path: place.path.clone(),
                    committed: place.line - above..place.line + below + 1,
                    lines: run,
                });
            }
        }
        best
    }

    /// Keep usable matches even when a record could not be decoded.
    fn places(&self, probes: &[&[u8]]) -> Result<(Places, bool), String> {
        let output = match read_git_command_with_input(
            &self.place.root,
            &["grep", "-z", "-n", "-I", "-F", "--no-color", "--full-name", "--no-recurse-submodules",
                "--no-column", "--no-heading", "--no-break", "-f", "-", &self.commit, "--"],
            None,
            &[],
            MAX_SEARCH_BYTES,
            &self.control,
            Some(&probes.join(&b'\n')),
        ) {
            Ok(output) => output,
            // Propagate cancellation and deadlines; other failures leave a gap.
            Err(error) => {
                self.control.check().map_err(|_| error)?;
                return Ok((Places::new(), false));
            }
        };
        match output.status.code() {
            Some(0) => {}
            Some(1) => return Ok((Places::new(), true)),
            _ => return Err(format!("Git read failed: {}", git_diagnostic(&output.stderr))),
        }
        let prefix = format!("{}:", self.commit);
        let mut places = Places::new();
        let mut complete = !output.stdout.is_empty();
        for record in output.stdout.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
            let mut fields = record.splitn(3, |byte| *byte == 0);
            let path = fields.next().and_then(|path| std::str::from_utf8(path).ok())
                .and_then(|path| path.strip_prefix(&prefix));
            let line = fields.next().and_then(|line| std::str::from_utf8(line).ok())
                .and_then(|line| line.parse::<usize>().ok())
                .and_then(|line| line.checked_sub(1));
            if let (Some(path), Some(line), Some(text)) = (path, line, fields.next()) {
                places
                    .entry(text.trim_ascii().to_vec())
                    .or_default()
                    .push(Place { path: path.to_string(), line });
            } else {
                complete = false;
            }
        }
        Ok((places, complete))
    }
}

fn uncommitted(kind: SegmentKind) -> bool {
    matches!(kind, SegmentKind::Added | SegmentKind::Edited)
}

fn split_segment(
    segment: LineSegment,
    whole: Range<usize>,
    found: Vec<Match>,
    traced: &mut Vec<LineSegment>,
) {
    if found.is_empty() {
        traced.push(segment);
        return;
    }
    let mut replaced = segment.committed_path.zip(segment.committed);
    let mut rest = |range: Range<usize>, traced: &mut Vec<LineSegment>| {
        let Some(lines) = one_based(range) else {
            return;
        };
        let (kind, committed) = match replaced.take() {
            Some(replaced) => (SegmentKind::Edited, Some(replaced)),
            None => (SegmentKind::Added, None),
        };
        let (committed_path, committed) = committed.unzip();
        traced.push(LineSegment { kind, lines: Some(lines), committed_path, committed });
    };
    let mut next = whole.start;
    for matched in found {
        rest(next..matched.lines.start, traced);
        next = matched.lines.end;
        traced.push(LineSegment {
            kind: SegmentKind::MovedOrCopied,
            lines: one_based(matched.lines),
            committed_path: Some(matched.path),
            committed: one_based(matched.committed),
        });
    }
    rest(next..whole.end, traced);
    if let Some((path, committed)) = replaced {
        traced.push(LineSegment {
            kind: SegmentKind::Removed,
            lines: None,
            committed_path: Some(path),
            committed: Some(committed),
        });
    }
}
