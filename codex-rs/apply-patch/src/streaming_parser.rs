use std::borrow::Cow;
use std::path::PathBuf;

use crate::parser::ADD_FILE_MARKER;
use crate::parser::BEGIN_PATCH_MARKER;
use crate::parser::CHANGE_CONTEXT_MARKER;
use crate::parser::DELETE_FILE_MARKER;
use crate::parser::EMPTY_CHANGE_CONTEXT_MARKER;
use crate::parser::END_PATCH_MARKER;
use crate::parser::EOF_MARKER;
use crate::parser::EXPECT_MARKER;
use crate::parser::FileRevisionGuard;
use crate::parser::GUARD_FILE_MARKER;
use crate::parser::Hunk;
use crate::parser::MAX_PATCH_INPUT_BYTES;
use crate::parser::MOVE_TO_MARKER;
use crate::parser::ParseError;
use crate::parser::UPDATE_FILE_MARKER;
use crate::parser::UpdateFileChunk;
use crate::parser::patch_input_limit_error;
use crate::SourceHashRef;

use Hunk::*;
use ParseError::*;

const ENVIRONMENT_ID_MARKER: &str = "*** Environment ID:";

fn diagnostic_excerpt(text: &str) -> Cow<'_, str> {
    const MAX_EXCERPT_BYTES: usize = 256;
    if text.len() <= MAX_EXCERPT_BYTES {
        return Cow::Borrowed(text);
    }
    let end = text.floor_char_boundary(MAX_EXCERPT_BYTES);
    Cow::Owned(format!("{}… ({} bytes total)", &text[..end], text.len()))
}

/// A finished patch's hunks, environment id and revision guards.
pub(crate) type PatchParts = (Vec<Hunk>, Option<String>, Vec<FileRevisionGuard>);

#[derive(Debug, Default, Clone)]
pub struct StreamingPatchParser {
    line_buffer: String,
    // An indented end marker in an update is also valid context. Retain it
    // and any following whitespace until more content disambiguates it.
    pending_end_marker: Option<String>,
    state: StreamingParserState,
    line_number: usize,
    input_bytes: usize,
}

#[derive(Debug, Default, Clone)]
struct StreamingParserState {
    mode: StreamingParserMode,
    hunks: Vec<Hunk>,
    environment_id: Option<String>,
    revision_guards: Vec<FileRevisionGuard>,
    pending_guard: Option<PathBuf>,
}

#[derive(Debug, Default, Clone, Copy)]
enum StreamingParserMode {
    #[default]
    NotStarted,
    StartedPatch,
    GuardFile,
    AddFile,
    // The hunk is complete; only another hunk or the end marker may follow.
    HeaderOnly,
    UpdateFile {
        hunk_line_number: usize,
    },
    EndedPatch,
}

impl StreamingPatchParser {
    pub fn environment_id(&self) -> Option<&str> {
        self.state.environment_id.as_deref()
    }

    pub fn hunks(&self) -> &[Hunk] {
        &self.state.hunks
    }

    fn ensure_update_hunk_is_not_empty(&self, line: &str) -> Result<(), ParseError> {
        if let Some(UpdateFile {
            path,
            move_path,
            chunks,
        }) = self.state.hunks.last()
        {
            if chunks.is_empty()
                && move_path.is_none()
                && let StreamingParserMode::UpdateFile { hunk_line_number } = self.state.mode
            {
                return Err(InvalidHunkError {
                    message: format!(
                        "Update file hunk for path '{}' is empty",
                        diagnostic_excerpt(&path.to_string_lossy())
                    ),
                    line_number: hunk_line_number,
                });
            }
            if chunks
                .last()
                .is_some_and(|chunk| chunk.old_lines.is_empty() && chunk.new_lines.is_empty())
            {
                if line == END_PATCH_MARKER {
                    return Err(InvalidHunkError {
                        message: "Update hunk does not contain any lines".to_string(),
                        line_number: self.line_number,
                    });
                }
                return Err(InvalidHunkError {
                    message: format!(
                        "Unexpected line found in update hunk: '{}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)",
                        diagnostic_excerpt(line)
                    ),
                    line_number: self.line_number,
                });
            }
        }
        Ok(())
    }

    fn handle_hunk_headers_and_end_patch(&mut self, trimmed: &str) -> Result<bool, ParseError> {
        if let Some(path) = trimmed.strip_prefix(GUARD_FILE_MARKER) {
            if !matches!(self.state.mode, StreamingParserMode::StartedPatch) || path.is_empty() {
                return Err(InvalidPatchError("Revision guards must name a file before any file hunks".into()));
            }
            self.state.pending_guard = Some(PathBuf::from(path));
            self.state.mode = StreamingParserMode::GuardFile;
            return Ok(true);
        }
        if matches!(self.state.mode, StreamingParserMode::StartedPatch)
            && let Some(environment_id) = trimmed.strip_prefix(ENVIRONMENT_ID_MARKER)
        {
            if !self.state.revision_guards.is_empty() {
                return Err(InvalidPatchError("Environment ID must precede revision guards".into()));
            }
            if self.state.environment_id.is_some() {
                return Err(InvalidPatchError(
                    "apply_patch environment_id cannot be specified more than once".to_string(),
                ));
            }
            let environment_id = environment_id.trim();
            if environment_id.is_empty() {
                return Err(InvalidPatchError(
                    "apply_patch environment_id cannot be empty".to_string(),
                ));
            }
            self.state.environment_id = Some(environment_id.to_string());
            return Ok(true);
        }
        if trimmed == END_PATCH_MARKER {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.mode = StreamingParserMode::EndedPatch;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(ADD_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.hunks.push(AddFile {
                path: PathBuf::from(path),
                contents: String::new(),
            });
            self.state.mode = StreamingParserMode::AddFile;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(DELETE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.hunks.push(DeleteFile {
                path: PathBuf::from(path),
            });
            self.state.mode = StreamingParserMode::HeaderOnly;
            return Ok(true);
        }
        if let Some(path) = trimmed.strip_prefix(UPDATE_FILE_MARKER) {
            self.ensure_update_hunk_is_not_empty(trimmed)?;
            self.state.hunks.push(UpdateFile {
                path: PathBuf::from(path),
                move_path: None,
                chunks: Vec::new(),
            });
            self.state.mode = StreamingParserMode::UpdateFile {
                hunk_line_number: self.line_number,
            };
            return Ok(true);
        }
        Ok(false)
    }

    /// Extend one patch, retaining its parsed hunks for borrowed access via
    /// [Self::hunks]. The cumulative byte cap also bounds any unfinished line.
    pub fn push_delta_in_place(&mut self, delta: &str) -> Result<(), ParseError> {
        // Reject the whole fragment before appending even part of it.
        if delta.len() > MAX_PATCH_INPUT_BYTES - self.input_bytes {
            return Err(patch_input_limit_error());
        }
        self.input_bytes += delta.len();
        for segment in delta.split_inclusive('\n') {
            if let Some(segment) = segment.strip_suffix('\n') {
                self.line_buffer.push_str(segment);
                let mut line = std::mem::take(&mut self.line_buffer);
                let result = self.accept_line(&line);
                line.clear();
                self.line_buffer = line;
                result?;
            } else {
                self.line_buffer.push_str(segment);
            }
        }

        Ok(())
    }

    /// Returns an owned snapshot, cloning all hunks parsed so far. Prefer
    /// [Self::push_delta_in_place] and [Self::hunks] when repeatedly feeding deltas.
    pub fn push_delta(&mut self, delta: &str) -> Result<Vec<Hunk>, ParseError> {
        self.push_delta_in_place(delta)?;
        Ok(self.hunks().to_vec())
    }

    pub fn finish_in_place(&mut self) -> Result<(), ParseError> {
        if !self.line_buffer.is_empty() {
            let line = std::mem::take(&mut self.line_buffer);
            self.accept_line(&line)?;
        }
        if self.pending_end_marker.take().is_some() {
            self.line_number += 1;
            self.handle_hunk_headers_and_end_patch(END_PATCH_MARKER)?;
        }

        if !matches!(self.state.mode, StreamingParserMode::EndedPatch) {
            return Err(InvalidPatchError(
                "The last line of the patch must be '*** End Patch'".to_string(),
            ));
        }

        Ok(())
    }

    /// Returns an owned snapshot. Use [Self::finish_in_place] and
    /// [Self::hunks] to inspect the result without cloning it.
    pub fn finish(&mut self) -> Result<Vec<Hunk>, ParseError> {
        self.finish_in_place()?;
        Ok(self.hunks().to_vec())
    }

    /// Finalize a batch parse without cloning the completed patch payload.
    pub(crate) fn into_parts(mut self) -> Result<PatchParts, ParseError> {
        self.finish_in_place()?;
        Ok((self.state.hunks, self.state.environment_id, self.state.revision_guards))
    }

    fn accept_line(&mut self, line: &str) -> Result<(), ParseError> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(pending) = &mut self.pending_end_marker
            && line.trim().is_empty()
        {
            pending.push_str(line);
            pending.push('\n');
            return Ok(());
        }
        if let Some(pending) = self.pending_end_marker.take() {
            // A later nonblank line means the pending line was not the patch
            // boundary. Replay the context and whitespace with their original
            // contents and line numbers before considering the current line.
            for deferred in pending.split_terminator('\n') {
                self.line_number += 1;
                self.process_line(deferred)?;
            }
        }
        if matches!(self.state.mode, StreamingParserMode::UpdateFile { .. })
            && line.trim_end() != END_PATCH_MARKER
            && line.trim() == END_PATCH_MARKER
        {
            let mut pending = line.to_owned();
            pending.push('\n');
            self.pending_end_marker = Some(pending);
            return Ok(());
        }
        self.line_number += 1;
        self.process_line(line)
    }

    fn process_line(&mut self, line: &str) -> Result<(), ParseError> {
        let trimmed = line.trim();
        match self.state.mode {
            StreamingParserMode::NotStarted => {
                if trimmed == BEGIN_PATCH_MARKER {
                    self.state.mode = StreamingParserMode::StartedPatch;
                    return Ok(());
                }
                Err(InvalidPatchError(
                    "The first line of the patch must be '*** Begin Patch'".to_string(),
                ))
            }
            StreamingParserMode::GuardFile => {
                let expected = trimmed.strip_prefix(EXPECT_MARKER).ok_or_else(||
                    InvalidPatchError(format!("Guard File must be followed by *** Expect: {} or *** Expect: absent", SourceHashRef::FORM)))?;
                let expected_sha256 = if expected == "absent" {
                    None
                } else if let Some(hash) = expected.strip_prefix("sha256:") {
                    Some(SourceHashRef::parse(hash).map_err(|error| InvalidPatchError(format!("Revision guard: {error}, or absent")))?)
                } else {
                    return Err(InvalidPatchError(format!("Revision guard requires {} or absent", SourceHashRef::FORM)));
                };
                let path = self.state.pending_guard.take().ok_or_else(||
                    InvalidPatchError("Revision guard is missing its path".into()))?;
                self.state.revision_guards.push(FileRevisionGuard { path, expected_sha256 });
                self.state.mode = StreamingParserMode::StartedPatch;
                Ok(())
            }
            StreamingParserMode::StartedPatch => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'",
                        diagnostic_excerpt(trimmed)
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::AddFile => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                if let Some(encoded) = line.strip_prefix("@@ codex-text ")
                    && let Some(AddFile { contents, .. }) = self.state.hunks.last_mut()
                    && contents.is_empty()
                {
                    *contents = serde_json::from_str::<String>(encoded).map_err(|err| InvalidHunkError {
                        message: format!("codex-text requires one JSON string: {err}"),
                        line_number: self.line_number,
                    })?;
                    self.state.mode = StreamingParserMode::HeaderOnly;
                    return Ok(());
                }
                if let Some(line_to_add) = line.strip_prefix('+')
                    && let Some(AddFile { contents, .. }) = self.state.hunks.last_mut()
                {
                    contents.push_str(line_to_add);
                    contents.push('\n');
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'",
                        diagnostic_excerpt(trimmed)
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::HeaderOnly => {
                if self.handle_hunk_headers_and_end_patch(trimmed)? {
                    return Ok(());
                }
                Err(InvalidHunkError {
                    message: format!(
                        "'{}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'",
                        diagnostic_excerpt(trimmed)
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::UpdateFile { .. } => {
                let update_line = line.trim_end();
                if self.handle_hunk_headers_and_end_patch(update_line)? {
                    return Ok(());
                }

                if let Some(UpdateFile {
                    move_path, chunks, ..
                }) = self.state.hunks.last_mut()
                {
                    if chunks.last().is_some_and(|chunk| chunk.is_end_of_file) {
                        if update_line.is_empty() {
                            return Ok(());
                        }
                        if update_line != EMPTY_CHANGE_CONTEXT_MARKER
                            && !update_line.starts_with(CHANGE_CONTEXT_MARKER)
                        {
                            return Err(InvalidHunkError {
                                message: format!(
                                    "Expected update hunk to start with a @@ context marker, got: '{}'",
                                    diagnostic_excerpt(line)
                                ),
                                line_number: self.line_number,
                            });
                        }
                    }

                    if chunks.is_empty()
                        && move_path.is_none()
                        && let Some(move_to_path) = update_line.strip_prefix(MOVE_TO_MARKER)
                    {
                        *move_path = Some(PathBuf::from(move_to_path));
                        return Ok(());
                    }

                    if (update_line == EMPTY_CHANGE_CONTEXT_MARKER
                        || update_line.starts_with(CHANGE_CONTEXT_MARKER))
                        && chunks.last().is_some_and(|chunk| {
                            chunk.old_lines.is_empty() && chunk.new_lines.is_empty()
                        })
                    {
                        return Err(InvalidHunkError {
                            message: format!(
                                "Unexpected line found in update hunk: '{}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)",
                                diagnostic_excerpt(line)
                            ),
                            line_number: self.line_number,
                        });
                    }

                    if update_line == EMPTY_CHANGE_CONTEXT_MARKER {
                        chunks.push(UpdateFileChunk {
                            change_context: None,
                            old_lines: Vec::new(),
                            new_lines: Vec::new(),
                            is_end_of_file: false,
                            line_kinds: Vec::new(),
                        });
                        return Ok(());
                    }

                    if let Some(change_context) = update_line.strip_prefix(CHANGE_CONTEXT_MARKER) {
                        chunks.push(UpdateFileChunk {
                            change_context: Some(change_context.to_string()),
                            old_lines: Vec::new(),
                            new_lines: Vec::new(),
                            is_end_of_file: false,
                            line_kinds: Vec::new(),
                        });
                        return Ok(());
                    }

                    if update_line == EOF_MARKER {
                        let Some(chunk) = chunks.last_mut().filter(|chunk| {
                            !chunk.old_lines.is_empty() || !chunk.new_lines.is_empty()
                        }) else {
                            return Err(InvalidHunkError {
                                message: "'*** End of File' requires a preceding nonempty update chunk".to_string(),
                                line_number: self.line_number,
                            });
                        };
                        chunk.is_end_of_file = true;
                        return Ok(());
                    }

                    if line.is_empty() {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk {
                                change_context: None,
                                old_lines: Vec::new(),
                                new_lines: Vec::new(),
                                is_end_of_file: false,
                                line_kinds: Vec::new(),
                            });
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.line_kinds.push(crate::parser::UpdateLineKind::BareBlank);
                            chunk.old_lines.push(String::new());
                            chunk.new_lines.push(String::new());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_add) = line.strip_prefix(' ') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk {
                                change_context: None,
                                old_lines: Vec::new(),
                                new_lines: Vec::new(),
                                is_end_of_file: false,
                                line_kinds: Vec::new(),
                            });
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.line_kinds.push(crate::parser::UpdateLineKind::Context);
                            chunk.old_lines.push(line_to_add.to_string());
                            chunk.new_lines.push(line_to_add.to_string());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_add) = line.strip_prefix('+') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk {
                                change_context: None,
                                old_lines: Vec::new(),
                                new_lines: Vec::new(),
                                is_end_of_file: false,
                                line_kinds: Vec::new(),
                            });
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.line_kinds.push(crate::parser::UpdateLineKind::Add);
                            chunk.new_lines.push(line_to_add.to_string());
                        }
                        return Ok(());
                    }

                    if let Some(line_to_remove) = line.strip_prefix('-') {
                        if chunks.is_empty() {
                            chunks.push(UpdateFileChunk {
                                change_context: None,
                                old_lines: Vec::new(),
                                new_lines: Vec::new(),
                                is_end_of_file: false,
                                line_kinds: Vec::new(),
                            });
                        }
                        if let Some(chunk) = chunks.last_mut() {
                            chunk.line_kinds.push(crate::parser::UpdateLineKind::Remove);
                            chunk.old_lines.push(line_to_remove.to_string());
                        }
                        return Ok(());
                    }

                    if chunks.last().is_some_and(|chunk| {
                        !chunk.old_lines.is_empty() || !chunk.new_lines.is_empty()
                    }) {
                        return Err(InvalidHunkError {
                            message: format!(
                                "Expected update hunk to start with a @@ context marker, got: '{}'",
                                diagnostic_excerpt(line)
                            ),
                            line_number: self.line_number,
                        });
                    }
                }
                Err(InvalidHunkError {
                    message: format!(
                        "Unexpected line found in update hunk: '{}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)",
                        diagnostic_excerpt(line)
                    ),
                    line_number: self.line_number,
                })
            }
            StreamingParserMode::EndedPatch => {
                if trimmed.is_empty() {
                    Ok(())
                } else {
                    Err(InvalidPatchError(
                        "The last line of the patch must be '*** End Patch'".to_string(),
                    ))
                }
            }
        }
    }
}
