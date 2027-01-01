use super::ThreadRequestProcessor;
use super::core_thread_write_error;
use super::projection::thread_from_stored_thread;
use super::super::projects::project_not_read;
use super::unsupported_thread_store_operation;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexErr;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::StoreClearableField;
use crate::request_processors::StoreGitInfoPatch;
use crate::request_processors::StoreReadThreadParams;
use crate::request_processors::StoreThreadMetadataPatch;
use crate::request_processors::StoredThread;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadMetadataGitInfoUpdateParams;
use crate::request_processors::ThreadMetadataUpdateParams;
use crate::request_processors::ThreadMetadataUpdateResponse;
use crate::request_processors::ThreadNameUpdatedNotification;
use crate::request_processors::ThreadProjectUpdatedNotification;
use crate::request_processors::ThreadSetNameParams;
use crate::request_processors::ThreadSetNameResponse;
use crate::request_processors::ThreadStoreError;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::resolve_thread_status;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use crate::request_processors::warn;
use tracing::Instrument;
use codex_state::project_not_found;
use codex_state::thread_not_found;

impl ThreadRequestProcessor {
    /// Commits a patch. A Git compatibility write that is still pending after the commit is
    /// finished by the store itself, so the saved thread is the answer.
    pub(super) async fn commit_thread_metadata(
        &self,
        thread_id: ThreadId,
        patch: StoreThreadMetadataPatch,
        include_archived: bool,
    ) -> Result<StoredThread, CodexErr> {
        let result = self
            .thread_manager
            .update_thread_metadata(thread_id, patch, include_archived)
            .await;
        if let Err(pending @ CodexErr::GitCompatibilityPending { .. }) = &result {
            warn!(target: super::LOG_TARGET, %thread_id, %pending, "thread metadata is saved; the store finishes its Git compatibility write");
            return self
                .thread_store
                .read_thread(StoreReadThreadParams {
                    thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
                .map_err(|err| CodexErr::Fatal(format!("the change is saved, but the thread cannot be read: {err}")));
        }
        result
    }

    pub(crate) async fn thread_set_name(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadSetNameParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let ThreadSetNameParams { thread_id, name } = params;
        let thread_id = parse_thread_id_for_request(&thread_id)?;
        let Some(name) = codex_thread_store::normalize_thread_name(&name) else {
            return Err(invalid_request("thread name must not be empty"));
        };
        let delivery = self
            .thread_list_state_permit
            .acquire_thread_mutation_delivery(thread_id)
            .await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        // Admission stays cancellable; an admitted durable mutation owns its
        // publication even if the originating connection closes while it commits.
        self.background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let (response, notification) =
                        processor.thread_set_name_response_inner(thread_id, name).await?;
                    drop(permit);
                    processor.outgoing.send_response(request_id, response).await;
                    processor
                        .outgoing
                        .send_server_notification(ServerNotification::ThreadNameUpdated(
                            notification,
                        ))
                        .await;
                    Ok(None)
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("set thread name task failed: {error}")))?
    }

    async fn thread_set_name_response_inner(
        &self,
        thread_id: ThreadId,
        name: String,
    ) -> Result<(ThreadSetNameResponse, ThreadNameUpdatedNotification), JSONRPCErrorError>
    {
        self.commit_thread_metadata(
                thread_id,
                StoreThreadMetadataPatch {
                    name: Some(Some(name.clone())),
                    ..Default::default()
                },
                /*include_archived*/ false,
            )
            .await
            .map_err(|err| core_thread_write_error("set thread name", err))?;

        Ok((
            ThreadSetNameResponse {},
            ThreadNameUpdatedNotification {
                thread_id: thread_id.to_string(),
                thread_name: Some(name),
            },
        ))
    }

    pub(crate) async fn thread_metadata_update(
        &self,
        params: ThreadMetadataUpdateParams,
    ) -> Result<ThreadMetadataUpdateResponse, JSONRPCErrorError> {
        let ThreadMetadataUpdateParams {
            thread_id,
            project_id,
            git_info,
        } = params;
        let thread_uuid = parse_thread_id_for_request(&thread_id)?;
        let thread_id = thread_uuid.to_string();

        if let Some(project_id) = project_id.as_ref()
            && !project_id.is_empty()
        {
            let project = self
                .thread_store
                .read_project(project_id.clone())
                .await
                .map_err(|err| match err {
                    ThreadStoreError::Unsupported { operation } => {
                        unsupported_thread_store_operation(operation)
                    }
                    err => internal_error(project_not_read(&err)),
                })?;
            if project.is_none() {
                return Err(invalid_request(project_not_found(&project_id)));
            }
        }

        if git_info.is_none() && project_id.is_none() {
            return Err(invalid_request(
                "thread metadata update must include at least one field",
            ));
        }

        let git_info = git_info
            .map(
                |ThreadMetadataGitInfoUpdateParams {
                     sha,
                     branch,
                     origin_url,
                 }| {
                    if sha.is_none() && branch.is_none() && origin_url.is_none() {
                        return Err(invalid_request("gitInfo must include at least one field"));
                    }

                    Ok(StoreGitInfoPatch {
                        sha: Self::normalize_thread_metadata_git_field(sha, "gitInfo.sha")?,
                        branch: Self::normalize_thread_metadata_git_field(
                            branch,
                            "gitInfo.branch",
                        )?,
                        origin_url: Self::normalize_thread_metadata_git_field(
                            origin_url,
                            "gitInfo.originUrl",
                        )?,
                    })
                },
            )
            .transpose()?;

        let project_update: StoreClearableField<String> = if let Some(project_id) = project_id {
            if project_id.is_empty() {
                Some(None)
            } else {
                Some(Some(project_id))
            }
        } else {
            None
        };
        let delivery = self.thread_list_state_permit.acquire_mutation_delivery().await;
        let permit = self.acquire_owned_thread_list_state_permit().await;
        let processor = self.clone();
        let updated_thread = self
            .background_tasks
            .spawn(
                async move {
                    let _delivery = delivery;
                    let previous_project_id = if project_update.is_some() {
                        let previous = processor
                            .thread_store
                            .read_thread(StoreReadThreadParams {
                                thread_id: thread_uuid,
                                include_archived: true,
                                include_history: false,
                            })
                            .await;
                        Some(match previous {
                            Ok(thread) => thread.project_id,
                            // A live deferred writer has no project until its first
                            // metadata commit. Let the live mutation seed its row.
                            Err(ThreadStoreError::ThreadNotFound { .. })
                                if processor.thread_manager.get_thread(thread_uuid).await
                                    .is_ok_and(|thread| thread.is_running()) => None,
                            Err(ThreadStoreError::ThreadNotFound { .. }) => {
                                return Err(invalid_request(thread_not_found(&thread_id)));
                            }
                            Err(err) => return Err(internal_error(format!("failed to read thread metadata: {err}"))),
                        })
                    } else {
                        None
                    };
                    let patch = StoreThreadMetadataPatch {
                        git_info,
                        project_id: project_update.clone(),
                        ..Default::default()
                    };
                    let update_result = processor
                        .commit_thread_metadata(thread_uuid, patch, /*include_archived*/ true)
                        .await;
                    drop(permit);
                    let committed_project_id = update_result
                        .as_ref()
                        .ok()
                        .and_then(|updated_thread| project_update.as_ref().map(|_| &updated_thread.project_id));
                    if let Some(project_id) = committed_project_id
                        && previous_project_id.as_ref() != Some(project_id)
                    {
                        processor
                            .outgoing
                            .send_server_notification(ServerNotification::ThreadProjectUpdated(
                                ThreadProjectUpdatedNotification {
                                    thread_id: thread_id.clone(),
                                    project_id: project_id.clone(),
                                },
                            ))
                            .await;
                    }
                    update_result
                        .map_err(|err| core_thread_write_error("update thread metadata", err))
                }
                .instrument(tracing::Span::current()),
            )
            .await
            .map_err(|error| internal_error(format!("thread metadata update task failed: {error}")))??;
        let (mut thread, _) = thread_from_stored_thread(
            updated_thread,
            &self.config.cwd,
        );
        if let Ok(loaded_thread) = self.thread_manager.get_thread(thread_uuid).await {
            thread.session_id = loaded_thread.session_configured().session_id.to_string();
            super::apply_live_subagent_model(&mut thread, &loaded_thread.config_snapshot().await);
        }
        thread.status = resolve_thread_status(
            self.thread_watch_manager
                .loaded_status_for_thread(&thread.id)
                .await,
            /*has_in_progress_turn*/ false,
        );

        Ok(ThreadMetadataUpdateResponse { thread })
    }

    fn normalize_thread_metadata_git_field(
        value: Option<Option<String>>,
        name: &str,
    ) -> Result<Option<Option<String>>, JSONRPCErrorError> {
        match value {
            Some(Some(value)) => {
                let value = value.trim().to_string();
                if value.is_empty() {
                    return Err(invalid_request(format!("{name} must not be empty")));
                }
                Ok(Some(Some(value)))
            }
            Some(None) => Ok(Some(None)),
            None => Ok(None),
        }
    }
}
