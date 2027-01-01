use super::ThreadRequestProcessor;
use super::history_store::HistoryPageKind;
use super::history_store::thread_list_history_load_error;
use super::read::thread_read_view_error;
use base64::Engine as _;
use codex_app_server_protocol_types::ThreadCommandOutputReadParams;
use codex_app_server_protocol_types::ThreadCommandOutputReadResponse;
use codex_app_server_protocol_types::ThreadCommandOutputReadStatus;
use codex_core::RetainedCommandOutputPage;
use codex_core::read_retained_command_output_page;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::SortDirection;
use crate::request_processors::ThreadBackgroundTerminal;
use crate::request_processors::ThreadBackgroundTerminalsCleanParams;
use crate::request_processors::ThreadBackgroundTerminalsCleanResponse;
use crate::request_processors::ThreadBackgroundTerminalsListParams;
use crate::request_processors::ThreadBackgroundTerminalsListResponse;
use crate::request_processors::ThreadBackgroundTerminalsTerminateParams;
use crate::request_processors::ThreadBackgroundTerminalsTerminateResponse;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadItemsListParams;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::load_thread;
use crate::request_processors::thread_access::parse_thread_id_for_request;

fn thread_background_terminal_from_core(
    terminal: codex_core::BackgroundTerminalInfo,
) -> ThreadBackgroundTerminal {
    ThreadBackgroundTerminal {
        item_id: terminal.item_id,
        process_id: terminal.process_id,
        command: terminal.command,
        cwd: terminal.cwd.to_abs_path().ok(),
        cwd_uri: terminal.cwd,
    }
}

async fn running_terminals(thread: &codex_core::CodexThread) -> Vec<ThreadBackgroundTerminal> {
    thread
        .list_background_terminals()
        .await
        .into_iter()
        .map(thread_background_terminal_from_core)
        .collect()
}

impl ThreadRequestProcessor {
    pub(crate) async fn thread_background_terminals_clean(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadBackgroundTerminalsCleanParams,
    ) -> Result<ThreadBackgroundTerminalsCleanResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsCleanParams { thread_id } = params;

        let (_, thread) = load_thread(&self.thread_manager, &thread_id).await?;
        thread
            .clean_background_terminals(self.outgoing.request_trace_context(request_id).await)
            .await
            .map_err(|err| {
                internal_error(format!("failed to clean background terminals: {err}"))
            })?;
        Ok(ThreadBackgroundTerminalsCleanResponse {
            still_running: Some(running_terminals(&thread).await),
        })
    }

    pub(crate) async fn thread_background_terminals_list(
        &self,
        params: ThreadBackgroundTerminalsListParams,
    ) -> Result<ThreadBackgroundTerminalsListResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsListParams { thread_id } = params;

        let thread = match load_thread(&self.thread_manager, &thread_id).await {
            Ok((_, thread)) => thread,
            Err(error) => {
                // A client asks before it resumes. A stored thread without a runtime has no
                // terminals; its own index row tells that without searching the disk.
                let stored = parse_thread_id_for_request(&thread_id)?;
                if self.thread_store.preflight_archived_status(stored).await.is_none() {
                    return Err(error);
                }
                return Ok(ThreadBackgroundTerminalsListResponse {
                    data: Vec::new(),
                    next_cursor: None,
                });
            }
        };
        Ok(ThreadBackgroundTerminalsListResponse {
            data: running_terminals(&thread).await,
            next_cursor: None,
        })
    }

    pub(crate) async fn thread_background_terminals_terminate(
        &self,
        params: ThreadBackgroundTerminalsTerminateParams,
    ) -> Result<ThreadBackgroundTerminalsTerminateResponse, JSONRPCErrorError> {
        let ThreadBackgroundTerminalsTerminateParams {
            thread_id,
            process_id,
            item_id,
        } = params;
        let process_id = process_id.parse::<u32>().map_err(|err| {
            invalid_request(format!("invalid background terminal process id: {err}"))
        })?;

        let (_, thread) = load_thread(&self.thread_manager, &thread_id).await?;
        if let Some(item_id) = item_id
            && !thread.list_background_terminals().await.iter().any(|terminal| {
                terminal.item_id == item_id && terminal.process_id == process_id.to_string()
            })
        {
            return Ok(ThreadBackgroundTerminalsTerminateResponse { terminated: false });
        }
        let terminated = thread.terminate_background_terminal(process_id).await;
        Ok(ThreadBackgroundTerminalsTerminateResponse { terminated })
    }

    pub(crate) async fn thread_command_output_read(
        &self,
        params: ThreadCommandOutputReadParams,
    ) -> Result<ThreadCommandOutputReadResponse, JSONRPCErrorError> {
        use ThreadCommandOutputReadStatus::{Available, Incomplete, Unavailable};

        let ThreadCommandOutputReadParams {
            thread_id,
            turn_id,
            item_id,
            cursor,
        } = params;
        let thread_id = parse_thread_id_for_request(&thread_id)?;
        let no_data = |status| ThreadCommandOutputReadResponse {
            status,
            data_base64: None,
            next_cursor: None,
            capture_complete: None,
        };
        let (cursor_owner, expected_sha256, offset) = match cursor.as_deref() {
            None => (None, None, 0),
            Some(cursor) => {
                let invalid_cursor = || invalid_request("invalid command output cursor");
                if cursor.len() > 135 {
                    return Err(invalid_cursor());
                }
                let (rest, offset) = cursor.rsplit_once(':').ok_or_else(invalid_cursor)?;
                let (owner, sha256) = rest.rsplit_once(':').ok_or_else(invalid_cursor)?;
                let offset = offset.parse::<u64>().map_err(|_| invalid_cursor())?;
                if owner.is_empty()
                    || sha256.len() != 64
                    || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                    || offset == 0
                {
                    return Err(invalid_cursor());
                }
                (Some(owner), Some(sha256), offset)
            }
        };

        // Resolve through the live projection or the same turn-scoped durable
        // projection as thread/items/list. A cursor alone is never authority.
        let Some(artifact_id) = self
            .command_output_artifact_id(thread_id, &turn_id, &item_id)
            .await?
        else {
            return Ok(no_data(Unavailable));
        };
        if cursor_owner.is_some_and(|owner| owner != artifact_id) {
            return Ok(no_data(Incomplete));
        }
        let page = read_retained_command_output_page(
            self.config.codex_home.as_path(),
            &thread_id.to_string(),
            &artifact_id,
            offset,
            expected_sha256,
        )
        .await;
        Ok(match page {
            RetainedCommandOutputPage::Available {
                bytes,
                source_sha256,
                next_offset,
                capture_complete,
            } => ThreadCommandOutputReadResponse {
                status: Available,
                data_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
                capture_complete: Some(capture_complete),
                next_cursor: next_offset
                    .map(|offset| format!("{artifact_id}:{source_sha256}:{offset}")),
            },
            RetainedCommandOutputPage::Incomplete => no_data(Incomplete),
            RetainedCommandOutputPage::Unavailable => no_data(Unavailable),
        })
    }

    async fn command_output_artifact_id(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        item_id: &str,
    ) -> Result<Option<String>, JSONRPCErrorError> {
        let registered = self.thread_state_manager.existing_thread_state(thread_id).await;
        let live_in_progress = if let Some(state) = registered.as_ref() {
            let state = state.lock().await;
            if let Some(artifact_id) = state.command_output_artifact_id(turn_id, item_id) {
                return Ok(Some(artifact_id.to_owned()));
            }
            state.in_progress_turn_id().is_some()
        } else {
            false
        };
        if !live_in_progress {
            match self
                .thread_store
                .command_output_artifact_id(thread_id, turn_id.to_owned(), item_id.to_owned())
                .await
            {
                Ok(artifact_id) => return Ok(artifact_id),
                // A live writer without a persisted rollout still needs the
                // same materialization/error handling as thread/items/list.
                Err(ThreadStoreError::ThreadNotFound { thread_id: missing })
                    if missing == thread_id
                        && self.thread_manager.get_thread(thread_id).await.is_ok() => {}
                Err(err) => {
                    return Err(thread_read_view_error(thread_list_history_load_error(
                        thread_id,
                        HistoryPageKind::Items,
                        err,
                    )));
                }
            }
        }
        let mut cursor = None;
        loop {
            let page = self
                .thread_items_list(ThreadItemsListParams {
                    thread_id: thread_id.to_string(),
                    turn_id: Some(turn_id.to_owned()),
                    cursor,
                    limit: Some(100),
                    sort_direction: Some(SortDirection::Desc),
                })
                .await?;
            if let Some(item) = page.data.into_iter().find(|item| item.id() == item_id) {
                return Ok(item.command_output_artifact_id().map(str::to_owned));
            }
            let Some(next_cursor) = page.next_cursor else {
                return Ok(None);
            };
            cursor = Some(next_cursor);
        }
    }
}
