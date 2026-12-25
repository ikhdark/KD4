//! Owns starting or resuming the thread that a session runs in.

use std::collections::VecDeque;

use codex_app_server::in_process::InProcessClientHandle;
use codex_app_server::in_process::InProcessServerEvent;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ThreadResumeResponse;
use codex_app_server_protocol_types::ThreadStartResponse;
use codex_core::StateDbHandle;
use codex_core::config::Config;
use codex_protocol::protocol::SessionConfiguredEvent;

use crate::cli::Command as ExecCommand;
use crate::resume::resolve_resume_thread_id;
use crate::server::RequestIdSequencer;
use crate::server::send_bootstrap_request_with_response;
use crate::thread_lifecycle::session_configured_from_thread_resume_response;
use crate::thread_lifecycle::session_configured_from_thread_start_response;
use crate::thread_lifecycle::thread_resume_params_from_config;
use crate::thread_lifecycle::thread_start_params_from_config;

/// Notifications that arrive before the response stay in `bootstrap_events`.
pub(super) async fn open_thread(
    client: &mut InProcessClientHandle,
    bootstrap_events: &mut VecDeque<InProcessServerEvent>,
    request_ids: &mut RequestIdSequencer,
    config: &Config,
    command: Option<&ExecCommand>,
    state_db: Option<&StateDbHandle>,
) -> anyhow::Result<SessionConfiguredEvent> {
    // Handle resume subcommand through existing `thread/list` + `thread/resume`
    // APIs so exec no longer reaches into rollout storage directly.
    if let Some(ExecCommand::Resume(args)) = command {
        let thread_id =
            resolve_resume_thread_id(client, config, state_db, args).await?;
        let response: ThreadResumeResponse = send_bootstrap_request_with_response(
            client,
            bootstrap_events,
            ClientRequest::ThreadResume {
                request_id: request_ids.next(),
                params: thread_resume_params_from_config(config, thread_id),
            },
            "thread/resume",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        session_configured_from_thread_resume_response(&response).map_err(anyhow::Error::msg)
    } else {
        let response: ThreadStartResponse = send_bootstrap_request_with_response(
            client,
            bootstrap_events,
            ClientRequest::ThreadStart {
                request_id: request_ids.next(),
                params: thread_start_params_from_config(config),
            },
            "thread/start",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        session_configured_from_thread_start_response(&response).map_err(anyhow::Error::msg)
    }
}
