//! Merges an edit bound to an earlier revision of a file into the revision that is there now.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use codex_utils_path_uri::PathUri;
use similar::MergeResolution;
use similar::TextDiff;
use similar::TextMerge;

use crate::ApplyPatchError;
use crate::Hunk;
use crate::ReadRevision;
use crate::SourceHashRef;
use crate::UpdateFileChunk;
use crate::check_patch_cancelled;
use crate::edit::PreparedSource;
use crate::edit::new_contents_from_prepared;
use crate::parser;

const MAX_MERGED_BYTES: usize = 1024 * 1024;
/// Comparing unrelated texts takes quadratic time, and those cannot be merged anyway.
const COMPARISON_LIMIT: Duration = Duration::from_millis(200);
/// Edits with fewer unchanged lines between them belong to the same piece of code. Two sessions that
/// repair the same fault often insert nearly the same lines a line apart, which a merge would keep twice.
const MIN_LINES_BETWEEN: usize = 3;
/// Shorter lines, such as a lone bracket, say nothing about what an edit does.
const MIN_TELLING_CHARS: usize = 8;
const MAX_CONFLICTS_SHOWN: usize = 4;
const MAX_LINES_SHOWN: usize = 40;
const MAX_SHOWN_BYTES: usize = 6 * 1024;
const MORE_OMITTED: &str = "[more omitted; read the file for the rest]\n";

const CHANGED_SAME_PART: &str = concat!(
    "The file changed after the revision that the patch names, in the same part or by adding the same lines. No files were changed. ",
    "First check whether that change already does what the patch is for. ",
    "If not, combine both versions shown below, with the current hash and line numbers.",
);
const WRITTEN_AGAINST: &str = "The patch was written against";
const PATCH_MAKES_IT: &str = "The patch makes it";
const FILE_NOW_HAS: &str = "The file now has";

fn nothing_there(title: &str, after: usize) -> String {
    format!("{title}: nothing, after line {after}\n")
}

fn lines_there(title: &str, first: usize, last: usize) -> String {
    format!("{title}, lines {first}-{last}:\n")
}

fn more_places(hidden: usize) -> String {
    format!("[{hidden} more conflicting places]\n")
}

/// The revision that every chunk names. JSON operations and anchors judge the whole current document,
/// so a merge of lines cannot stand in for them. A counted replacement does too, and is checked again.
fn bound_revision(chunks: &[UpdateFileChunk]) -> Option<SourceHashRef> {
    let mut named = None;
    for chunk in chunks {
        let context = chunk.change_context.as_deref()?;
        let (_, hash) = [parser::RANGE_FORM, parser::COUNTED_REPLACE_FORM].iter()
            .find_map(|form| parser::form_arguments(context, form)?.split_once(SourceHashRef::FIELD))?;
        let hash = SourceHashRef::parse(hash).ok()?;
        if named.get_or_insert_with(|| hash.clone()) != &hash {
            return None;
        }
    }
    named
}

/// The text that the patch was written against, if it is still known and no longer what `current` holds.
/// A rename also decides where the file goes, which a later edit puts in question.
pub(super) fn earlier_revision(
    hunk: &Hunk, path: &PathUri, current: &str, revisions: ReadRevision,
) -> Option<Arc<str>> {
    let Hunk::UpdateFile { chunks, move_path: None, .. } = hunk else {
        return None;
    };
    let base = revisions(path, &bound_revision(chunks)?)?;
    (base.as_ref() != current && base.len().max(current.len()) <= MAX_MERGED_BYTES).then_some(base)
}

pub(super) enum Reconciled {
    /// Both edits are in the text.
    Merged { text: String, later_change: Arc<str> },
    Conflict(ApplyPatchError),
}

/// `None` if the patch does not fit its own revision, the two revisions have too little in common, or
/// the later change breaks what the patch asserts about the whole file.
pub(super) fn reconcile(
    path: &PathUri,
    base: &str,
    current: &str,
    chunks: &[UpdateFileChunk],
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Reconciled>, ApplyPatchError> {
    let Ok(ours) = new_contents_from_prepared(path, &PreparedSource::with_cancel(base, is_cancelled), chunks, None)
    else {
        check_patch_cancelled(is_cancelled)?;
        return Ok(None);
    };
    let (Some(theirs_diff), Some(_)) = (compared(base, current), compared(base, &ours)) else {
        return Ok(None);
    };
    check_patch_cancelled(is_cancelled)?;
    let merge = TextMerge::from_lines(base, ours.as_str(), current);
    let clashes = clashes(&merge);
    if !clashes.is_empty() {
        return Ok(Some(Reconciled::Conflict(ApplyPatchError::RevisionGuardMismatch(
            conflict_report(path, &merge, &clashes, current),
        ))));
    }
    let text = merge.to_string();
    if !counts_still_hold(chunks, &ours, &text) {
        return Ok(None);
    }
    let later_change = bounded(&theirs_diff.unified_diff().context_radius(0).to_string());
    Ok(Some(Reconciled::Merged { text, later_change: later_change.into() }))
}

/// A counted replacement says how often its text occurs in the file, and zero says that it does not.
/// The merged file must leave as many as the patch alone would have.
fn counts_still_hold(chunks: &[UpdateFileChunk], ours: &str, merged: &str) -> bool {
    chunks.iter()
        .filter(|chunk| chunk.change_context.as_deref()
            .is_some_and(|context| parser::form_arguments(context, parser::COUNTED_REPLACE_FORM).is_some()))
        .all(|chunk| {
            let needle = chunk.old_lines.first().and_then(|line| serde_json::from_str::<String>(line).ok());
            needle.is_some_and(|needle| !needle.is_empty()
                && ours.matches(needle.as_str()).count() == merged.matches(needle.as_str()).count())
        })
}

fn compared<'a>(old: &'a str, new: &'a str) -> Option<TextDiff<'a, 'a, str>> {
    let started = Instant::now();
    let mut config = TextDiff::configure();
    config.timeout(COMPARISON_LIMIT);
    let diff = config.diff_lines(old, new);
    (started.elapsed() < COMPARISON_LIMIT).then_some(diff)
}

/// A place where the two edits cannot both stand unread, as line ranges in each of the three texts.
#[derive(Clone, Default)]
struct Clash {
    base: Range<usize>,
    ours: Range<usize>,
    theirs: Range<usize>,
    by_patch: bool,
    by_others: bool,
    unmergeable: bool,
}

/// Every place where edits overlap, lie close together, or add the same lines.
fn clashes(merge: &TextMerge<'_, '_, '_, str>) -> Vec<Clash> {
    let mut groups = Vec::<Clash>::new();
    for region in merge.regions() {
        let (by_patch, by_others) = match region.resolution() {
            MergeResolution::Unchanged => continue,
            MergeResolution::Ours => (true, false),
            MergeResolution::Theirs => (false, true),
            // The same change at the same place needs no decision.
            MergeResolution::Both => (false, false),
            _ => (true, true),
        };
        let clash = Clash {
            base: region.base_range(), ours: region.ours_range(), theirs: region.theirs_range(),
            by_patch, by_others, unmergeable: region.is_conflict(),
        };
        match groups.last_mut() {
            Some(last) if clash.base.start.saturating_sub(last.base.end) < MIN_LINES_BETWEEN => {
                last.base.end = clash.base.end;
                last.ours.end = clash.ours.end;
                last.theirs.end = clash.theirs.end;
                last.by_patch |= by_patch;
                last.by_others |= by_others;
                last.unmergeable |= clash.unmergeable;
            }
            _ => groups.push(clash),
        }
    }
    let (together, apart): (Vec<_>, Vec<_>) = groups.into_iter()
        .partition(|group| group.unmergeable || group.by_patch && group.by_others);
    let mut found = together;
    for patch in apart.iter().filter(|group| group.by_patch) {
        let added = telling_lines(patch.ours.clone().filter_map(|line| merge.ours_line(line)));
        let repeated = apart.iter().filter(|group| group.by_others).find(|other| {
            let known = telling_lines(other.theirs.clone().filter_map(|line| merge.theirs_line(line)));
            !added.is_empty() && added.intersection(&known).count() * 2 >= added.len()
        });
        found.extend(repeated.map(|other| Clash { theirs: other.theirs.clone(), ..patch.clone() }));
    }
    found.sort_by_key(|clash| clash.base.start);
    found
}

fn telling_lines<'a>(lines: impl Iterator<Item = &'a str>) -> HashSet<&'a str> {
    lines.map(str::trim)
        .filter(|line| line.chars().filter(|char| char.is_alphanumeric()).count() >= MIN_TELLING_CHARS)
        .collect()
}

fn bounded(text: &str) -> String {
    if text.len() <= MAX_SHOWN_BYTES {
        return text.to_owned();
    }
    let cut = text[..text.floor_char_boundary(MAX_SHOWN_BYTES)].rfind('\n').map_or(0, |end| end + 1);
    format!("{}{MORE_OMITTED}", &text[..cut])
}

fn conflict_report(
    path: &PathUri, merge: &TextMerge<'_, '_, '_, str>, clashes: &[Clash], current: &str,
) -> String {
    let mut places = String::new();
    for clash in clashes.iter().take(MAX_CONFLICTS_SHOWN) {
        show(&mut places, WRITTEN_AGAINST, &clash.base, |line| merge.base_line(line));
        show(&mut places, PATCH_MAKES_IT, &clash.ours, |line| merge.ours_line(line));
        show(&mut places, FILE_NOW_HAS, &clash.theirs, |line| merge.theirs_line(line));
    }
    let hidden = clashes.len().saturating_sub(MAX_CONFLICTS_SHOWN);
    if hidden > 0 {
        places.push_str(&more_places(hidden));
    }
    format!(
        "{CHANGED_SAME_PART}\nFile: {} (current source sha256: {})\n{}",
        path.inferred_native_path_string(),
        crate::source_hash::sha256_hex(current),
        bounded(&places),
    )
}

fn show<'a>(out: &mut String, title: &str, lines: &Range<usize>, line: impl Fn(usize) -> Option<&'a str>) {
    if lines.is_empty() {
        out.push_str(&nothing_there(title, lines.start));
        return;
    }
    out.push_str(&lines_there(title, lines.start + 1, lines.end));
    for index in lines.clone().take(MAX_LINES_SHOWN) {
        let text = line(index).unwrap_or_default().trim_end_matches(['\r', '\n']);
        let _ = writeln!(out, "{:>6} | {text}", index + 1);
    }
    if lines.len() > MAX_LINES_SHOWN {
        out.push_str(MORE_OMITTED);
    }
}
