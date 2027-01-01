//! Gives the verification owner its native inputs: file digests, retained output and
//! the changed files that still need a run.

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use codex_verification::FeatureStatus;
use codex_verification::adapter::Action;
use codex_verification::adapter::EvidenceSource;
use codex_verification::adapter::FileChanges;

use crate::FunctionCallError;
use crate::session::candidate::RuntimeGap;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_verification::ledger::Ledger;
use serde_json::Value;
use std::path::PathBuf;

const VERIFICATION_DESCRIPTION: &str =
    "Native evidence owner behind execution_evidence and verify_feature. Reads authorized local inputs or settles the caller's actual process receipts. Never runs commands.";
const USE_CODE_MODE_EVIDENCE_OWNER: &str = "use the Code Mode evidence owner";

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("observe_verification")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool{
            name:"observe_verification".into(),
            description:VERIFICATION_DESCRIPTION.into(),
            strict:false,defer_loading:None,
            parameters:JsonSchema::object(BTreeMap::from([
                ("action".into(),JsonSchema::string(None)),
                ("request".into(),JsonSchema::object(BTreeMap::new(),None,Some(true.into()))),
            ]),Some(vec!["action".into(),"request".into()]),Some(false.into())),
            output_schema:None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "expected function arguments".into(),
                ));
            };
            let action: Action = parse_arguments(arguments)?;
            let value = observe(&invocation, action).await.map_err(|message| {
                super::refusals::settled_recovery_failure(FunctionCallError::RespondToModel(message))
            })?;
            let result = JsonToolOutput::with_success(value, Some(true));
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}
impl CoreToolRuntime for Handler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

async fn observe(inv: &ToolInvocation, action: Action) -> Result<Value, String> {
    let turn = &inv.step_context.turn;
    let ToolCallSource::CodeMode { cell_id, .. } = &inv.source else {
        return Err(USE_CODE_MODE_EVIDENCE_OWNER.into());
    };
    let token = &inv.cancellation_token;
    let env = wait_for_tool_environment(&inv.step_context.environments, token)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("missing verification environment")?;
    let resolve = |s: &str| -> Result<PathBuf, String> {
        let uri = env.cwd().join(s).map_err(|e| e.to_string())?;
        Ok(uri
            .to_abs_path()
            .map_err(|e| e.to_string())?
            .as_path()
            .to_path_buf())
    };
    let ledger = turn.extension_data.get_or_init(Ledger::default);
    let begin = matches!(&action, Action::Preflight(_) | Action::Begin(_));
    let ran = matches!(&action, Action::Begin(_) | Action::Advance(_));
    let mut result = codex_verification::adapter::observe(
        &Native(inv),
        action,
        &ledger,
        cell_id,
        &inv.call_id,
        token,
        resolve,
    )
    .await?;
    if begin {
        inv.session
            .services
            .code_mode_service
            .bind_cell_verification(cell_id, &ledger);
    }
    // Say now what this run left open, not when the answer is finished.
    if ran
        && result["status"] == FeatureStatus::Verified.as_str()
        && let Some(gap) = crate::session::candidate::current(&inv.session, turn, &inv.tracker).await.gap
    {
        match gap {
            RuntimeGap::Uncovered(files) => result["uncovered"] = files.inventory(&inv.session).await,
            RuntimeGap::Unfinished => result["uncovered"] = gap.record().into(),
            RuntimeGap::CandidateChanged | RuntimeGap::MissingBaseline | RuntimeGap::UnknownEndpoints
            | RuntimeGap::Unreadable(_) => {}
        }
    }
    Ok(result)
}

struct Native<'a>(&'a ToolInvocation);
impl EvidenceSource for Native<'_> {
    async fn checksum(&self, path: &str) -> Result<String, String> {
        super::checksum_file::checksum_source(self.0, path)
            .await
            .map(|v| v.sha256)
            .map_err(|e| e.message)
    }
    async fn changed_files(&self) -> FileChanges {
        crate::session::candidate::changed_files(&self.0.session, &self.0.step_context.turn, &self.0.tracker).await
    }
    async fn retained_stdout(
        &self,
        o: &codex_verification::workload::Observation,
    ) -> Option<Vec<u8>> {
        retained_stdout(self.0, o).await
    }
    fn hydrate(path: &std::path::Path, line: &str, limit: usize) -> std::io::Result<String> {
        codex_rollout::hydrate_verification_line(path, line, limit)
    }
}

// The combined log can substitute for stdout only if stderr was empty. Otherwise read
// the spans of stdout in it. Both need all captured bytes and the original pipe digest.
async fn retained_stdout(
    inv: &ToolInvocation,
    o: &codex_verification::workload::Observation,
) -> Option<Vec<u8>> {
    use base64::Engine;
    use codex_tool_artifacts::ToolOutputSelector;
    use sha2::Digest;
    if o.stdout_bytes > codex_verification::recorded::MAX_RECORD as u64 {
        return None;
    }
    let artifact = if o.stderr_bytes == 0 {
        o.artifact.clone()
    } else {
        // Never consume mixed bytes when the other pipe was nonempty.
        o.artifact.as_ref().map(|id| format!("{id}:stdout"))
    };
    let mut bytes = Vec::new();
    while (bytes.len() as u64) < o.stdout_bytes {
        if inv.cancellation_token.is_cancelled() {
            return None;
        }
        let start = bytes.len() as u64;
        let end = (start + 1024 * 1024).min(o.stdout_bytes);
        let res = codex_tool_artifacts::capture::read_command_log(
            inv.step_context.turn.config.codex_home.as_path(),
            &inv.session.thread_id().to_string(),
            artifact.as_deref()?,
            &[ToolOutputSelector::Bytes { start, end }],
            1024 * 1024,
        )
        .await
        .ok()??;
        let row = &res["results"][0];
        if res["retained_artifact_complete"] != true
            || res["canonical_bytes"] != o.stdout_bytes
            || row["canonical_range"]["start"] != start
            || row["status"] != "ok"
        {
            return None;
        }
        if let Some(s) = row["text"].as_str() {
            bytes.extend_from_slice(s.as_bytes());
        } else {
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(row["data_base64"].as_str()?)
                    .ok()?,
            );
        }
        if bytes.len() as u64 <= start || bytes.len() as u64 > end {
            return None;
        }
    }
    (hex::encode(sha2::Sha256::digest(&bytes)) == o.stdout_sha256).then_some(bytes)
}
