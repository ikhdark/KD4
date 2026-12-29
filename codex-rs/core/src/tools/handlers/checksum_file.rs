//! The checksum_file tool.

mod source_checksum;

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(super) use source_checksum::ChecksumFailure;
pub(super) use source_checksum::ChecksumFailureReason;
pub(super) use source_checksum::FileChecksum;
pub(super) use source_checksum::checksum_source;
pub(super) use codex_utils_string::is_sha256_hex;

const CHECKSUM_FILE_DESCRIPTION: &str =
    "Stream the complete raw bytes of a regular file through SHA-256, with cancellation and change-during-read detection. Supports binary and large files without collecting or retaining their contents. Returns sha256, bytes_hashed and source_identity (an opaque opened-object revision including native identity and change time, not a content hash). Refuses a changed/replaced source; never certifies stability from size/mtime alone. No immutable snapshot, file contents or source-inspection credit is delivered; the file can change after completion.";
pub(super) const CHECKSUM_FILE_PATH_DESCRIPTION: &str =
    "Regular file path, absolute or relative to cwd; symlinks resolve to their file target.";

pub(crate) struct ChecksumFileHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    path: String,
}

impl ToolExecutor<ToolInvocation> for ChecksumFileHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("checksum_file")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "checksum_file".into(),
            description: CHECKSUM_FILE_DESCRIPTION.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("path".into(), JsonSchema::string(Some(CHECKSUM_FILE_PATH_DESCRIPTION.into()))),
            ]), Some(vec!["path".into()]), Some(false.into())),
            output_schema: Some(json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "path":{"type":"string"},
                    "algorithm":{"const":"sha256"},
                    "sha256":{"type":"string","pattern":"^[0-9a-f]{64}$"},
                    "bytes_hashed":{"type":"integer","minimum":0},
                    "source_identity":{"type":"string"}
                },
                "required":["path","algorithm","sha256","bytes_hashed","source_identity"]
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(crate::tools::handlers::argument_refusal(
                    function_arguments_required("inspect_files/checksum"),
                    "checksum_payload",
                ));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let checksum = checksum_source(&invocation, &args.path)
                .await
                .map_err(ChecksumFailure::into_tool_error)?;
            let result = JsonToolOutput::new(json!({
                "path":checksum.path,
                "algorithm":"sha256", "sha256":checksum.sha256, "bytes_hashed":checksum.bytes_hashed,
                "source_identity":checksum.source_identity,
            }));
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}

impl CoreToolRuntime for ChecksumFileHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
