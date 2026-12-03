use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_exec_server_protocol::JSONRPCErrorError;
use codex_exec_server_protocol::RequestId;
use serde_json::to_value;
use std::collections::HashMap;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::ExecServerRuntimePaths;
use crate::client::http_client::PendingReqwestHttpBodyStream;
use crate::client::http_client::ReqwestHttpRequestRunner;
use crate::protocol::EnvironmentInfo;
use crate::protocol::ExecParams;
use crate::protocol::ExecResponse;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsCanonicalizeResponse;
use crate::protocol::FsCloseParams;
use crate::protocol::FsCloseResponse;
use crate::protocol::FsCopyParams;
use crate::protocol::FsCopyResponse;
use crate::protocol::FsCreateDirectoryParams;
use crate::protocol::FsCreateDirectoryResponse;
use crate::protocol::FsGetMetadataParams;
use crate::protocol::FsGetMetadataResponse;
use crate::protocol::FsOpenParams;
use crate::protocol::FsOpenResponse;
use crate::protocol::FsReadBlockParams;
use crate::protocol::FsReadBlockResponse;
use crate::protocol::FsReadDirectoryParams;
use crate::protocol::FsReadDirectoryResponse;
use crate::protocol::FsReadFileBoundedParams;
use crate::protocol::FsReadFileBoundedResponse;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsReadFileResponse;
use crate::protocol::FsRemoveParams;
use crate::protocol::FsRemoveResponse;
use crate::protocol::FsWalkParams;
use crate::protocol::FsWalkResponse;
use crate::protocol::FsWriteFileParams;
use crate::protocol::FsWriteFileResponse;
use crate::protocol::HttpRequestParams;
use crate::protocol::InitializeParams;
use crate::protocol::InitializeResponse;
use crate::protocol::ReadParams;
use crate::protocol::ReadResponse;
use crate::protocol::SignalParams;
use crate::protocol::SignalResponse;
use crate::protocol::TerminateParams;
use crate::protocol::TerminateResponse;
use crate::protocol::WriteParams;
use crate::protocol::WriteResponse;
use crate::rpc::RpcNotificationSender;
use crate::rpc::internal_error;
use crate::rpc::invalid_params;
use crate::rpc::invalid_request;
use crate::server::file_system_handler::FileSystemHandler;
use crate::server::session_registry::SessionHandle;
use crate::server::session_registry::SessionRegistry;

pub(crate) struct ExecServerHandler {
    session_registry: Arc<SessionRegistry>,
    notifications: RpcNotificationSender,
    session: StdMutex<Option<SessionHandle>>,
    active_body_stream_ids: Mutex<HashMap<String, (RequestId, CancellationToken)>>,
    active_checksums: Arc<StdMutex<HashMap<String, CancellationToken>>>,
    background_task_shutdown: CancellationToken,
    background_tasks: TaskTracker,
    file_system: FileSystemHandler,
    runtime_paths: ExecServerRuntimePaths,
    initialize_requested: AtomicBool,
    initialized: AtomicBool,
}

/// One admitted cancellable checksum; dropping it releases its `cancelId`.
pub(crate) struct ChecksumCancellation {
    active: Arc<StdMutex<HashMap<String, CancellationToken>>>,
    cancel_id: String,
    token: CancellationToken,
}

impl ChecksumCancellation {
    pub(crate) async fn cancelled(&self) {
        self.token.cancelled().await;
    }
}

impl Drop for ChecksumCancellation {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.cancel_id);
    }
}

impl ExecServerHandler {
    pub(crate) fn new(
        session_registry: Arc<SessionRegistry>,
        notifications: RpcNotificationSender,
        runtime_paths: ExecServerRuntimePaths,
    ) -> Self {
        Self {
            session_registry,
            notifications,
            session: StdMutex::new(None),
            active_body_stream_ids: Mutex::new(HashMap::new()),
            active_checksums: Arc::default(),
            background_task_shutdown: CancellationToken::new(),
            background_tasks: TaskTracker::new(),
            file_system: FileSystemHandler::new(runtime_paths.clone()),
            runtime_paths,
            initialize_requested: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.background_task_shutdown.cancel();
        self.background_tasks.close();
        self.background_tasks.wait().await;
        self.file_system.shutdown().await;
        if let Some(session) = self.session() {
            session.detach().await;
        }
    }

    pub(crate) fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    pub(crate) fn is_session_attached(&self) -> bool {
        self.session()
            .is_none_or(|session| session.is_session_attached())
    }

    pub(crate) async fn initialize(
        &self,
        params: InitializeParams,
    ) -> Result<InitializeResponse, JSONRPCErrorError> {
        if self.initialize_requested.swap(true, Ordering::SeqCst) {
            return Err(invalid_request(
                "initialize may only be sent once per connection".to_string(),
            ));
        }

        // Complete fallible preparation before publishing or attaching a session.
        let capability_manifest = match self.capability_manifest_snapshot() {
            Ok(manifest) => manifest,
            Err(error) => {
                self.initialize_requested.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let session = match self
            .session_registry
            .attach(
                params.resume_session_id.clone(),
                self.notifications.clone(),
                self.runtime_paths.clone(),
            )
            .await
        {
            Ok(session) => session,
            Err(error) => {
                self.initialize_requested.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let session_id = session.session_id().to_string();
        tracing::debug!(
            session_id,
            connection_id = %session.connection_id(),
            "exec-server session attached"
        );
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
        Ok(InitializeResponse {
            session_id,
            capability_manifest: Some(capability_manifest),
        })
    }

    pub(crate) fn initialized(&self) -> Result<(), String> {
        if !self.initialize_requested.load(Ordering::SeqCst) {
            return Err("received `initialized` notification before `initialize`".into());
        }
        self.require_session_attached()
            .map_err(|error| error.message)?;
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) async fn exec(&self, params: ExecParams) -> Result<ExecResponse, JSONRPCErrorError> {
        let session = self.require_initialized_for("exec")?;
        session.process().exec(params).await
    }

    pub(crate) async fn reserve_owned_start(
        &self,
        params: &crate::protocol::OwnedProcessParams<ExecParams>,
    ) -> Result<crate::local_process::ProcessStartReservation, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .reserve_owned_start(params)
            .await
    }

    pub(crate) async fn exec_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<ExecParams>,
    ) -> Result<ExecResponse, JSONRPCErrorError> {
        if params.incarnation.is_none() {
            return Err(crate::rpc::invalid_params(
                "owned start requires an incarnation".into(),
            ));
        }
        let reservation = self.reserve_owned_start(&params).await?;
        self.exec_reserved(params.params, reservation).await
    }

    pub(crate) async fn read_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<ReadParams>,
    ) -> Result<ReadResponse, JSONRPCErrorError> {
        let response = self
            .require_initialized_for("exec")?
            .process()
            .read_owned(params)
            .await?;
        self.require_session_attached()?;
        Ok(response)
    }

    pub(crate) async fn write_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<WriteParams>,
    ) -> Result<WriteResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .write_owned(params)
            .await
    }

    pub(crate) async fn close_stdin_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<crate::protocol::CloseStdinParams>,
    ) -> Result<WriteResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?.process().close_stdin_owned(params).await
    }

    pub(crate) async fn signal_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<SignalParams>,
    ) -> Result<SignalResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .signal_owned(params)
            .await
    }

    pub(crate) async fn terminate_owned(
        &self,
        params: crate::protocol::OwnedProcessParams<TerminateParams>,
    ) -> Result<TerminateResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .terminate_owned(params)
            .await
    }

    pub(crate) async fn exec_reserved(
        &self,
        params: ExecParams,
        reservation: crate::local_process::ProcessStartReservation,
    ) -> Result<ExecResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .exec_reserved(params, reservation)
            .await
    }

    pub(crate) async fn terminate_admitted(
        &self,
        params: TerminateParams,
        identity: crate::local_process::ProcessStartIdentity,
    ) -> Result<TerminateResponse, JSONRPCErrorError> {
        self.require_initialized_for("exec")?
            .process()
            .terminate_admitted(params, identity)
            .await
    }

    pub(crate) async fn process_start_identity(
        &self,
        process_id: &crate::ProcessId,
    ) -> Result<Option<crate::local_process::ProcessStartIdentity>, JSONRPCErrorError> {
        Ok(self
            .require_initialized_for("exec")?
            .process()
            .process_start_identity(process_id)
            .await)
    }

    pub(crate) async fn lookup_executable(
        &self,
        params: crate::LookupExecutableParams,
    ) -> Result<crate::LookupExecutableResponse, JSONRPCErrorError> {
        self.require_initialized_for("executable lookup")?;
        let filesystem = crate::LocalFileSystem::with_runtime_paths(self.runtime_paths.clone());
        crate::executable_lookup::lookup_executable(&filesystem, &params)
            .await
            .map_err(|error| invalid_params(error.to_string()))
    }

    pub(crate) async fn environment_info(&self) -> Result<EnvironmentInfo, JSONRPCErrorError> {
        self.require_initialized_for("environment info")?;
        tokio::task::spawn_blocking(EnvironmentInfo::local)
            .await
            .map_err(|error| internal_error(format!("environment info worker failed: {error}")))?
            .map_err(|error| internal_error(format!("environment info unavailable: {error}")))
    }

    pub(crate) async fn lookup_executables(
        &self,
        params: crate::protocol::LookupExecutablesParams,
    ) -> Result<Vec<codex_file_system::FileSystemLookupResult>, JSONRPCErrorError> {
        self.require_initialized_for("executable lookup")?;
        let filesystem = crate::LocalFileSystem::with_runtime_paths(self.runtime_paths.clone());
        crate::executable_lookup::lookup_executables(&filesystem, &params)
            .await.map_err(|error| invalid_params(error.to_string()))
    }

    pub(crate) async fn fs_lookup_batch(
        &self,
        params: crate::protocol::FsLookupBatchParams,
    ) -> Result<Vec<codex_file_system::FileSystemLookupResult>, JSONRPCErrorError> {
        self.require_initialized_for("filesystem lookup")?;
        let filesystem = crate::LocalFileSystem::with_runtime_paths(self.runtime_paths.clone());
        crate::ExecutorFileSystem::lookup_batch(&filesystem, &params.requests, params.sandbox.as_ref())
            .await.map_err(crate::fs_helper::map_fs_error)
    }

    pub(crate) fn capability_manifest(
        &self,
    ) -> Result<crate::protocol::CapabilityManifest, JSONRPCErrorError> {
        self.require_initialized_for("capability discovery")?;
        self.capability_manifest_snapshot()
    }

    fn capability_manifest_snapshot(
        &self,
    ) -> Result<crate::protocol::CapabilityManifest, JSONRPCErrorError> {
        crate::capabilities::manifest(
            &self.runtime_paths,
            "codex-exec-server",
            crate::server::registry::shared_router().request_methods(),
            true,
        ).map_err(|error| internal_error(error.to_string()))
    }

    pub(crate) fn capability_report(
        &self,
        query: crate::protocol::CapabilityQuery,
    ) -> Result<crate::protocol::CapabilityReport, JSONRPCErrorError> {
        self.require_initialized_for("capability discovery")?;
        query.validate().map_err(|error| invalid_params(error.into()))?;
        Ok(crate::protocol::CapabilityReport::new(Some(self.capability_manifest_snapshot()?), query))
    }

    pub(crate) fn revalidate_capabilities(
        &self,
        expected: Option<&str>,
    ) -> Result<(), JSONRPCErrorError> {
        let Some(expected) = expected else {
            return Ok(());
        };
        let current = self.capability_manifest_snapshot()?;
        if expected == current.revision {
            return Ok(());
        }
        Err(JSONRPCErrorError {
            code: crate::protocol::STALE_CAPABILITY_MANIFEST_ERROR_CODE,
            message: "capability manifest changed; no operation ran. Refresh capability discovery before deciding whether to submit a new operation. Support is not permission.".into(),
            data: Some(serde_json::json!({
                "kind": "stale_capability_manifest",
                "effects": "none",
                "expectedRevision": expected,
                "currentRevision": current.revision,
            })),
        })
    }



    pub(crate) async fn http_request(
        self: &Arc<Self>,
        request_id: RequestId,
        params: HttpRequestParams,
    ) -> Result<(), JSONRPCErrorError> {
        self.require_initialized_for("http")?;
        let stream_response = params.stream_response;
        let http_request_id = params.request_id.clone();
        let cancellation = if stream_response {
            let admitted = self
                .active_body_stream_ids
                .lock()
                .await
                .get(&http_request_id)
                .filter(|(id, _)| id == &request_id)
                .map(|(_, token)| token.clone());
            match admitted {
                Some(token) => token,
                None => {
                    self.reserve_http_body_stream(&http_request_id, &request_id)
                        .await?
                }
            }
        } else {
            CancellationToken::new()
        };
        let runner = ReqwestHttpRequestRunner::new(params.timeout_ms, params.redirect_policy);
        let response = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(invalid_request("http/request cancelled".into())),
            response = runner.run(params) => response,
        };
        if response.is_err() && stream_response {
            self.release_http_body_stream(&http_request_id).await;
        }
        let (response, mut pending_stream) = response?;
        let result = match to_value(response) {
            Ok(result) => result,
            Err(err) => {
                if let Some(pending_stream) = pending_stream.take() {
                    self.release_http_body_stream(&pending_stream.request_id)
                        .await;
                }
                return Err(internal_error(err.to_string()));
            }
        };
        if let Err(error) = self.notifications.response(request_id, result).await {
            if let Some(pending_stream) = pending_stream.take() {
                self.release_http_body_stream(&pending_stream.request_id)
                    .await;
            }
            return Err(error);
        }
        if let Some(pending_stream) = pending_stream {
            self.start_http_body_stream(pending_stream).await;
        }
        Ok(())
    }

    pub(crate) async fn fs_read_file(
        &self,
        params: FsReadFileParams,
    ) -> Result<FsReadFileResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_file(params).await
    }

    pub(crate) async fn fs_read_regular_file(
        &self,
        params: FsReadFileParams,
    ) -> Result<Option<FsReadFileResponse>, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_regular_file(params).await
    }

    pub(crate) async fn fs_read_file_bounded(
        &self,
        params: FsReadFileBoundedParams,
    ) -> Result<FsReadFileBoundedResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_file_bounded(params).await
    }

    pub(crate) async fn fs_read_file_range(
        &self, params: crate::protocol::FsReadFileRangeParams,
    ) -> Result<crate::protocol::FsReadFileRangeResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_file_range(params).await
    }

    pub(crate) async fn fs_checksum_file(
        &self,
        params: crate::protocol::FsChecksumFileParams,
    ) -> Result<crate::protocol::FsChecksumFileResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.checksum_file(params).await
    }

    /// Registers a checksum's `cancelId` before the request is queued, so a
    /// cancel that overtakes queued work still reaches it.
    pub(crate) fn reserve_checksum_cancel(
        &self,
        cancel_id: String,
    ) -> Result<ChecksumCancellation, JSONRPCErrorError> {
        let mut active = self
            .active_checksums
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.contains_key(&cancel_id) {
            return Err(invalid_params(format!(
                "fs/checksumFile cancelId `{cancel_id}` is already active"
            )));
        }
        let token = CancellationToken::new();
        active.insert(cancel_id.clone(), token.clone());
        Ok(ChecksumCancellation {
            active: Arc::clone(&self.active_checksums),
            cancel_id,
            token,
        })
    }

    pub(crate) fn cancel_checksum_file(&self, cancel_id: &str) -> Result<(), JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        if let Some(token) = self
            .active_checksums
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cancel_id)
        {
            token.cancel();
        }
        Ok(())
    }

    pub(crate) async fn fs_open(
        &self,
        params: FsOpenParams,
    ) -> Result<FsOpenResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.open(params).await
    }

    pub(crate) async fn fs_read_block(
        &self,
        params: FsReadBlockParams,
    ) -> Result<FsReadBlockResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_block(params).await
    }

    pub(crate) async fn fs_close(
        &self,
        params: FsCloseParams,
    ) -> Result<FsCloseResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.close(params).await
    }

    pub(crate) async fn fs_write_file(
        &self,
        params: FsWriteFileParams,
    ) -> Result<FsWriteFileResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.write_file(params).await
    }

    pub(crate) async fn fs_mutate_file_if_matches(
        &self,
        params: crate::protocol::FsMutateFileIfMatchesParams,
    ) -> Result<crate::protocol::FsMutateFileIfMatchesResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.mutate_file_if_matches(params).await
    }

    pub(crate) async fn fs_create_directory(
        &self,
        params: FsCreateDirectoryParams,
    ) -> Result<FsCreateDirectoryResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.create_directory(params).await
    }

    #[cfg(windows)]
    pub(crate) async fn fs_create_patch_parents(
        &self,
        params: crate::protocol::FsCreatePatchParentsParams,
    ) -> Result<crate::protocol::FsCreatePatchParentsResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.create_patch_parents(params).await
    }

    #[cfg(windows)]
    pub(crate) async fn fs_settle_patch_parents(
        &self,
        params: crate::protocol::FsSettlePatchParentsParams,
    ) -> Result<crate::protocol::FsSettlePatchParentsResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.settle_patch_parents(params).await
    }

    pub(crate) async fn fs_get_metadata(
        &self,
        params: FsGetMetadataParams,
    ) -> Result<FsGetMetadataResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.get_metadata(params).await
    }

    pub(crate) async fn fs_canonicalize(
        &self,
        params: FsCanonicalizeParams,
    ) -> Result<FsCanonicalizeResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.canonicalize(params).await
    }

    pub(crate) async fn fs_read_directory(
        &self,
        params: FsReadDirectoryParams,
    ) -> Result<FsReadDirectoryResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.read_directory(params).await
    }

    pub(crate) async fn fs_walk(
        &self,
        params: FsWalkParams,
    ) -> Result<FsWalkResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.walk(params).await
    }

    pub(crate) async fn fs_remove(
        &self,
        params: FsRemoveParams,
    ) -> Result<FsRemoveResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.remove(params).await
    }

    pub(crate) async fn fs_copy(
        &self,
        params: FsCopyParams,
    ) -> Result<FsCopyResponse, JSONRPCErrorError> {
        self.require_initialized_for("filesystem")?;
        self.file_system.copy(params).await
    }

    fn require_initialized_for(
        &self,
        method_family: &str,
    ) -> Result<SessionHandle, JSONRPCErrorError> {
        if !self.initialize_requested.load(Ordering::SeqCst) {
            return Err(invalid_request(format!(
                "client must call initialize before using {method_family} methods"
            )));
        }
        let session = self.require_session_attached()?;
        if !self.initialized.load(Ordering::SeqCst) {
            return Err(invalid_request(format!(
                "client must send initialized before using {method_family} methods"
            )));
        }
        Ok(session)
    }

    fn require_session_attached(&self) -> Result<SessionHandle, JSONRPCErrorError> {
        let Some(session) = self.session() else {
            return Err(invalid_request(
                "client must call initialize before using methods".to_string(),
            ));
        };
        if session.is_session_attached() {
            return Ok(session);
        }

        Err(invalid_request(
            "session has been resumed by another connection".to_string(),
        ))
    }

    fn session(&self) -> Option<SessionHandle> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn start_http_body_stream(
        self: &Arc<Self>,
        pending_stream: PendingReqwestHttpBodyStream,
    ) {
        let request_id = pending_stream.request_id.clone();
        if self.background_task_shutdown.is_cancelled() {
            self.release_http_body_stream(&request_id).await;
            return;
        }
        let Some((_, cancellation)) = self
            .active_body_stream_ids
            .lock()
            .await
            .get(&request_id)
            .cloned()
        else {
            return;
        };
        let finished_request_id = request_id.clone();
        let handler = Arc::clone(self);
        let notifications = self.notifications.clone();
        let shutdown = self.background_task_shutdown.clone();
        self.background_tasks.spawn(async move {
            tokio::select! {
                _ = shutdown.cancelled() => {}
                _ = cancellation.cancelled() => {}
                _ = ReqwestHttpRequestRunner::stream_body(pending_stream, notifications) => {}
            }
            handler.release_http_body_stream(&finished_request_id).await;
        });
    }

    pub(crate) async fn cancel_http_body_stream(
        &self,
        request_id: &str,
    ) -> Result<(), JSONRPCErrorError> {
        self.require_initialized_for("http")?;
        if let Some((_, cancellation)) = self.active_body_stream_ids.lock().await.get(request_id) {
            cancellation.cancel();
        }
        Ok(())
    }

    async fn release_http_body_stream(&self, request_id: &str) {
        let mut active_body_stream_ids = self.active_body_stream_ids.lock().await;
        active_body_stream_ids.remove(request_id);
    }

    pub(crate) async fn release_rejected_http_body_stream(
        &self,
        request_id: &str,
        rpc_id: &RequestId,
    ) {
        let mut active = self.active_body_stream_ids.lock().await;
        if active.get(request_id).is_some_and(|(id, _)| id == rpc_id) {
            active.remove(request_id);
        }
    }

    pub(crate) async fn reserve_http_body_stream(
        &self,
        request_id: &str,
        rpc_id: &RequestId,
    ) -> Result<CancellationToken, JSONRPCErrorError> {
        let mut active_body_stream_ids = self.active_body_stream_ids.lock().await;
        if active_body_stream_ids.contains_key(request_id) {
            return Err(invalid_params(format!(
                "http/request streamResponse requestId `{request_id}` is already active"
            )));
        }
        if active_body_stream_ids.len() >= crate::connection::CHANNEL_CAPACITY {
            return Err(invalid_request("too many active HTTP streams".into()));
        }
        let cancellation = CancellationToken::new();
        active_body_stream_ids.insert(
            request_id.to_string(),
            (rpc_id.clone(), cancellation.clone()),
        );
        Ok(cancellation)
    }
}

