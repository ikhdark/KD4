use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::tool_environment::MISSING_ENVIRONMENT;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const QUERY_STRUCTURED_DESCRIPTION: &str = concat!(
    "Native derived projections over 1-64 local files or artifact:<own authenticated snapshot id> (for command logs use read_tool_output). ",
    "query:{format:jsonl|json,select:{alias:pointer or {op:byte_len|prefix,pointer,n?:prefix chars}},",
    "filter?:{pointer,op:eq|ne|lt|le|gt|ge|contains|exists|missing,value?} or {eq:[pointer,value]} or {pointer,regex} or {pointer,in:[...]} or {all:[...]}|{any:[...]}|{not:...},",
    "group_by?:aliases[] (counts matching rows per key),",
    "top_k?:{field:alias,k:1..100},limit?:0..1000 (default 20),malformed_rows?:error|skip|report,continuation?:object}. ",
    "JSON array elements or one value. ",
    "In a rollout JSONL, a record stored outside the file is read in place of its reference line: filter and select its own /type and /payload fields, at most 8 MiB per record. ",
    "context_replay records stay references. references:{resolved,context_replay,over_8_mib,unavailable} counts both kinds among the rows that /type and /timestamp filters leave; nonzero unresolved counts mean that matches can be missing. ",
    "To query the references themselves, select or filter on /payload/item_type, /payload/sha256 or /payload/bytes. ",
    "LF pins exclude incomplete tails except JSON. ",
    "File order then byte order. ",
    "Up to 512 MiB total, 8 MiB/row (JSONL excludes LF/CRLF). ",
    "Select up to 32 scalars per row; strings must fit 8192 UTF-8 bytes even beyond limit. ",
    "For long strings use {op:'prefix',pointer,n:160} or byte_len. ",
    "top_k accepts finite numbers and numeric strings. ",
    "Locators reference pins[source], not edit guards or inspection evidence. ",
    "Returns pins:object keyed by path, groups:array of {key,count}, rows:array of {fields,locator}, scanned: number, matched: number, top:array of [score,event]. ",
    "Check malformed count, tail_bytes and rows_omitted. ",
    "Repeat the same query with the returned continuation until null; limit:0 requests totals only. ",
    "Append rows at row_start. Groups, top and errors are delivered only on the first page.",
);

const MAX_QUERY_BYTES: usize = 64 * 1024;
/// A page that fitted has to have a next one, so the cursor that KD4 adds to it counts by itself.
const MAX_CONTINUATION_BYTES: usize = 64 * 1024;
const QUERY_TOO_LARGE: &str = "query too large";

pub(crate) struct StructuredQueryHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    paths: Vec<String>,
    query: codex_tool_artifacts::structured_query::Query,
}

impl ToolExecutor<ToolInvocation> for StructuredQueryHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("query_structured")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        use codex_tool_artifacts::structured_query::Query;
        let aliases = || JsonSchema::array(JsonSchema::string(None), None).allow_null();
        let query = JsonSchema::object(BTreeMap::from([
            ("filter".into(), JsonSchema::object(BTreeMap::new(), None, Some(true.into())).allow_null()),
            ("continuation".into(), JsonSchema::object(BTreeMap::new(), None, Some(true.into())).allow_null()),
            ("group_by".into(), aliases()),
            ("limit".into(), JsonSchema {
                minimum: Some(0.into()),
                maximum: Some(Query::MAX_ROW_LIMIT.into()),
                ..JsonSchema::integer(None)
            }.allow_null()),
        ]), None, Some(true.into()));
        ToolSpec::Function(ResponsesApiTool {
            name: "query_structured".into(),
            description: QUERY_STRUCTURED_DESCRIPTION.into(),
            strict:false,defer_loading:None,
            parameters:JsonSchema::object(BTreeMap::from([
                ("paths".into(),JsonSchema::array(JsonSchema::string(None),None)),
                ("query".into(), query),
            ]),Some(vec!["paths".into(),"query".into()]),Some(false.into())),
            output_schema:None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            use codex_tool_artifacts::structured_query::Source;
            let fail = |message| {
                super::read_tool_output::settled_recovery_failure(FunctionCallError::RespondToModel(message))
            };
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(fail("expected query arguments".into()));
            };
            if arguments.len() > MAX_QUERY_BYTES + MAX_CONTINUATION_BYTES {
                return Err(fail(QUERY_TOO_LARGE.into()));
            }
            let args: Arguments = parse_arguments(arguments)?;
            if arguments.len().saturating_sub(args.query.continuation_bytes()) > MAX_QUERY_BYTES {
                return Err(fail(QUERY_TOO_LARGE.into()));
            }
            let turn = &invocation.step_context.turn;
            let token = &invocation.cancellation_token;
            let env = wait_for_tool_environment(&invocation.step_context.environments, token)
                .await?
                .ok_or_else(|| fail(MISSING_ENVIRONMENT.into()))?;
            if !(1..=64).contains(&args.paths.len()) {
                return Err(fail("query requires 1-64 local sources".into()));
            }
            let mut sources = Vec::new();
            for name in args.paths {
                let source = if let Some(id) = name.strip_prefix("artifact:") {
                    Source::Artifact(
                        codex_tool_artifacts::structured_query::snapshot(
                            turn.config.codex_home.as_path(),
                            &invocation.session.thread_id.to_string(),
                            id,
                            token,
                        )
                        .await
                        .map_err(fail)?,
                    )
                } else {
                    let uri = env.cwd().join(&name).map_err(|e| fail(e.to_string()))?;
                    Source::File(
                        uri.to_abs_path()
                            .map_err(|e| fail(e.to_string()))?
                            .as_path()
                            .to_path_buf(),
                    )
                };
                sources.push((name, source));
            }
            let cancel = token.child_token();
            let _guard = cancel.clone().drop_guard();
            let requested = args.query.requested_row_limit();
            let value = tokio::task::spawn_blocking(move || args.query.execute(sources, cancel))
                .await
                .map_err(|e| fail(e.to_string()))?
                .map_err(fail)?;
            if let Some(decision) = crate::turn_timing::BudgetDecision::structured_rows(requested, &value) {
                turn.turn_timing_state.record_budget_decisions(
                    &turn.model_info.slug, turn.model_context_window(), Some(&invocation.call_id), &[decision],
                );
            }
            let result = JsonToolOutput::new(value);
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}
impl CoreToolRuntime for StructuredQueryHandler {
    fn check_arguments(&self, arguments: &str) -> Option<Result<(), codex_protocol::tool_failure::ToolFailure>> {
        Some(crate::tools::handlers::decoded_by::<Arguments>(arguments))
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
