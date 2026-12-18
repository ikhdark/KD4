mod doctor_report;

use super::Arc;
use super::AuthManager;
use super::ClientResponsePayload;
use super::CodexFeedback;
use super::Config;
use super::FeedbackAttachmentPath;
use super::FeedbackUploadOptions;
use super::FeedbackUploadParams;
use super::FeedbackUploadResponse;
use super::HashSet;
use super::JSONRPCErrorError;
use super::LogDbLayer;
use super::Result;
use super::StateDbHandle;
use super::ThreadId;
use super::ThreadManager;
use super::internal_error;
use super::invalid_request;
use super::warn;

use codex_feedback::FeedbackCollectionOmissions;
use codex_feedback::MAX_FEEDBACK_EXTRA_ATTACHMENT_ATTEMPTS;
use codex_feedback::bounded_feedback_tag;
use futures::FutureExt;
use futures::StreamExt;

const MAX_FEEDBACK_TREE_THREADS: usize = 8;

#[derive(Clone)]
pub(crate) struct FeedbackRequestProcessor {
    auth_manager: Arc<AuthManager>,
    thread_manager: Arc<ThreadManager>,
    config: Arc<Config>,
    feedback: CodexFeedback,
    log_db: Option<LogDbLayer>,
    state_db: Option<StateDbHandle>,
}

impl FeedbackRequestProcessor {
    pub(crate) fn new(
        auth_manager: Arc<AuthManager>,
        thread_manager: Arc<ThreadManager>,
        config: Arc<Config>,
        feedback: CodexFeedback,
        log_db: Option<LogDbLayer>,
        state_db: Option<StateDbHandle>,
    ) -> Self {
        Self {
            auth_manager,
            thread_manager,
            config,
            feedback,
            log_db,
            state_db,
        }
    }

    pub(crate) async fn feedback_upload(
        &self,
        params: FeedbackUploadParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.upload_feedback_response(params)
            .await
            .map(|response| Some(response.into()))
    }

    async fn upload_feedback_response(
        &self,
        params: FeedbackUploadParams,
    ) -> Result<FeedbackUploadResponse, JSONRPCErrorError> {
        if !self.config.feedback_enabled {
            return Err(invalid_request(
                "sending feedback is disabled by configuration",
            ));
        }

        let FeedbackUploadParams {
            classification,
            reason,
            thread_id,
            include_logs,
            extra_log_files,
            tags,
        } = params;
        let mut upload_tags = tags.unwrap_or_default();

        let conversation_id = match thread_id.as_deref() {
            Some(thread_id) => match ThreadId::from_string(thread_id) {
                Ok(conversation_id) => Some(conversation_id),
                Err(err) => return Err(invalid_request(format!("invalid thread id: {err}"))),
            },
            None => None,
        };

        if let Some(chatgpt_user_id) = self
            .auth_manager
            .auth_cached()
            .and_then(|auth| auth.get_chatgpt_user_id())
        {
            tracing::info!(target: "feedback_tags", chatgpt_user_id = bounded_feedback_tag(&chatgpt_user_id));
        }
        if let Some(account_id) = self
            .auth_manager
            .auth_cached()
            .and_then(|auth| auth.get_account_id())
        {
            tracing::info!(target: "feedback_tags", account_id = bounded_feedback_tag(&account_id));
        }
        let mut snapshot = self
            .feedback
            .snapshot_with_logs(conversation_id, include_logs);
        let thread_id = snapshot.thread_id.clone();
        let mut seen_attachment_paths = HashSet::new();
        let prepare_logs = async {
            let Some(conversation_id) = conversation_id.filter(|_| include_logs) else {
                return ((Vec::new(), FeedbackCollectionOmissions::default()), None);
            };

            // The query and rollout lookups need the same bounded selection, but only
            // the query needs to wait for the log writer.
            let select_threads = async {
                let (selected, original_len, subtree_unavailable) = match self
                    .thread_manager
                    .newest_agent_subtree_thread_ids(conversation_id, MAX_FEEDBACK_TREE_THREADS - 1)
                    .await
                {
                    Ok((selected, original_len)) => (selected, original_len, false),
                    Err(err) => {
                        warn!(
                            "failed to list feedback subtree for thread_id={conversation_id}: {err}"
                        );
                        (vec![conversation_id], 1, true)
                    }
                };
                if original_len > MAX_FEEDBACK_TREE_THREADS {
                    warn!(
                        "feedback log upload for thread_id={conversation_id:?} truncated from {original_len} threads to root plus the most recent descendants"
                    );
                }
                let omissions = FeedbackCollectionOmissions {
                    subtree_unavailable,
                    unselected_threads: original_len.saturating_sub(selected.len()),
                    ..Default::default()
                };
                (selected, omissions)
            }
            .shared();

            let query_logs = async {
                let state_db_ctx = self.state_db.as_ref()?;
                let log_db = self.log_db.as_ref();
                if log_db.is_some_and(LogDbLayer::has_write_failure) {
                    return None;
                }
                // Bound the flush: it is queued behind pending inserts that may each wait
                // out the SQLite busy timeout. No query can be used if the flush fails.
                let flush = async {
                    if let Some(log_db) = log_db
                        && let Err(err) = log_db
                            .flush_within(codex_state::log_db::REQUEST_FLUSH_TIMEOUT)
                            .await
                    {
                        tracing::warn!(%err, "failed to flush SQLite logs");
                        return false;
                    }
                    true
                };
                let (logs_settled, (feedback_thread_ids, _)) = tokio::join!(flush, select_threads.clone());
                if !logs_settled || log_db.is_some_and(LogDbLayer::has_write_failure) {
                    return None;
                }
                let thread_id_texts = feedback_thread_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                let thread_id_refs = thread_id_texts
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>();
                match state_db_ctx
                    .query_feedback_logs_for_threads(&thread_id_refs)
                    .await
                {
                    Ok(logs) if logs.is_empty() => None,
                    Ok(logs) => Some(logs),
                    Err(err) => {
                        let thread_ids = thread_id_texts.join(", ");
                        warn!(
                            "failed to query feedback logs from sqlite for thread_ids=[{thread_ids}]: {err}"
                        );
                        None
                    }
                }
            };

            let attachment_threads = select_threads.clone();
            let prepare_attachments = async {
                let mut attachment_paths = Vec::new();
                let (selected, mut omissions) = attachment_threads.await;
                let rollout_paths = futures::stream::iter(selected)
                    .map(|feedback_thread_id| async move {
                        (
                            feedback_thread_id,
                            self.thread_manager
                                .resolve_existing_rollout_path(
                                    feedback_thread_id,
                                    /*include_archived*/ true,
                                )
                                .await,
                        )
                    })
                    .buffered(MAX_FEEDBACK_TREE_THREADS);
                futures::pin_mut!(rollout_paths);
                while let Some((feedback_thread_id, result)) = rollout_paths.next().await {
                    let rollout_path = match result {
                        Ok(Some(path)) => path,
                        unresolved => {
                            if let Err(err) = unresolved {
                                warn!(
                                    "failed to resolve rollout path for thread_id={feedback_thread_id}: {err}"
                                );
                            }
                            // A selected thread without a materialized rollout
                            // is omitted just as one whose lookup failed.
                            omissions.unresolved_rollouts = omissions.unresolved_rollouts.saturating_add(1);
                            continue;
                        }
                    };
                    if seen_attachment_paths.insert(rollout_path.clone()) {
                        attachment_paths.push(FeedbackAttachmentPath {
                            path: rollout_path,
                            hydrate_rollout: true,
                            attachment_filename_override: None,
                        });
                    }
                }
                (attachment_paths, omissions)
            };
            tokio::join!(prepare_attachments, query_logs)
        };
        let prepare_doctor = async {
            if include_logs {
                doctor_report::doctor_feedback_report(&self.config).await
            } else {
                None
            }
        };
        let (((mut attachment_paths, collection_omissions), sqlite_feedback_logs), doctor_report) =
            tokio::join!(prepare_logs, prepare_doctor);

        // A failed batch can surface during the query or while doctor is still running.
        // Preserve the independent memory buffer rather than overriding it with stale rows.
        let sqlite_feedback_logs = if self
            .log_db
            .as_ref()
            .is_some_and(LogDbLayer::has_write_failure)
        {
            None
        } else {
            sqlite_feedback_logs
        };
        if include_logs {
            // Flush/query failures can themselves produce diagnostics during collection.
            snapshot.refresh_logs(&self.feedback);
        }

        let mut extra_attachments = Vec::new();
        if let Some(doctor_report) = doctor_report {
            extra_attachments.push(doctor_report.attachment);
            for (key, value) in doctor_report.tags {
                upload_tags.entry(key).or_insert(value);
            }
        }

        // Keep generated reports and selected rollouts ahead of user-supplied paths.
        // Count raw entries against the scan limit so duplicates cannot extend the scan.
        let remaining_attempts = MAX_FEEDBACK_EXTRA_ATTACHMENT_ATTEMPTS
            .saturating_sub(extra_attachments.len() + attachment_paths.len());
        let unexamined_candidates = extra_log_files.map_or(0, |files| {
            let unexamined = files.len().saturating_sub(remaining_attempts);
            for path in files.into_iter().take(remaining_attempts) {
                if seen_attachment_paths.insert(path.clone()) {
                    attachment_paths.push(FeedbackAttachmentPath {
                        path,
                        hydrate_rollout: false,
                        attachment_filename_override: None,
                    });
                }
            }
            unexamined
        });

        let session_source = self.thread_manager.session_source();

        let upload_result = tokio::task::spawn_blocking(move || {
            let tags = (!upload_tags.is_empty()).then_some(&upload_tags);
            snapshot.upload_feedback_with_collection_omissions(
                FeedbackUploadOptions {
                    classification: &classification,
                    reason: reason.as_deref(),
                    tags,
                    include_logs,
                    extra_attachments: &extra_attachments,
                    extra_attachment_paths: &attachment_paths,
                    session_source: Some(session_source),
                    logs_override: sqlite_feedback_logs,
                },
                unexamined_candidates,
                collection_omissions,
            )
        })
        .await;

        let upload_result = match upload_result {
            Ok(result) => result,
            Err(join_err) => {
                return Err(internal_error(format!(
                    "failed to upload feedback: {join_err}"
                )));
            }
        };

        upload_result.map_err(|err| internal_error(format!("failed to upload feedback: {err}")))?;
        Ok(FeedbackUploadResponse { thread_id })
    }
}
