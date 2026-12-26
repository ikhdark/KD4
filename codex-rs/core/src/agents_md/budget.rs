use crate::context::UserInstructions as ContextUserInstructions;
use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use sha2::Digest;
use sha2::Sha256;
use std::io;

use super::EnvironmentProjectInstructions;
use super::INSTRUCTION_ENTRY_SEPARATOR;
use super::InstructionEntry;
use super::InstructionProvenance;
use super::LoadedAgentsMd;
use super::LoadedProjectDoc;
use super::PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES;
use super::PROJECT_DOC_OMISSION_PREFIX;
use super::ProjectDocCandidate;
use super::ProjectDocOmission;
use super::ProjectDocRead;
use super::RetainedProjectDoc;
use super::omission_recovery::RECOVERY_UNAVAILABLE;
use super::project_instruction_source_header;

const MAX_UTF8_BOUNDARY_LOOKAHEAD_BYTES: usize = 3;
/// Project source selection and rendered prompt size are separate contracts. The configured
/// source budget may be fully used, while provenance and truncation reporting receive this
/// additional, finite allowance.
const PROJECT_DOC_RENDERED_OVERHEAD_BYTES: usize = 4 * 1024;

const INVALID_UTF8_NOTICE: &str =
    "\n\n[Project documentation encoding notice: invalid UTF-8 bytes were replaced with U+FFFD; instructions may be incomplete.]";
const OMITTED_DOC_GUIDANCE: &str =
    "Before working in their scope, read applicable omitted files listed below or in the recovered manifest.";
const TRUNCATED_DOC_GUIDANCE: &str =
    "Before working in this file's scope, read the missing instructions.";
const LIVE_SOURCE_GUIDANCE: &str =
    "This reads the live source; if it changed, reread this file in full.";
const BLOCKED_RECOVERY_GUIDANCE: &str =
    "If recovery is blocked, pause only affected work and continue permitted independent work.";
const UNREAD_DOC_GUIDANCE: &str =
    "The following instruction files were found but could not be read completely. Before affected work, read the exact live files in their named environments; any cached bodies are not a fresh read.";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetainedUtf8Boundary {
    CompleteOrInvalid,
    NeedsMore(usize),
    ValidSplit(usize),
}

pub(super) fn render_project_docs(
    environment_id: &str,
    cwd: &PathUri,
    project_docs: Vec<LoadedProjectDoc>,
    max_rendered_bytes: usize,
) -> EnvironmentProjectInstructions {
    let mut remaining = max_rendered_bytes;
    let mut loaded = LoadedAgentsMd::default();
    let mut entries = Vec::new();
    let mut retained_sources = Vec::new();
    let mut omitted_documents = Vec::new();

    // Reapply the rendered budget nearest-first. Narrowing a retained prefix
    // never requires more I/O.
    let mut project_docs = project_docs.into_iter().rev();
    while let Some(LoadedProjectDoc {
        candidate,
        mut read,
    }) = project_docs.next()
    {
        let separator_bytes = usize::from(!entries.is_empty()) * INSTRUCTION_ENTRY_SEPARATOR.len();
        let source_header_bytes = ContextUserInstructions::escaped_text_len(
            &project_instruction_source_header(&candidate.path),
        );
        let Some((text, retained_bytes)) = render_project_doc_to_budget(
            &mut read,
            &candidate.path,
            environment_id,
            remaining.saturating_sub(separator_bytes + source_header_bytes),
        ) else {
            let omitted = std::iter::once(LoadedProjectDoc { candidate, read }).chain(project_docs);
            omitted_documents.extend(omitted.map(|doc| {
                ProjectDocOmission::new(environment_id, cwd, &doc.candidate.path, doc.read.original_bytes)
            }));
            // Do not let a shorter broad-file notice displace this nearer document.
            break;
        };
        let omitted_bytes = read.original_bytes.saturating_sub(retained_bytes as u64);
        if omitted_bytes > 0 {
            tracing::warn!(target: "codex_core::agents_md",
                path = %candidate.path,
                original_bytes = read.original_bytes,
                retained_bytes,
                omitted_bytes,
                "project doc exceeds remaining budget; truncation notice added"
            );
        }

        let rendered_bytes = ContextUserInstructions::escaped_text_len(&text);
        retained_sources.push(RetainedProjectDoc {
            environment_id: environment_id.to_string(),
            cwd: cwd.clone(),
            candidate: candidate.clone(),
            read,
        });
        entries.push(InstructionEntry {
            contents: text,
            provenance: InstructionProvenance::Project {
                source_path: candidate.path,
                environment_id: environment_id.to_string(),
                cwd: cwd.clone(),
            },
        });
        remaining =
            remaining.saturating_sub(rendered_bytes + separator_bytes + source_header_bytes);
    }
    entries.reverse();
    loaded.entries.extend(entries);

    EnvironmentProjectInstructions {
        loaded: (!loaded.is_empty()).then_some(loaded),
        retained_sources,
        omitted_documents,
    }
}

pub(super) const fn project_doc_rendered_max_bytes(source_bytes: usize) -> usize {
    source_bytes.saturating_add(PROJECT_DOC_RENDERED_OVERHEAD_BYTES)
}

pub(super) fn aggregate_project_doc_omission_notice(documents: &[ProjectDocOmission]) -> String {
    let (notice, overflow) = project_doc_omission_notice(documents, "");
    if overflow {
        project_doc_omission_notice(documents, RECOVERY_UNAVAILABLE).0
    } else {
        notice
    }
}

pub(super) fn project_doc_omission_notice(documents: &[ProjectDocOmission], recovery: &str) -> (String, bool) {
    let source_bytes = documents
        .iter()
        .map(|document| document.source_bytes)
        .fold(0u64, u64::saturating_add);
    let manifest = serde_json::to_vec(documents).unwrap_or_default();
    let manifest_sha256 = hex::encode(Sha256::digest(&manifest));
    let notice = format!(
        "{PROJECT_DOC_OMISSION_PREFIX} count={} bytes={} manifest_sha256={}. {OMITTED_DOC_GUIDANCE} {BLOCKED_RECOVERY_GUIDANCE}",
        documents.len(),
        source_bytes,
        manifest_sha256,
    );
    project_doc_path_rows(notice, documents, recovery, "omitted")
}

pub(super) fn project_doc_read_failure_notice(
    documents: &[ProjectDocOmission],
    recovery: &str,
) -> (String, bool) {
    let notice = format!("{UNREAD_DOC_GUIDANCE} {BLOCKED_RECOVERY_GUIDANCE}");
    project_doc_path_rows(notice, documents, recovery, "unread")
}

fn project_doc_path_rows(
    mut notice: String,
    documents: &[ProjectDocOmission],
    recovery: &str,
    label: &str,
) -> (String, bool) {
    let mut displayed = 0;
    for document in documents {
        let row = format!(
            "\n{}",
            serde_json::json!({"environment_id":document.environment_id,"path":document.path})
                .to_string()
                .replace('<', "\\u003c")
                .replace('>', "\\u003e")
        );
        // Reserve a bounded overflow count plus the executable recovery call.
        if ContextUserInstructions::escaped_text_len(&notice)
            + ContextUserInstructions::escaped_text_len(&row)
            + ContextUserInstructions::escaped_text_len(recovery)
            + 80
            + INSTRUCTION_ENTRY_SEPARATOR.len()
            > PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES
        {
            break;
        }
        notice.push_str(&row);
        displayed += 1;
    }
    let overflow = displayed < documents.len();
    if overflow {
        notice.push_str(&format!(
            "\nAdditional {label} paths: {}.",
            documents.len() - displayed
        ));
        notice.push_str(recovery);
    }
    (notice, overflow)
}

fn render_project_doc_to_budget(
    read: &mut ProjectDocRead,
    path: &PathUri,
    environment_id: &str,
    max_bytes: usize,
) -> Option<(String, usize)> {
    fn render(
        raw: &[u8],
        original_bytes: u64,
        path: &PathUri,
        environment_id: &str,
    ) -> String {
        let decoded = String::from_utf8_lossy(raw);
        let invalid_utf8 = matches!(decoded, std::borrow::Cow::Owned(_));
        let mut text = decoded.into_owned();
        if invalid_utf8 {
            text.push_str(INVALID_UTF8_NOTICE);
        }
        if original_bytes > raw.len() as u64 {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&project_doc_truncation_notice(
                path, environment_id, original_bytes, raw.len(), invalid_utf8,
            ));
        }
        text
    }

    let raw = &read.retained_data;
    let limit = raw.len().min(max_bytes);
    let candidate = |probe| {
        let bytes = retained_project_doc_bytes(raw, probe);
        let text = render(&raw[..bytes], read.original_bytes, path, environment_id);
        (bytes, text)
    };
    // Full content has no omission notice and may fit even immediately above
    // a partial prefix that would not. Check that boundary separately.
    let (last_bytes, last_text) = candidate(limit);
    if ContextUserInstructions::escaped_text_len(&last_text) <= max_bytes {
        read.retained_data.truncate(last_bytes);
        return Some((last_text, last_bytes));
    }

    let mut lo = 0;
    let mut hi = limit;
    let mut best = None;
    while lo < hi {
        let middle = lo + (hi - lo) / 2;
        let (bytes, text) = candidate(middle);
        if ContextUserInstructions::escaped_text_len(&text) <= max_bytes {
            best = Some((text, bytes));
            lo = middle + 1;
        } else {
            hi = middle;
        }
    }
    if let Some((_, bytes)) = &best {
        read.retained_data.truncate(*bytes);
    }
    best
}

pub(super) fn truncate_project_doc_to_budget(project_doc: &mut ProjectDocRead, max_bytes: usize) {
    let retained_bytes = retained_project_doc_bytes(&project_doc.retained_data, max_bytes);
    project_doc.retained_data.truncate(retained_bytes);
}

fn retained_project_doc_bytes(retained_data: &[u8], max_bytes: usize) -> usize {
    if retained_data.len() <= max_bytes {
        return retained_data.len();
    }
    let lookahead_end = max_bytes
        .saturating_add(MAX_UTF8_BOUNDARY_LOOKAHEAD_BYTES)
        .min(retained_data.len());
    match classify_retained_utf8_boundary(
        &retained_data[..max_bytes],
        &retained_data[max_bytes..lookahead_end],
    ) {
        RetainedUtf8Boundary::ValidSplit(valid_up_to) => valid_up_to,
        RetainedUtf8Boundary::CompleteOrInvalid | RetainedUtf8Boundary::NeedsMore(_) => max_bytes,
    }
}

pub(super) async fn read_project_doc(
    fs: &dyn ExecutorFileSystem,
    candidate: &ProjectDocCandidate,
    max_bytes: usize,
) -> io::Result<Option<ProjectDocRead>> {
    let mut stream = match fs.read_file_stream(&candidate.path).await {
        Ok(stream) => stream,
        Err(err) => return Err(err),
    };
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut retained_data = Vec::new();
    let mut observed_bytes = 0_u64;
    let mut pending_utf8 = Vec::with_capacity(4);
    let mut boundary_lookahead = Vec::with_capacity(MAX_UTF8_BOUNDARY_LOOKAHEAD_BYTES);
    let mut utf8_boundary_truncation = None;
    let mut has_non_whitespace = false;
    let mut reached_eof = false;

    loop {
        let Some(chunk) = stream.next().await else {
            reached_eof = true;
            break;
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => return Err(err),
        };
        observed_bytes = observed_bytes.saturating_add(chunk.len() as u64);

        let retain = max_bytes
            .saturating_sub(retained_data.len())
            .min(chunk.len());
        retained_data.extend_from_slice(&chunk[..retain]);
        let mut retained_utf8_boundary = RetainedUtf8Boundary::CompleteOrInvalid;
        if retained_data.len() == max_bytes {
            // A retained prefix can end up to three bytes short of a complete code point. Trim
            // only when bounded lookahead proves a valid split; invalid bytes stay lossy-visible.
            retained_utf8_boundary =
                classify_retained_utf8_boundary(&retained_data, &boundary_lookahead);
            if let RetainedUtf8Boundary::NeedsMore(needed) = retained_utf8_boundary {
                let available = &chunk[retain..];
                let take = needed.min(available.len());
                boundary_lookahead.extend_from_slice(&available[..take]);
                retained_utf8_boundary =
                    classify_retained_utf8_boundary(&retained_data, &boundary_lookahead);
            }
            utf8_boundary_truncation = match retained_utf8_boundary {
                RetainedUtf8Boundary::ValidSplit(valid_up_to) => Some(valid_up_to),
                RetainedUtf8Boundary::CompleteOrInvalid | RetainedUtf8Boundary::NeedsMore(_) => {
                    None
                }
            };
        }
        if !has_non_whitespace {
            has_non_whitespace = chunk_has_non_whitespace(&mut pending_utf8, &chunk);
        }

        let known_oversized = candidate.size > max_bytes_u64 || observed_bytes > max_bytes_u64;
        if retained_data.len() == max_bytes
            && known_oversized
            && !matches!(retained_utf8_boundary, RetainedUtf8Boundary::NeedsMore(_))
        {
            break;
        }
    }

    if reached_eof && !has_non_whitespace && !pending_utf8.is_empty() {
        // An incomplete UTF-8 sequence is rendered lossily as U+FFFD, which is
        // non-whitespace and therefore makes the document nonempty.
        has_non_whitespace = true;
    }
    if reached_eof && !has_non_whitespace {
        return Ok(None);
    }

    let original_bytes = if reached_eof {
        observed_bytes
    } else {
        candidate.size.max(observed_bytes)
    };
    Ok(Some(ProjectDocRead {
        retained_data,
        original_bytes,
        utf8_boundary_truncation,
    }))
}

fn chunk_has_non_whitespace(pending_utf8: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let mut offset = 0;
    if let Some(&first_byte) = pending_utf8.first() {
        let expected_len = utf8_sequence_len(first_byte);
        let take = expected_len
            .saturating_sub(pending_utf8.len())
            .min(chunk.len());
        pending_utf8.extend_from_slice(&chunk[..take]);
        match std::str::from_utf8(pending_utf8) {
            Ok(text) => {
                if text.chars().any(|ch| !ch.is_whitespace()) {
                    return true;
                }
                pending_utf8.clear();
                offset = take;
            }
            Err(err) if err.error_len().is_some() => return true,
            Err(_) => return false,
        }
    }

    let remaining = &chunk[offset..];
    match std::str::from_utf8(remaining) {
        Ok(text) => text.chars().any(|ch| !ch.is_whitespace()),
        Err(err) => {
            let Ok(valid) = std::str::from_utf8(&remaining[..err.valid_up_to()]) else {
                return true;
            };
            if valid.chars().any(|ch| !ch.is_whitespace()) {
                return true;
            }
            if err.error_len().is_some() {
                return true;
            }
            pending_utf8.extend_from_slice(&remaining[err.valid_up_to()..]);
            false
        }
    }
}

fn utf8_sequence_len(first_byte: u8) -> usize {
    match first_byte {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    }
}

fn classify_retained_utf8_boundary(
    retained_data: &[u8],
    boundary_lookahead: &[u8],
) -> RetainedUtf8Boundary {
    let Err(err) = std::str::from_utf8(retained_data) else {
        return RetainedUtf8Boundary::CompleteOrInvalid;
    };
    if err.error_len().is_some() {
        return RetainedUtf8Boundary::CompleteOrInvalid;
    }

    let valid_up_to = err.valid_up_to();
    let incomplete_suffix = &retained_data[valid_up_to..];
    let Some(&first_byte) = incomplete_suffix.first() else {
        return RetainedUtf8Boundary::CompleteOrInvalid;
    };
    let expected_len = utf8_sequence_len(first_byte);
    let missing = expected_len.saturating_sub(incomplete_suffix.len());
    let lookahead_len = missing.min(boundary_lookahead.len());
    let boundary_len = incomplete_suffix.len() + lookahead_len;
    let mut boundary = [0_u8; 4];
    boundary[..incomplete_suffix.len()].copy_from_slice(incomplete_suffix);
    boundary[incomplete_suffix.len()..boundary_len]
        .copy_from_slice(&boundary_lookahead[..lookahead_len]);

    match std::str::from_utf8(&boundary[..boundary_len]) {
        Ok(_) if boundary_len == expected_len => RetainedUtf8Boundary::ValidSplit(valid_up_to),
        Ok(_) => RetainedUtf8Boundary::NeedsMore(expected_len - boundary_len),
        Err(err) if err.error_len().is_some() => RetainedUtf8Boundary::CompleteOrInvalid,
        Err(_) if boundary_len < expected_len => {
            RetainedUtf8Boundary::NeedsMore(expected_len - boundary_len)
        }
        Err(_) => RetainedUtf8Boundary::CompleteOrInvalid,
    }
}

fn project_doc_truncation_notice(
    source_path: &PathUri,
    environment_id: &str,
    original_bytes: u64,
    retained_bytes: usize,
    invalid_utf8: bool,
) -> String {
    let start = retained_bytes as u64;
    let omitted_bytes = original_bytes.saturating_sub(start);
    let source_path = source_path.inferred_native_path_string();
    let mut notice = format!(
        "[Project documentation truncation notice: source path: {source_path}; original byte count: {original_bytes}; retained byte count: {retained_bytes}; omitted byte count: {omitted_bytes}.]"
    );
    // Use the live read_file byte-page contract. Leave room for a tool-side
    // continuation on larger files; this is not a retained startup snapshot.
    let end = original_bytes.min(start.saturating_add(32 * 1024));
    let mut arguments = serde_json::json!({
        "path": source_path,
        "selectors": [{"kind": "bytes", "start": start, "end": end}],
    });
    if invalid_utf8 {
        arguments["encoding"] = serde_json::json!("base64");
    }
    notice.push_str(&format!(
        "\n{TRUNCATED_DOC_GUIDANCE} In environment {environment_id}, continue with read_file: {arguments}. Follow any continuation and read the remaining bytes through {original_bytes}. {LIVE_SOURCE_GUIDANCE} {BLOCKED_RECOVERY_GUIDANCE}"
    ));
    notice
}
