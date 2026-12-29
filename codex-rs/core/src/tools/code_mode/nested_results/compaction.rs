use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

const RESULT_ALREADY_EMITTED: &str =
    "Exact result appears earlier in this cell output and its canonical artifact; do not replay the call.";
const EMITTED_JSON_STRING_SOURCE: &str =
    "UTF-8 input_text cell content items joined with LF; omit non-text items, the script wrapper header, and this recovery directory. Slice start_byte..start_byte+encoded_bytes and JSON-decode the string.";
const EMITTED_PREFIX_SOURCE: &str =
    "UTF-8 input_text cell content items joined with LF; omit non-text items, Script failed wrapper header, and this recovery directory. Slice start_byte..start_byte+canonical_bytes, verify SHA-256, then append suffix.";


/// Reference only complete source bodies already present in one admitted item.
/// Metadata and unprinted siblings remain explicit; raw JS and canonical nested
/// receipts are unchanged. Short bodies cost less than a reference.
pub(in crate::tools::code_mode) fn compact_emitted_native_read(entry: &JsonValue, emitted: &[&str]) -> Option<JsonValue> {
    if entry["failed"] != false
        || !entry["tool_name"].as_str().is_some_and(codex_code_mode::is_read_name)
    {
        return None;
    }
    let result = entry.pointer("/outcome/result")?;
    if result["complete"] != true || emitted.is_empty() {
        return None;
    }
    // Preserve the existing smaller whole-result reference when exact JSON
    // was printed (for example an unregistered clone of the native packet).
    let serialized = result.to_string();
    if emitted.iter().any(|item| item.contains(&serialized)) {
        return None;
    }
    let mut presentation = result.clone();
    let mut changed = false;
    for row in presentation.get_mut("results")?.as_array_mut()? {
        if !codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row) {
            continue;
        }
        changed |= compact_emitted_source_text(row, emitted);
        if row["selector"]["kind"] == "search"
            && let Some(ranges) = row.pointer_mut("/value/hydrated_ranges").and_then(JsonValue::as_array_mut)
        {
            for range in ranges {
                changed |= compact_emitted_source_text(range, emitted);
            }
        }
    }
    changed.then_some(presentation)
}

fn compact_emitted_source_text(row: &mut JsonValue, emitted: &[&str]) -> bool {
    let Some(text) = row.get("text").and_then(JsonValue::as_str) else { return false; };
    if text.len() < 256 {
        return false;
    }
    let found = emitted.iter().any(|item| item.contains(text))
        || serde_json::to_string(text).is_ok_and(|escaped| {
            emitted.iter().any(|item| item.contains(&escaped[1..escaped.len() - 1]))
        });
    if !found {
        return false;
    }
    let reference = serde_json::json!({
        "already_emitted_in_cell": true,
        "canonical_bytes": text.len(),
        "canonical_sha256": hex::encode(Sha256::digest(text.as_bytes())),
    });
    let Some(row) = row.as_object_mut() else { return false; };
    row.remove("text");
    row.insert("text_reference".into(), reference);
    true
}

/// Keep an index entry, not a second copy, of a settled successful result.
/// A result naming its own complete retained artifact becomes that artifact
/// reference whether or not the script printed it: text()-rendered bodies and
/// store()d results never contain the exact JSON, so failed cells re-embedded
/// such read_file bodies verbatim. Any other result is referenced only when
/// its exact JSON was printed; that output remains in the canonical cell artifact.
pub(in crate::tools::code_mode) fn compact_emitted_packet_recovery(
    entry: &mut JsonValue,
    emitted: &str,
) -> Option<JsonValue> {
    // This bit is attached to the owner envelope, never read from tool JSON.
    let native_artifact_read = entry
        .as_object_mut()
        .and_then(|entry| entry.remove("native_artifact_read"))
        .is_some_and(|value| value == true);
    if entry["failed"] != false {
        return None;
    }
    let result = entry.pointer("/outcome/result")?;
    if native_artifact_read
        && let Some(reference) = retained_artifact_reference(result)
    {
        entry["outcome"] = reference;
        return None;
    }
    if emitted.is_empty() {
        return None;
    }
    let serialized = result.to_string();
    if serialized.len() >= 32 && emitted.contains(&serialized) {
        entry["outcome"] = serde_json::json!({
            "already_emitted_in_cell": true,
            "canonical_sha256": hex::encode(Sha256::digest(serialized.as_bytes())),
            "canonical_bytes": serialized.len(),
            "notice": RESULT_ALREADY_EMITTED,
        });
    } else if entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_launch_name)
        && result["process_exited"] == true
        && result["exit_code"] == 0
        && result.get("session_id").is_none_or(JsonValue::is_null)
    {
        // Preserve the existing native recovery representation: exact raw
        // prefixes and a lossless suffix, with every control field unchanged.
        let mut presentation = result.clone();
        for field in ["stdout", "stderr", "output"] {
            let Some(body) = presentation[field].as_str() else { continue; };
            if body.len() < 512 { continue; }
            let probe_end = body.ceil_char_boundary(256);
            let Some(start) = emitted.find(&body[..probe_end]) else { continue; };
            let available = &emitted[start..];
            let length = body.floor_char_boundary(body.bytes().zip(available.bytes())
                .take_while(|(left, right)| left == right).count());
            let projected = emitted_command_prefix(start, &body[..length], &body[length..]);
            if projected.to_string().len() < serde_json::to_string(body).map_or(0, |s| s.len()) {
                presentation[field] = projected;
            }
        }
        // Keep the unmodified receipt for the existing artifact owner if
        // a partially printed stream would still inline a bulky suffix.
        if ["stdout", "stderr", "output"].iter().any(|key| {
            presentation[*key]["suffix"].as_str()
                .is_some_and(|suffix| suffix.len() as u64 > super::INLINE_RECOVERY_BYTES)
        }) {
            return Some(std::mem::replace(&mut entry["outcome"]["result"], presentation));
        }
        entry["outcome"]["result"] = presentation;
    }
    None
}

/// JSON escaping is a display concern. The canonical directory keeps its
/// native strings/raw-prefix protocol for existing artifact consumers.
pub(in crate::tools::code_mode) fn compact_escaped_command_display(entry: &mut JsonValue, emitted: &str) -> bool {
    if emitted.is_empty()
        || entry["failed"] != false
        || !entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
    {
        return false;
    }
    let Some(result) = entry.pointer_mut("/outcome/result") else { return false; };
    let mut compacted = false;
    for field in ["stdout", "stderr", "output"] {
        let Some(body) = result[field].as_str().filter(|body| body.len() >= 512) else {
            continue;
        };
        let Ok(escaped) = serde_json::to_string(body) else { continue };
        let projected = if let Some(start) = exact_emitted_offset(body, emitted) {
            emitted_command_prefix(start, body, "")
        } else if let Some(start) = exact_emitted_offset(&escaped, emitted) {
            // Include the quotes. Decode before checking the original body.
            serde_json::json!({
                "emitted_json_string": {
                    "source": "earlier_cell_output_utf8",
                    "source_definition": EMITTED_JSON_STRING_SOURCE,
                    "start_byte": start,
                    "encoded_bytes": escaped.len(),
                    "canonical_bytes": body.len(),
                    "canonical_sha256": hex::encode(Sha256::digest(body.as_bytes())),
                },
            })
        } else {
            continue;
        };
        if projected.to_string().len() < escaped.len() {
            result[field] = projected;
            compacted = true;
        }
    }
    compacted
}

fn emitted_command_prefix(start: usize, prefix: &str, suffix: &str) -> JsonValue {
    serde_json::json!({
        "emitted_prefix": {
            "source": "earlier_cell_output_utf8",
            "source_definition": EMITTED_PREFIX_SOURCE,
            "start_byte": start,
            "canonical_bytes": prefix.len(),
            "canonical_sha256": hex::encode(Sha256::digest(prefix.as_bytes())),
        },
        "suffix": suffix,
    })
}

fn exact_emitted_offset(expected: &str, emitted: &str) -> Option<usize> {
    if expected.len() < 32 {
        return None;
    }
    let probe = &expected[..expected.floor_char_boundary(32)];
    emitted.match_indices(probe).take(32).find_map(|(start, _)| {
        (emitted.as_bytes().get(start..start.saturating_add(expected.len()))
            == Some(expected.as_bytes())).then_some(start)
    })
}

/// Compact routine launch metadata and exact stream copies only in a
/// completed failure's display. The canonical directory retains both.
pub(in crate::tools::code_mode) fn compact_exact_failed_command_streams(entry: &mut JsonValue) -> bool {
    if entry["failed"] != true
        || !entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
    {
        return false;
    }
    let Some(result) = entry
        .pointer_mut("/outcome/result")
        .and_then(JsonValue::as_object_mut)
    else {
        return false;
    };
    if result.get("execution_state").and_then(JsonValue::as_str)
        != Some(codex_code_mode::command_outcome::ExecutionState::Exited.as_str())
        || !result
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .is_some_and(|code| code != 0)
        || !["process_exited", "output_drained", "output_complete", "streams_complete"]
            .iter()
            .all(|field| result.get(*field) == Some(&JsonValue::Bool(true)))
        || result.get("session_id").is_some_and(|value| !value.is_null())
        || result.contains_key("stream_utf8_byte_ranges_in_output")
        || result.contains_key("stream_utf8_byte_ranges_in_output_expand_lf_to_crlf")
    {
        return false;
    }
    // The full environment stays in the canonical directory. Apply the
    // same conservative launch classification as a directly printed receipt.
    let mut compacted = false;
    for key in codex_code_mode::SCRIPT_ONLY_COMMAND_FACTS {
        compacted |= result.shift_remove(key).is_some();
    }
    if let Some(receipt) = result.get_mut("environment_receipt")
        && let Some(projection) = codex_code_mode::routine_launch_receipt(receipt)
        && projection.to_string().len() < receipt.to_string().len()
    {
        *receipt = projection;
        compacted = true;
    }
    let (Some(output), Some(stdout), Some(stderr)) = (
        result.get("output").and_then(JsonValue::as_str),
        result.get("stdout").and_then(JsonValue::as_str),
        result.get("stderr").and_then(JsonValue::as_str),
    ) else {
        return compacted;
    };
    const MIN_STREAM_BYTES: usize = 256;
    if output.len() < MIN_STREAM_BYTES {
        return compacted;
    }
    let (stdout_range, stderr_range) = if output.strip_prefix(stdout) == Some(stderr) {
        (Some([0, stdout.len()]), Some([stdout.len(), output.len()]))
    } else if output.strip_prefix(stderr) == Some(stdout) {
        (Some([stderr.len(), output.len()]), Some([0, stderr.len()]))
    } else {
        // A range reconstructs the stream's bytes, not its position in the
        // process's write order. Keep non-reconstructible streams keyed.
        let exact_range = |stream: &str| {
            (stream.len() >= MIN_STREAM_BYTES)
                .then(|| output.find(stream))
                .flatten()
                .map(|start| [start, start + stream.len()])
        };
        // Keep the established two-range encoding a partition of the display.
        // Otherwise retain the other stream verbatim and share the larger copy.
        match (exact_range(stdout), exact_range(stderr)) {
            (Some(_), Some(stderr_range)) if stderr.len() > stdout.len() => {
                (None, Some(stderr_range))
            }
            (Some(stdout_range), _) => (Some(stdout_range), None),
            (None, stderr_range) => (None, stderr_range),
        }
    };
    let mut ranges = serde_json::Map::new();
    let mut crlf_ranges = serde_json::Map::new();
    for (name, stream, range) in [("stdout", stdout, stdout_range), ("stderr", stderr, stderr_range)] {
        if let Some(range) = range {
            ranges.insert(name.to_owned(), serde_json::json!(range));
        } else if stream.len() >= MIN_STREAM_BYTES && stream.contains("\r\n") {
            // Windows command displays normalize CRLF. Only reference a slice
            // if expanding every LF in it reproduces the exact keyed stream.
            let normalized = stream.replace("\r\n", "\n");
            if normalized.split('\n').eq(stream.split("\r\n"))
                && let Some(start) = output.find(&normalized)
            {
                crlf_ranges.insert(name.to_owned(), serde_json::json!([start, start + normalized.len()]));
            }
        }
    }
    if ranges.is_empty() && crlf_ranges.is_empty() {
        return compacted;
    }
    for name in ranges.keys().chain(crlf_ranges.keys()) {
        result.shift_remove(name);
    }
    if !ranges.is_empty() {
        result.insert("stream_utf8_byte_ranges_in_output".into(), JsonValue::Object(ranges));
    }
    if !crlf_ranges.is_empty() {
        result.insert("stream_utf8_byte_ranges_in_output_expand_lf_to_crlf".into(), JsonValue::Object(crlf_ranges));
    }
    true
}

pub(in crate::tools::code_mode) fn is_complete_text_read(result: &JsonValue) -> bool {
    result["source_sha256"].is_string()
        && result["complete"] == true
        && result["file_complete"] == true
        && result["results"].as_array().is_some_and(|rows| {
            !rows.is_empty() && rows.iter().all(|row| {
                codex_tool_artifacts::ToolOutputSelectorResult::is_complete_row(row) && row["text"].is_string()
            })
        })
}

pub(in crate::tools::code_mode) fn is_complete_structured_read(result: &JsonValue) -> bool {
    result["source_sha256"].is_string()
        && result["complete"] == true
        && result["results"].as_array().is_some_and(|rows| {
            !rows.is_empty() && rows.iter().all(|row| {
                row["selector"]["kind"] == "structured" && row["complete"] == true
            })
        })
}

/// The recovery route of a result whose own retained artifact holds its bytes.
/// An explicitly incomplete retention cannot stand in for the result.
fn retained_artifact_reference(result: &JsonValue) -> Option<JsonValue> {
    let artifact_id = result
        .get("artifact_id")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.is_empty())?;
    if result["retained_artifact_complete"] != true {
        return None;
    }
    // A locator alone is not a callable recovery recipe. Reuse the producer's
    // exact selectors: command logs support lines, not arbitrary byte ranges,
    // and a selected source read need not authorize recovering the whole file.
    let results = result.get("results")?.as_array()?;
    if results.is_empty()
        || results.len() > crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS
    {
        return None;
    }
    let selectors = results
        .iter()
        .map(|result| {
            serde_json::from_value::<crate::tools::command_output_artifact::ToolOutputSelector>(
                result.get("selector")?.clone(),
            )
            .ok()
        })
        .collect::<Option<Vec<_>>>()?;
    let mut reference = serde_json::json!({
        "artifact_id": artifact_id,
        "recovery": crate::tools::command_output_artifact::recovery_recipe(artifact_id, selectors),
    });
    // A descendant's artifact stays in that descendant's store. Compacting
    // its packet must not turn the same recovery into a current-thread lookup.
    if let Some(source_thread_id) = result.get("source_thread_id").and_then(JsonValue::as_str) {
        reference["source_thread_id"] = source_thread_id.into();
        reference["recovery"]["arguments"]["source_thread_id"] = source_thread_id.into();
    }
    if let Some(sha256) = result.get("canonical_sha256").and_then(JsonValue::as_str) {
        reference["canonical_sha256"] = sha256.into();
    }
    if let Some(bytes) = result.get("canonical_bytes").and_then(JsonValue::as_u64) {
        reference["canonical_bytes"] = bytes.into();
    }
    Some(reference)
}
