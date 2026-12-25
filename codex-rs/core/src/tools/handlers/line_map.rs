use crate::FunctionCallError;
use crate::tools::command_output_artifact::line_mapping::LineMappingStatus;
use crate::tools::command_output_artifact::line_mapping::MAX_REQUEST_LINES;
use crate::tools::command_output_artifact::line_mapping::map_lines;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::context::deliver_exact_or_retain;
use crate::tools::context::ensure_exact_model_delivery;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

const LINE_MAP_HASH_DESCRIPTION: &str =
    "Exact canonical_sha256 of the retained source bytes (decoded UTF-8 for UTF-16 reads), not a preview/excerpt hash.";
const LINE_MAP_DESCRIPTION: &str =
    "Secondary, read-only line alignment between two complete authenticated retained UTF-8 artifacts from this thread. Requires exact before/after canonical SHA-256 hashes; rejects mismatches, gaps, incomplete/legacy captures and invalid UTF-8. Request an inclusive 1-based BEFORE range of at most 1000 lines; each source is limited to 1 MiB/20000 lines. LF-only coordinates preserve CRLF, lone CR and final-terminator bytes. A unique exact equal line in the ordered diff is mapped; duplicates or equal text outside that alignment are ambiguous; deleted/replaced text is unmapped. Only mapped entries have after_line. Oversized direct maps may use lossless mapping_ranges (line_count consecutive lines from before_start and after_start, or a null target), or return an exact retained-result receipt. This is textual correspondence, NOT semantic identity or reliable moved-code detection: even mapped text may have moved or changed meaning. Never relocate edits/findings or transfer read coverage using this alone; inspect the target snapshot. Hashes bind only these historical bytes, not current filesystem freshness. Diff work is time-bounded and may conservatively leave more lines unmapped. Does not rerun producers, change files or grant source-inspection credit.";
const LINE_MAP_BEFORE_ARTIFACT_ID_DESCRIPTION: &str = "Thread-owned retained before snapshot UUID.";
const LINE_MAP_AFTER_ARTIFACT_ID_DESCRIPTION: &str = "Thread-owned retained after snapshot UUID.";
const LINE_MAP_START_LINE_DESCRIPTION: &str = "First before line, inclusive.";
const LINE_MAP_END_LINE_DESCRIPTION: &str =
    "Last before line, inclusive; at most 1000 lines and no past-EOF clipping.";

pub(crate) struct LineMapHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    before_artifact_id: String,
    after_artifact_id: String,
    before_sha256: String,
    after_sha256: String,
    start_line: usize,
    end_line: usize,
}

impl ToolExecutor<ToolInvocation> for LineMapHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("line_map")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let source = json!({
            "type":"object", "additionalProperties":false,
            "properties": {
                "artifact_id":{"type":"string"}, "canonical_sha256":{"type":"string"},
                "canonical_bytes":{"type":"integer","minimum":0},
                "total_lines":{"type":"integer","minimum":0}
            },
            "required":["artifact_id","canonical_sha256","canonical_bytes","total_lines"]
        });
        let hash = || {
            JsonSchema {
            pattern: Some("^[0-9a-fA-F]{64}$".into()),
            ..JsonSchema::string(Some(LINE_MAP_HASH_DESCRIPTION.into()))
        }
        };
        ToolSpec::Function(ResponsesApiTool {
            name: "line_map".into(),
            description: LINE_MAP_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("before_artifact_id".into(), JsonSchema::string(Some(LINE_MAP_BEFORE_ARTIFACT_ID_DESCRIPTION.into()))),
                ("after_artifact_id".into(), JsonSchema::string(Some(LINE_MAP_AFTER_ARTIFACT_ID_DESCRIPTION.into()))),
                ("before_sha256".into(), hash()), ("after_sha256".into(), hash()),
                ("start_line".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(LINE_MAP_START_LINE_DESCRIPTION.into())) }),
                ("end_line".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(LINE_MAP_END_LINE_DESCRIPTION.into())) }),
            ]), Some(vec!["before_artifact_id".into(), "after_artifact_id".into(), "before_sha256".into(), "after_sha256".into(), "start_line".into(), "end_line".into()]), Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({
                "type":"object", "additionalProperties":false,
                "properties": {
                    "before":source, "after":source,
                    "semantics":{"type":"string","enum":["exact_text_alignment_only"]},
                    "limitations":{"type":"array","items":{"type":"string"}},
                    "mappings":{"type":"array","maxItems":MAX_REQUEST_LINES,"items":{
                        "type":"object","additionalProperties":false,
                        "properties": {
                            "before_line":{"type":"integer","minimum":1},
                            "after_line":{"type":["integer","null"],"minimum":1},
                            "status":{"type":"string","enum":LineMappingStatus::ALL},
                            "reason":{"type":"string"}
                        }, "required":["before_line","after_line","status","reason"]
                    }},
                    "mapping_ranges":{"type":"array","maxItems":MAX_REQUEST_LINES,"items":{
                        "type":"object","additionalProperties":false,
                        "properties":{
                            "before_start":{"type":"integer","minimum":1},
                            "after_start":{"type":["integer","null"],"minimum":1},
                            "line_count":{"type":"integer","minimum":1},
                            "status":{"type":"string","enum":LineMappingStatus::ALL},
                            "reason":{"type":"string"}
                        },"required":["before_start","after_start","line_count","status","reason"]
                    }}
                }, "required":["before","after","semantics","limitations"],
                "oneOf":[{"required":["mappings"]},{"required":["mapping_ranges"]}]
            })).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let mapped = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("line_map")));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let mapping = map_lines(
                invocation.step_context.turn.config.codex_home.as_path(),
                &invocation.session.thread_id.to_string(),
                (&args.before_artifact_id, &args.before_sha256),
                (&args.after_artifact_id, &args.after_sha256),
                (args.start_line, args.end_line),
                &invocation.cancellation_token,
            )
            .await;
            let mapping = match mapping {
                Ok(mapping) => mapping,
                Err(error) => {
                    let message = super::read_tool_output::thread_confined_artifact_error(
                        &invocation,
                        [&args.before_artifact_id, &args.after_artifact_id],
                        error,
                    )
                    .await;
                    return Err(FunctionCallError::RespondToModel(message));
                }
            };
            let result = JsonToolOutput::new(serde_json::to_value(mapping).map_err(|error| {
                FunctionCallError::RespondToModel(format!("failed to serialize line map: {error}"))
            })?);
            if ensure_exact_model_delivery(&result, &invocation).is_ok() {
                return Ok(boxed_tool_output(result));
            }
            if let Some(compact) = compact_line_map(result.value()) {
                let compact = JsonToolOutput::new(compact);
                if ensure_exact_model_delivery(&compact, &invocation).is_ok() {
                    return Ok(boxed_tool_output(compact));
                }
            }
            deliver_exact_or_retain(result, &invocation).await
        };
        // Like `read_tool_output`, this handler only observes retained bytes.
        Box::pin(async move {
            mapped
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

// Adjacent input lines can share a range only when all metadata agrees and
// mapped output coordinates advance with the input. Null targets stay null.
fn compact_line_map(value: &serde_json::Value) -> Option<serde_json::Value> {
    let mappings = value.get("mappings")?.as_array()?;
    let mut ranges = Vec::<serde_json::Value>::new();
    for item in mappings {
        let before = item["before_line"].as_u64()?;
        let after = item["after_line"].as_u64();
        if let Some(last) = ranges.last_mut() {
            let count = last["line_count"].as_u64()?;
            if last["before_start"].as_u64()?.checked_add(count) == Some(before)
                && last["after_start"].as_u64().map(|start| start + count) == after
                && last["status"] == item["status"]
                && last["reason"] == item["reason"]
            {
                last["line_count"] = json!(count + 1);
                continue;
            }
        }
        ranges.push(json!({
            "before_start": before,
            "after_start": after,
            "line_count": 1,
            "status": item["status"],
            "reason": item["reason"],
        }));
    }
    let mut compact = value.as_object()?.iter()
        .filter(|(key, _)| *key != "mappings")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<serde_json::Map<_, _>>();
    compact.insert("mapping_ranges".into(), json!(ranges));
    Some(serde_json::Value::Object(compact))
}

impl CoreToolRuntime for LineMapHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
