//! Owns the part of a thread's history that a resume response shows.

use super::ThreadRequestProcessor;
use super::pages::build_thread_resume_initial_turns_page;
use super::pages::normalize_thread_turns_status;
use super::resume_source::ResumeResponseHistory;
use super::resume_source::prepare_resume_response_history;
use codex_app_server_protocol_types::TurnsPage;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Path;
use crate::request_processors::Result;
use crate::request_processors::StoredThread;
use crate::request_processors::Thread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeInitialTurnsPageParams;
use crate::request_processors::internal_error;
use crate::request_processors::token_usage_replay::TokenUsageReplaySnapshot;
use tokio::task::JoinHandle;

type PreparedHistory = (
    (InitialHistory, ResumeResponseHistory, Option<TurnsPage>),
    Option<TokenUsageReplaySnapshot>,
);

pub(super) struct ResumeView {
    include_turns: bool,
    initial_turns_page: Option<ThreadResumeInitialTurnsPageParams>,
    response_history: ResumeResponseHistory,
    prepared_initial_turns_page: Option<TurnsPage>,
    pub(super) paged_usage: Option<TokenUsageReplaySnapshot>,
}

fn project_history(
    thread_history: InitialHistory,
    include_turns: bool,
    page: Option<ThreadResumeInitialTurnsPageParams>,
) -> JoinHandle<Result<PreparedHistory, JSONRPCErrorError>> {
    tokio::task::spawn_blocking(move || {
        let prepared = prepare_resume_response_history(thread_history, include_turns, page.as_ref())?;
        let paged_usage = if !include_turns && page.is_some() {
            crate::request_processors::token_usage_replay::snapshot_without_turns(
                prepared.0.get_rollout_items(),
            )
        } else {
            None
        };
        Ok::<_, JSONRPCErrorError>((prepared, paged_usage))
    })
}

impl ResumeView {
    /// Returns the history to activate and the view to answer with.
    pub(super) async fn prepare(
        thread_history: InitialHistory,
        include_turns: bool,
        initial_turns_page: Option<ThreadResumeInitialTurnsPageParams>,
    ) -> Result<(InitialHistory, Self), JSONRPCErrorError> {
        let prepared = if include_turns
            || initial_turns_page.is_some()
            || matches!(&thread_history, InitialHistory::Forked(_))
        {
            project_history(thread_history, include_turns, initial_turns_page.clone())
            .await
            .map_err(|error| internal_error(format!("thread resume history projection failed: {error}")))
            .and_then(std::convert::identity)
        } else {
            prepare_resume_response_history(thread_history, include_turns, None)
                .map(|prepared| (prepared, None))
        };
        let ((thread_history, response_history, prepared_initial_turns_page), paged_usage) =
            prepared?;
        Ok((
            thread_history,
            Self {
                include_turns,
                initial_turns_page,
                response_history,
                prepared_initial_turns_page,
                paged_usage,
            },
        ))
    }

    pub(super) async fn load_thread(
        &mut self,
        processor: &ThreadRequestProcessor,
        thread_id: ThreadId,
        codex_thread: &CodexThread,
        rollout_path: Option<&Path>,
        resume_source_thread: Option<StoredThread>,
    ) -> Result<(Thread, Option<TokenUsageReplaySnapshot>), String> {
        // The writer validated the prepared prefix before activation.
        // Recovery may then have appended turns, items or terminal
        // events. Refresh the page, its cursor and usage together.
        if resume_source_thread.is_some()
            && (self.include_turns || self.initial_turns_page.is_some())
            && let Some(history) = codex_thread.history_after_startup_recovery()
                .await.map_err(|error| format!("could not read recovered history: {error}"))?
        {
            let recovered = InitialHistory::Resumed(crate::request_processors::ResumedHistory {
                conversation_id: thread_id,
                history: Arc::new(history.items),
                rollout_path: rollout_path.map(Path::to_path_buf),
                diagnostic_origins: history.diagnostic_origins,
            });
            let ((_, response, page), usage) = project_history(
                recovered,
                self.include_turns,
                self.initial_turns_page.clone(),
            )
                .await
                .map_err(|error| format!("recovered history projection failed: {error}"))?
                .map_err(|error| error.message)?;
            self.response_history = response;
            self.prepared_initial_turns_page = page;
            self.paged_usage = usage;
        }
        processor.load_thread_from_resume_source_or_send_internal(
            thread_id,
            codex_thread,
            &mut self.response_history,
            rollout_path,
            resume_source_thread,
            self.include_turns,
        ).await
    }

    pub(super) fn take_initial_turns_page(
        &mut self,
        thread: &Thread,
    ) -> Result<Option<TurnsPage>, JSONRPCErrorError> {
        if let Some(mut page) = self.prepared_initial_turns_page.take() {
            normalize_thread_turns_status(&mut page.data, None);
            Ok(Some(page))
        } else if let Some(params) = self.initial_turns_page.as_ref() {
            // Page-only resumes are prepared with the integrity-checked
            // snapshot. Full resumes can page their normalized turns.
            build_thread_resume_initial_turns_page(&thread.turns, params).map(Some)
        } else {
            Ok(None)
        }
    }
}
