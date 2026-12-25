//! Derive candidate text from one snapshot, preserving untouched bytes and line endings.
mod matching;
pub(super) mod mismatch;

use std::fmt::Write as _;

use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use crate::ApplyPatchError;
use crate::UpdateFileChunk;
use crate::counted_replace;
use crate::parser;
use crate::json_edit;
use crate::unique_anchor;
use matching::compute_replacements_with_hash;
use mismatch::bounded_expected_lines;

/// Return the contents that result from applying `chunks` to one snapshot of
/// the file at `path`.
pub(super) fn new_contents_from_chunks(
    path: &PathUri,
    original_contents: &str,
    chunks: &[UpdateFileChunk],
    hunk_ordinal: Option<usize>,
) -> std::result::Result<String, ApplyPatchError> {
    new_contents_from_prepared(path, &PreparedSource::new(original_contents), chunks, hunk_ordinal)
}

pub(super) struct PreparedSource<'a> {
    contents: &'a str,
    lines: std::cell::OnceCell<PreparedLines<'a>>,
    newline: std::cell::OnceCell<&'static str>,
    pub(super) hash: std::cell::OnceCell<String>,
    pub(super) counted_work: std::cell::RefCell<counted_replace::SearchWork<'a>>,
}

struct PreparedLines<'a> {
    physical: Vec<&'a str>,
    logical: Vec<&'a str>,
}

impl<'a> PreparedSource<'a> {
    pub(super) fn new(contents: &'a str) -> Self {
        Self::with_cancel(contents, &|| false)
    }

    pub(super) fn with_cancel(contents: &'a str, is_cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            contents,
            lines: std::cell::OnceCell::new(),
            newline: std::cell::OnceCell::new(),
            hash: std::cell::OnceCell::new(),
            counted_work: std::cell::RefCell::new(counted_replace::SearchWork::new(contents.len(), is_cancelled)),
        }
    }

    fn source_hash(&self) -> &str {
        self.hash.get_or_init(|| hex::encode(Sha256::digest(self.contents.as_bytes())))
    }

    fn newline(&self) -> &'static str {
        self.newline.get_or_init(|| self.contents.find('\n')
            .filter(|&index| self.contents[..index].ends_with('\r'))
            .map_or("\n", |_| "\r\n"))
    }

    fn lines(&self) -> &PreparedLines<'a> {
        self.lines.get_or_init(|| {
            let physical = self.contents.split_inclusive('\n').collect::<Vec<_>>();
            let logical = physical.iter().enumerate().map(|(index, line)| {
                let line = if index == 0 { line.strip_prefix('\u{feff}').unwrap_or(line) } else { line };
                line.strip_suffix("\r\n").or_else(|| line.strip_suffix('\n')).unwrap_or(line)
            }).collect();
            PreparedLines { physical, logical }
        })
    }

    /// A BOM is outside the logical first line unless it is explicitly edited.
    pub(super) fn line_view(&self, chunks: &[UpdateFileChunk]) -> (std::borrow::Cow<'_, [&'a str]>, bool) {
        use std::borrow::Cow;

        if !self.contents.starts_with('\u{feff}') {
            return (Cow::Borrowed(&self.lines().logical), false);
        }
        let explicit = chunks.iter().any(|chunk| {
            // A replacement can supply its own BOM. Only a preimage that
            // names it explicitly needs the physical rather than logical view.
            if chunk.change_context.as_deref().is_some_and(|line| line.starts_with('\u{feff}')) {
                return true;
            }
            if !chunk.old_lines.first().is_some_and(|line| line.starts_with('\u{feff}')) {
                return false;
            }
            // U+FEFF at the start of a later selected range is file data,
            // not permission to remove the BOM from a separate first edit.
            chunk.change_context.as_deref()
                .and_then(|context| parser::form_arguments(context, parser::RANGE_FORM))
                .and_then(|handle| handle.split_once(':'))
                .is_none_or(|(start, _)| start.parse::<usize>() == Ok(1))
        });
        if explicit {
            let mut lines = self.lines().logical.clone();
            let first = self.lines().physical[0];
            lines[0] = first.strip_suffix("\r\n").or_else(|| first.strip_suffix('\n')).unwrap_or(first);
            (Cow::Owned(lines), false)
        } else {
            (Cow::Borrowed(&self.lines().logical), true)
        }
    }
}

pub(super) fn new_contents_from_prepared(
    path: &PathUri,
    source: &PreparedSource<'_>,
    chunks: &[UpdateFileChunk],
    hunk_ordinal: Option<usize>,
) -> std::result::Result<String, ApplyPatchError> {
    edit_from_prepared(path, source, chunks, hunk_ordinal, true)
        .map(|candidate| candidate.unwrap_or_else(|| unreachable!("requested a materialized patch candidate")))
}

fn leading_source_excerpt(current: &str) -> String {
    format!("\nCurrent excerpt (bounded, from line 1):\n{current}")
}

fn edit_from_prepared(
    path: &PathUri,
    source: &PreparedSource<'_>,
    chunks: &[UpdateFileChunk],
    hunk_ordinal: Option<usize>,
    materialize: bool,
) -> Result<Option<String>, ApplyPatchError> {
    let original_contents = source.contents;
    if chunks.is_empty() {
        return Ok(materialize.then(|| original_contents.to_string()));
    }

    let explain_rejection = |mut error: ApplyPatchError| {
        if let ApplyPatchError::ComputeReplacements(message)
            | ApplyPatchError::RevisionGuardMismatch(message) = &mut error {
            let hash = source.source_hash();
            let expected = bounded_expected_lines(chunks.iter().flat_map(|chunk|
                chunk.old_lines.iter().map(String::as_str)));
            let current = bounded_expected_lines(original_contents.lines());
            let _ = write!(message, "\nFile: {path} (source sha256: {hash})\nExpected patch excerpt (bounded; may be empty for hash-only edits):\n{expected}{}", leading_source_excerpt(&current));
        }
        error
    };

    if chunks.iter().any(unique_anchor::is_anchor_chunk) {
        return unique_anchor::edit(path, original_contents, || source.source_hash(), chunks, materialize)
            .map_err(explain_rejection);
    }

    if chunks.iter().any(json_edit::is_json_chunk) {
        // JSON operations must apply in sequence even when only checking the result.
        return json_edit::apply(path, original_contents, source.source_hash(), chunks, source.newline())
            .map(|candidate| materialize.then_some(candidate))
            .map_err(explain_rejection);
    }

    if chunks.iter().any(|chunk| chunk.change_context.as_deref()
        .is_some_and(|context| parser::form_arguments(context, parser::COUNTED_REPLACE_FORM).is_some()))
    {
        return counted_replace::edit(
            path, original_contents, source.source_hash(), chunks, materialize,
            &mut source.counted_work.borrow_mut(),
        ).map_err(|error| {
            // A refused shared guard diagnoses a source revision, not an
            // individual literal. Keep its bounded current source for recovery
            // but omit chunk-specific expected lines, which are already in the
            // request and would prevent preflight from coalescing the evidence.
            match error {
                ApplyPatchError::RevisionGuardMismatch(mut message) => {
                    let current = bounded_expected_lines(original_contents.lines());
                    let _ = write!(message, "{}", leading_source_excerpt(&current));
                    ApplyPatchError::RevisionGuardMismatch(message)
                }
                error => explain_rejection(error),
            }
        });
    }

    // Match logical lines, but keep the original physical lines for untouched
    // regions so updates do not normalize their line endings.
    let (logical_lines, preserve_bom) = source.line_view(chunks);

    let path_text = path.inferred_native_path_string();
    let replacements = compute_replacements_with_hash(
        &logical_lines,
        source,
        preserve_bom,
        path,
        &path_text,
        hunk_ordinal,
        chunks,
    )?;
    Ok(materialize.then(|| materialize_line_edits(
        source,
        preserve_bom,
        replacements.iter().map(|(start, old_len, lines)| (*start, *old_len, lines.as_slice())),
    )))
}

pub(super) fn check_independent_chunk(
    path: &PathUri,
    source: &PreparedSource<'_>,
    chunks: &[UpdateFileChunk],
    hunk_ordinal: Option<usize>,
) -> Result<(), ApplyPatchError> {
    edit_from_prepared(path, source, chunks, hunk_ordinal, false).map(drop)
}

fn line_ending(line: &str) -> Option<&'static str> {
    if line.ends_with("\r\n") { Some("\r\n") }
    else if line.ends_with('\n') { Some("\n") }
    else { None }
}

fn replacement_newline(
    lines: &[impl AsRef<str>], fallback: &'static str, start: usize, old_len: usize, index: usize,
) -> &'static str {
    let donor = if old_len > 0 {
        Some(start + index.min(old_len - 1))
    } else if start < lines.len() {
        Some(start)
    } else {
        start.checked_sub(1)
    };
    donor.and_then(|index| line_ending(lines[index].as_ref())).unwrap_or(fallback)
}

/// Emit in original coordinates without moving or cloning unchanged suffixes.
fn materialize_line_edits<'a>(
    source: &PreparedSource<'_>,
    preserve_bom: bool,
    replacements: impl Iterator<Item = (usize, usize, &'a [String])>,
) -> String {
    let original = source.contents;
    let physical = &source.lines().physical;
    let mut result = String::with_capacity(original.len());
    // At an unterminated EOF the nearest available donor is the
    // penultimate line, not necessarily the first newline in a mixed file.
    let fallback = physical.len().checked_sub(2)
        .and_then(|index| line_ending(physical[index]))
        .unwrap_or_else(|| source.newline());
    let mut replacements = replacements.peekable();
    let supplies_bom = replacements.peek().is_some_and(|(start, _, lines)| {
        *start == 0 && lines.first().is_some_and(|line| line.starts_with('\u{feff}'))
    });
    if preserve_bom && !supplies_bom {
        result.push('\u{feff}');
    }
    let mut previous_line = false;
    let mut generated_ending_len = 0;
    let mut append = |line: &str, ending: &str| {
        if previous_line && !result.ends_with('\n') {
            result.push_str(fallback);
        }
        result.push_str(line);
        result.push_str(ending);
        previous_line = true;
        generated_ending_len = ending.len();
    };
    let kept = |index: usize| {
        let line = physical[index];
        if index == 0 && preserve_bom {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line
        }
    };
    let mut cursor = 0;
    for (start, old_len, lines) in replacements {
        for index in cursor..start {
            append(kept(index), "");
        }
        for (index, line) in lines.iter().enumerate() {
            append(line, replacement_newline(physical, fallback, start, old_len, index));
        }
        cursor = start + old_len;
    }
    for index in cursor..physical.len() {
        append(kept(index), "");
    }
    if generated_ending_len != 0 && !original.is_empty() && !original.ends_with('\n') {
        // Strip only the separator we added, not a literal trailing CR.
        result.truncate(result.len() - generated_ending_len);
    }
    result
}
