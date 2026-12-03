use std::sync::Arc;

use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_extension_api::UserInstructionsProvider;
use codex_login::AuthManager;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::SessionSource;
use codex_protocol::user_input::UserInput;

use crate::StateDbHandle;
use crate::config::Config;
use crate::resolve_installation_id;
use crate::session::session::Session;
use crate::thread_manager::ThreadManager;
use crate::thread_manager::thread_store_from_config;
use codex_extension_api::empty_extension_registry;

/// Build the model-visible `input` list for a single debug turn.
///
/// This is a standalone preview, not a production request capture: it omits
/// base instructions and tool schemas, uses an empty extension registry, and
/// bypasses `run_turn` preparation (including task-selected skills and guidance
/// injection). Do not use its output size as the total request size. For a
/// persisted production turn, inspect the `context_replay` capture for the
/// corresponding sampling request and physical attempt instead.
#[doc(hidden)]
pub async fn build_prompt_input(
    mut config: Config,
    input: Vec<UserInput>,
    state_db: Option<StateDbHandle>,
    user_instructions_provider: Arc<dyn UserInstructionsProvider>,
) -> CodexResult<Vec<ResponseItem>> {
    config.ephemeral = true;

    let auth_manager =
        AuthManager::shared_from_config(&config, /*enable_codex_api_key_env*/ false).await;

    let local_runtime_paths =
        ExecServerRuntimePaths::from_optional_path(config.codex_self_exe.clone())?;

    // The synchronous constructor reads the local retention policy.
    let (config, state_db, thread_store) = tokio::task::spawn_blocking(move || {
        let thread_store = thread_store_from_config(&config, state_db.clone());
        (config, state_db, thread_store)
    })
    .await
    .map_err(|err| CodexErr::Fatal(format!("prompt debug store construction failed: {err}")))?;
    let installation_id = resolve_installation_id(&config.codex_home).await?;
    let environment_manager = Arc::new(
        EnvironmentManager::from_codex_home_with_http_client_factory(config.codex_home.clone(), Some(local_runtime_paths), config.http_client_factory())
            .await
            .map_err(|err| CodexErr::Fatal(err.to_string()))?,
    );
    let (thread_manager, config) = tokio::task::spawn_blocking(move || {
        let thread_manager = ThreadManager::new(
            &config,
            auth_manager,
            SessionSource::Exec,
            environment_manager,
            empty_extension_registry(),
            user_instructions_provider,
            /*analytics_events_client*/ None,
            thread_store,
            crate::local_agent_graph_store_from_state_db(state_db.as_ref()),
            installation_id,
            /*attestation_provider*/ None,
        );
        (thread_manager, config)
    })
    .await
    .map_err(|err| CodexErr::Fatal(format!("prompt debug manager construction failed: {err}")))?;
    let thread = thread_manager.start_thread(config).await?;

    let output = build_prompt_input_from_session(&thread.thread.codex.session, input).await;
    let shutdown = thread.thread.shutdown_and_wait().await;
    let _removed = thread_manager.remove_thread(&thread.thread_id).await;

    match (output, shutdown) {
        (Err(primary), Err(cleanup)) => {
            tracing::warn!(%cleanup, "prompt debug shutdown also failed");
            Err(primary)
        }
        (Err(primary), Ok(())) => Err(primary),
        (Ok(output), shutdown) => {
            shutdown?;
            Ok(output)
        }
    }
}

pub(crate) async fn build_prompt_input_from_session(
    sess: &Arc<Session>,
    input: Vec<UserInput>,
) -> CodexResult<Vec<ResponseItem>> {
    let turn_context = sess.new_default_turn().await;
    // Prompt debugging builds a standalone request without entering run_turn.
    let step_context = sess.capture_step_context(Arc::clone(&turn_context)).await?;
    sess.record_context_updates_and_set_reference_context_item(step_context.as_ref())
        .await?;

    if !input.is_empty() {
        let response_item = sess.response_item_from_user_input(input).await?;
        sess.record_conversation_items(turn_context.as_ref(), std::slice::from_ref(&response_item))
            .await?;
    }

    let prompt_input = sess
        .clone_history()
        .await
        .for_prompt(&turn_context.model_info.input_modalities);
    Ok(prompt_input)
}
