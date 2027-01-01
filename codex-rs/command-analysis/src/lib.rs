//! Shell command analysis for codex-core's command tools: invocation shapes,
//! rg exit classification, preflight checks, what a launch starts, checks and
//! changes, what a failed run says, and model-facing output summaries.

pub mod checks;
pub mod command_mutation;
pub mod command_preflight;
pub mod command_search;
pub mod command_shape;
mod command_syntax;
pub mod error_locations;
pub mod failure;
pub mod git_dirs;
pub mod launch;
mod managed_cargo_lane;
mod project_file;
pub mod shell_output_summary;
pub mod test_creation;

pub async fn run_blocking_command_analysis<T, F>(operation: F) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let observation = codex_utils_pty::process_observation::ProcessObservationContext::current();
    let syntax = codex_shell_command::PowershellAnalysisScope::current();
    tokio::task::spawn_blocking(move || {
        codex_utils_pty::process_observation::ProcessObservationContext::scope_sync(
            observation,
            || codex_shell_command::PowershellAnalysisScope::scope_sync(syntax, operation),
        )
    })
    .await
}

