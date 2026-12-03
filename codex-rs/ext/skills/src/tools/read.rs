use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;

use codex_extension_api::ConversationHistoryRequirement;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolExecutorFuture;
use codex_extension_api::ToolName;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::provider::SkillReadRequest;

use super::MAX_HANDLE_BYTES;
use super::SkillToolAuthority;
use super::SkillToolContext;
use super::external_json_output;
use super::parse_args;
use super::skill_function_tool;
use super::skill_tool_name;
use super::validate_handle;

const TOOL_NAME: &str = "read";
const MAX_SKILL_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    authority: SkillToolAuthority,
    package: String,
    /// Omit for the package's main instructions. Use an explicit resource for other files.
    resource: Option<String>,
    cursor: Option<String>,
}

#[derive(Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[schemars(deny_unknown_fields)]
struct ReadResponse<'a> {
    resource: &'a str,
    contents: &'a str,
    next_cursor: Option<String>,
}

#[derive(Clone)]
pub(super) struct ReadTool {
    pub(super) context: SkillToolContext,
}

impl ToolExecutor<ToolCall> for ReadTool {
    fn tool_name(&self) -> ToolName {
        skill_tool_name(TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        skill_function_tool::<ReadArgs, ReadResponse>(
            TOOL_NAME,
            "Read a page from an enabled skill using known authority and package handles. Omit resource for the main instructions, or pass an explicit resource handle for another file. Use skills.list only when a needed handle is missing. Handles remain opaque and are routed to their owner. Pass next_cursor back as cursor with the same package and resource selection to continue. Restart from the first page if the cursor is reported stale.",
        )
    }

    fn conversation_history_requirement(
        &self,
        _payload: &ToolPayload,
    ) -> ConversationHistoryRequirement {
        ConversationHistoryRequirement::None
    }

    fn handle(&self, call: ToolCall) -> ToolExecutorFuture<'_> {
        Box::pin(async move {
            let args: ReadArgs = parse_args(&call)?;
            let response_byte_budget = call.response_byte_budget(MAX_SKILL_RESPONSE_BYTES);
            let authority = args.authority.into_authority();
            validate_handle("package", &args.package, MAX_HANDLE_BYTES)?;
            if let Some(resource) = args.resource.as_deref() {
                validate_handle("resource", resource, MAX_HANDLE_BYTES)?;
            }
            let cursor = args
                .cursor
                .as_deref()
                .map(PaginationCursor::parse)
                .transpose()?;

            let catalog = self.context.catalog(&call.turn_id, args.authority).await;
            let Some(package) = catalog.entries.iter().find(|entry| {
                entry.enabled && entry.authority == authority && entry.id.0 == args.package
            }) else {
                return Err(FunctionCallError::RespondToModel(
                    if catalog.discovery_blocked() {
                        "skill package has not been discovered; use skills.list and follow next_cursor to retry discovery after repeated pagination. Known skill packages remain readable"
                    } else if catalog.continuation.is_some() {
                        "skill package has not been discovered yet; use skills.list and follow next_cursor to continue incomplete discovery"
                    } else if !catalog.is_complete() {
                        "incomplete discovery did not establish whether the requested skill package is available; check provider availability or metadata, then retry skills.list"
                    } else {
                        "skill package is not available from the requested authority"
                    }
                    .to_string(),
                ));
            };

            let requested_resource = args
                .resource
                .map(SkillResourceId::new)
                .unwrap_or_else(|| package.main_prompt.clone());
            let result = self
                .context
                .thread_state
                .read_orchestrator_skill(
                    &self.context.providers,
                    SkillReadRequest {
                        authority,
                        package: SkillPackageId(args.package),
                        resource: requested_resource.clone(),
                        executor_file_system_sandboxes: Vec::new(),
                        host_snapshot: None,
                        mcp_resources: self.context.mcp_resources.clone(),
                        max_text_bytes: None,
                    },
                )
                .await
                .map_err(|err| {
                    tracing::warn!(
                        error = %err,
                        turn_id = %call.turn_id,
                        call_id = %call.call_id,
                        resource = requested_resource.as_str(),
                        "skills.read provider request failed"
                    );
                    FunctionCallError::RespondToModel(err.model_message().to_string())
                })?;
            let contents = result.result.contents.as_str();
            let start = match cursor {
                Some(cursor) => {
                    if cursor.fingerprint != result.fingerprint() {
                        return Err(FunctionCallError::RespondToModel(
                            "skills.read cursor is stale; restart from the first page".to_string(),
                        ));
                    }
                    if !contents.is_char_boundary(cursor.offset) {
                        return Err(PaginationCursor::invalid());
                    }
                    cursor.offset
                }
                None => 0,
            };
            let response = page_response(
                result.result.resource.as_str(),
                contents,
                start,
                response_byte_budget,
                || result.fingerprint(),
            )?;

            external_json_output(&response)
        })
    }
}

fn page_response<'a>(
    resource: &'a str,
    contents: &'a str,
    start: usize,
    max_response_bytes: usize,
    fingerprint: impl FnOnce() -> u64,
) -> Result<ReadResponse<'a>, FunctionCallError> {
    let response = |end, next_cursor| ReadResponse {
        resource,
        contents: &contents[start..end],
        next_cursor,
    };
    let no_room = || {
        FunctionCallError::RespondToModel(
            "skills.read response budget leaves no room for contents".to_string(),
        )
    };
    // Measure both envelopes exactly once. A JSON-escaped character is additive,
    // and decimal offsets change the cursor size only at powers of ten.
    let complete_room = max_response_bytes
        .checked_sub(serialized_len(&response(start, None))?)
        .ok_or_else(no_room)?;
    let paged_room = max_response_bytes.checked_sub(serialized_len(&response(
        start,
        Some(pagination_cursor(0, 0)),
    ))?);
    let mut escaped_len = 0;
    let mut end = start;
    let mut paged_end = start;
    for ch in contents[start..].chars() {
        escaped_len += json_string_char_len(ch);
        if escaped_len > complete_room {
            break;
        }
        end += ch.len_utf8();
        if paged_room.is_some_and(|room| escaped_len + end.ilog10() as usize <= room) {
            paged_end = end;
        }
    }
    if end == contents.len() {
        return Ok(response(end, None));
    }
    if paged_end > start {
        return Ok(response(
            paged_end,
            Some(pagination_cursor(fingerprint(), paged_end)),
        ));
    }
    Err(no_room())
}

fn json_string_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{0008}' | '\t' | '\n' | '\u{000c}' | '\r' => 2,
        '\u{0000}'..='\u{001f}' => 6,
        _ => ch.len_utf8(),
    }
}

fn pagination_cursor(fingerprint: u64, offset: usize) -> String {
    format!("{fingerprint:016x}:{offset}")
}

struct PaginationCursor {
    fingerprint: u64,
    offset: usize,
}

impl PaginationCursor {
    fn parse(cursor: &str) -> Result<Self, FunctionCallError> {
        const FINGERPRINT_HEX_DIGITS: usize = 16;
        const MAX_OFFSET_DIGITS: usize = usize::MAX.ilog10() as usize + 1;
        if cursor.len() > FINGERPRINT_HEX_DIGITS + 1 + MAX_OFFSET_DIGITS {
            return Err(Self::invalid());
        }
        let (fingerprint, offset) = cursor.split_once(':').ok_or_else(Self::invalid)?;
        if fingerprint.len() != FINGERPRINT_HEX_DIGITS
            || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
            || offset.is_empty()
            || !offset.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(Self::invalid());
        }
        Ok(Self {
            fingerprint: u64::from_str_radix(fingerprint, 16).map_err(|_| Self::invalid())?,
            offset: offset.parse().map_err(|_| Self::invalid())?,
        })
    }

    fn invalid() -> FunctionCallError {
        FunctionCallError::RespondToModel("skills.read cursor is invalid".to_string())
    }
}

pub(crate) fn value_fingerprint(value: &(impl Hash + ?Sized)) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub(super) fn serialized_len(value: &impl Serialize) -> Result<usize, FunctionCallError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_add(bytes.len()).ok_or_else(|| {
                std::io::Error::other("serialized skill response size overflow")
            })?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)
        .map_err(|err| FunctionCallError::Fatal(err.to_string()))?;
    Ok(counter.0)
}
