//! Resolve displayed source hash prefixes before the task store validates a worker publication.

use codex_agent_task_store::PartialResultSource;
use codex_apply_patch::SourceHashRef;
use codex_utils_string::is_sha256_hex;

use crate::FunctionCallError;
use crate::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::handlers::argument_refusal;

const UNRESOLVED_SOURCE: &str = concat!(
    "expected a unique Code Mode read for this path under cwd and source_sha256 prefix (12–63 hex digits) in this worker turn, ",
    "or the original full 64-digit SHA-256.",
);

fn refusal(index: usize, source: &PartialResultSource) -> FunctionCallError {
    let problem = source.hash_problem().unwrap_or_default();
    let detail = format!("result.sources[{index}] ({:.200}): sha256 {problem}; {UNRESOLVED_SOURCE}", source.identity);
    argument_refusal(super::super::refusal(super::PUBLISH_TOOL, detail), super::PARTIAL_VALIDATION)
}

pub(super) async fn expand(
    session: &Session,
    step: &StepContext,
    bound_thread: Option<&str>,
    sources: &mut [PartialResultSource],
) -> Result<(), FunctionCallError> {
    // Full declarations (including non-file identities and case) pass through
    // unchanged; no environment, source or history lookup is needed for them.
    let Some(first) = sources.iter().position(|source| !is_sha256_hex(&source.sha256)) else {
        return Ok(());
    };
    let thread = session.thread_id.to_string();
    if bound_thread != Some(thread.as_str()) {
        return Err(refusal(first, &sources[first]));
    }
    let environment = step.environments.primary().ok_or_else(|| refusal(first, &sources[first]))?;
    let mut prefixes = Vec::new();
    let mut targets = Vec::new();
    for (index, source) in sources.iter().enumerate().skip(first) {
        if is_sha256_hex(&source.sha256) {
            continue;
        }
        let prefix = SourceHashRef::parse(&source.sha256).map_err(|_| refusal(index, source))?;
        let uri = environment.cwd().join(&source.identity).map_err(|_| refusal(index, source))?;
        // External HTML can describe rendered text instead of the file.
        if !uri.to_abs_path().is_ok_and(|path| {
            path.as_path().starts_with(environment.native_cwd().as_path())
        }) {
            return Err(refusal(index, source));
        }
        prefixes.push((uri.to_string(), prefix.as_str().to_owned()));
        targets.push(index);
    }
    let history = session.clone_history().await;
    let hashes = history.tool_history_state_ref().resolve_worker_read_hashes(
        &thread,
        &step.turn.sub_id,
        &prefixes,
    ).map_err(|index| refusal(targets[index], &sources[targets[index]]))?;
    for (index, hash) in targets.into_iter().zip(hashes) {
        sources[index].sha256 = hash;
    }
    Ok(())
}
