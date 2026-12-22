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
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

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
            ("group_by".into(), aliases()),
            ("measures".into(), aliases()),
            ("limit".into(), JsonSchema {
                minimum: Some(0.into()),
                maximum: Some(Query::MAX_ROW_LIMIT.into()),
                ..JsonSchema::integer(None)
            }.allow_null()),
        ]), None, Some(true.into()));
        ToolSpec::Function(ResponsesApiTool {
            name: "query_structured".into(),
            description: concat!(
                "Native derived projections over 1-64 local files or artifact:<own authenticated snapshot id> (for command logs use read_tool_output). ",
                "query:{format:jsonl|json|csv|tsv,select:{alias:pointer or {op:byte_len|char_len|line_count|sha256|prefix|num_sub|coalesce,pointer,other?:pointer,n?:prefix chars}},",
                "filter?:{pointer,op:eq|ne|lt|le|gt|ge|contains|exists|missing,value?} or {eq:[pointer,value]} or {pointer,regex} or {pointer,in:[...]} or {all:[...]}|{any:[...]}|{not:...},",
                "group_by?:aliases[],measures?:aliases[] (string aliases for finite f64 stats/nearest-rank quantiles; groups already include count),",
                "correlate_by?:pointer (previous matching projection per key per file),",
                "top_k?:{field:alias,k:1..100},limit?:0..1000 (default 20),",
                "malformed_rows?:error|skip|report,after?:prior pins (new rows only; lag resets)}. ",
                "JSON array elements or one value; delimited files require header. ",
                "LF pins exclude incomplete tails except JSON. ",
                "File order then byte order. ",
                "Up to 512 MiB total, 8 MiB/row (JSONL excludes LF/CRLF). ",
                "Select up to 32 scalars per row; strings must fit 8192 UTF-8 bytes even beyond limit. ",
                "For long strings use {op:'prefix',pointer,n:160}, byte_len or sha256. ",
                "Measures, top_k and num_sub accept finite numbers and numeric strings. ",
                "Locators reference pins[source], not edit guards or inspection evidence. ",
                "Returns pins:object keyed by path, groups:array of {key,count,stats}, rows:array of {fields,locator,previous?}, scanned: number, matched: number, pairs: number, top:array of [score,event]. ",
                "Check malformed count, tail_bytes and rows_omitted.",
            ).into(),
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
            if arguments.len() > 65536 {
                return Err(fail("query too large".into()));
            }
            let args: Arguments = parse_arguments(arguments)?;
            let turn = &invocation.step_context.turn;
            let token = &invocation.cancellation_token;
            let env = wait_for_tool_environment(&invocation.step_context.environments, token)
                .await?
                .ok_or_else(|| fail("missing environment".into()))?;
            if env.environment_id != "local"
                || codex_sandboxing::retrieval_fixture().is_some()
                || !turn
                    .file_system_sandbox_policy()
                    .has_full_disk_read_access()
                || !(1..=64).contains(&args.paths.len())
            {
                return Err(fail(
                    "query requires 1-64 local sources and unrestricted read access".into(),
                ));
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
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
