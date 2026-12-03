use std::sync::Arc;

use crate::protocol::ENVIRONMENT_INFO_METHOD;
use crate::protocol::EXEC_METHOD;
use crate::protocol::EXEC_READ_METHOD;
use crate::protocol::EXEC_SIGNAL_METHOD;
use crate::protocol::EXEC_TERMINATE_METHOD;
use crate::protocol::EXEC_WRITE_METHOD;
use crate::protocol::ExecParams;
use crate::protocol::FS_CANONICALIZE_METHOD;
use crate::protocol::FS_CLOSE_METHOD;
use crate::protocol::FS_COPY_METHOD;
use crate::protocol::FS_CREATE_DIRECTORY_METHOD;
use crate::protocol::FS_GET_METADATA_METHOD;
use crate::protocol::FS_OPEN_METHOD;
use crate::protocol::FS_READ_BLOCK_METHOD;
use crate::protocol::FS_READ_DIRECTORY_METHOD;
use crate::protocol::FS_READ_FILE_BOUNDED_METHOD;
use crate::protocol::FS_READ_FILE_METHOD;
use crate::protocol::FS_REMOVE_METHOD;
use crate::protocol::FS_WALK_METHOD;
use crate::protocol::FS_WRITE_FILE_METHOD;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsCloseParams;
use crate::protocol::FsCopyParams;
use crate::protocol::FsCreateDirectoryParams;
use crate::protocol::FsGetMetadataParams;
use crate::protocol::FsOpenParams;
use crate::protocol::FsReadBlockParams;
use crate::protocol::FsReadDirectoryParams;
use crate::protocol::FsReadFileBoundedParams;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsRemoveParams;
use crate::protocol::FsWalkParams;
use crate::protocol::FsWriteFileParams;
use crate::protocol::HTTP_REQUEST_METHOD;
use crate::protocol::HttpRequestParams;
use crate::protocol::INITIALIZE_METHOD;
use crate::protocol::INITIALIZED_METHOD;
use crate::protocol::InitializeParams;
use crate::protocol::ReadParams;
use crate::protocol::SignalParams;
use crate::protocol::TerminateParams;
use crate::protocol::WriteParams;
use crate::rpc::RpcRouter;
use crate::server::ExecServerHandler;

pub(crate) fn shared_router() -> Arc<RpcRouter<ExecServerHandler>> {
    static ROUTER: std::sync::OnceLock<Arc<RpcRouter<ExecServerHandler>>> = std::sync::OnceLock::new();
    Arc::clone(ROUTER.get_or_init(|| Arc::new(build_router())))
}

pub(crate) fn build_router() -> RpcRouter<ExecServerHandler> {
    let mut router = RpcRouter::new();
    router.notification(
        INITIALIZED_METHOD,
        |handler: Arc<ExecServerHandler>, _params: serde_json::Value| async move {
            handler.initialized()
        },
    );
    router.request(
        INITIALIZE_METHOD,
        |handler: Arc<ExecServerHandler>, params: InitializeParams| async move {
            handler.initialize(params).await
        },
    );
    router.request(
        crate::protocol::HTTP_REQUEST_CANCEL_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::HttpRequestCancelParams| async move {
            handler.cancel_http_body_stream(&params.request_id).await
        },
    );
    router.request_with_id(
        HTTP_REQUEST_METHOD,
        |handler: Arc<ExecServerHandler>, request_id, params: HttpRequestParams| async move {
            handler.http_request(request_id, params).await
        },
    );
    router.request(
        EXEC_METHOD,
        |handler: Arc<ExecServerHandler>, params: ExecParams| async move { handler.exec(params).await },
    );
    router.request(
        crate::protocol::EXEC_OWNED_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<ExecParams>| async move {
            handler.exec_owned(params).await
        },
    );
    router.request(
        crate::protocol::LOOKUP_EXECUTABLE_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::LookupExecutableParams| async move {
            handler.lookup_executable(params).await
        },
    );
    router.request(
        crate::protocol::LOOKUP_EXECUTABLES_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::LookupExecutablesParams| async move {
            handler.lookup_executables(params).await
        },
    );
    router.request(
        crate::protocol::FS_LOOKUP_BATCH_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::FsLookupBatchParams| async move {
            handler.fs_lookup_batch(params).await
        },
    );
    router.request(
        ENVIRONMENT_INFO_METHOD,
        |handler: Arc<ExecServerHandler>, _params: ()| async move { handler.environment_info().await },
    );
    router.request(
        crate::protocol::CAPABILITY_MANIFEST_METHOD,
        |handler: Arc<ExecServerHandler>, _params: ()| async move { handler.capability_manifest() },
    );
    router.request(
        crate::protocol::CAPABILITY_QUERY_METHOD,
        |handler: Arc<ExecServerHandler>, query: crate::protocol::CapabilityQuery| async move {
            handler.capability_report(query)
        },
    );
    router.request(
        EXEC_READ_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<ReadParams>| async move {
            handler.read_owned(params).await
        },
    );
    router.request(
        EXEC_WRITE_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<WriteParams>| async move {
            handler.write_owned(params).await
        },
    );
    router.request(
        crate::protocol::EXEC_CLOSE_STDIN_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<crate::protocol::CloseStdinParams>| async move {
            handler.close_stdin_owned(params).await
        },
    );
    router.request(
        EXEC_SIGNAL_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<SignalParams>| async move {
            handler.signal_owned(params).await
        },
    );
    router.request(
        EXEC_TERMINATE_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::OwnedProcessParams<TerminateParams>| async move {
            handler.terminate_owned(params).await
        },
    );
    router.request(
        FS_READ_FILE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsReadFileParams| async move {
            handler.fs_read_file(params).await
        },
    );
    router.request(
        crate::file_read::FS_READ_REGULAR_FILE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsReadFileParams| async move {
            handler.fs_read_regular_file(params).await
        },
    );
    router.request(
        crate::protocol::FS_READ_FILE_RANGE_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::FsReadFileRangeParams| async move {
            handler.fs_read_file_range(params).await
        },
    );
    router.request(
        crate::protocol::FS_CHECKSUM_FILE_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::FsChecksumFileParams| async move {
            handler.fs_checksum_file(params).await
        },
    );
    router.request(
        crate::protocol::FS_CHECKSUM_FILE_CANCEL_METHOD,
        |handler: Arc<ExecServerHandler>, params: crate::protocol::FsChecksumFileCancelParams| async move {
            handler.cancel_checksum_file(&params.cancel_id)
        },
    );
    router.request(
        FS_READ_FILE_BOUNDED_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsReadFileBoundedParams| async move {
            handler.fs_read_file_bounded(params).await
        },
    );
    router.request(
        FS_OPEN_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsOpenParams| async move {
            handler.fs_open(params).await
        },
    );
    router.request(
        FS_READ_BLOCK_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsReadBlockParams| async move {
            handler.fs_read_block(params).await
        },
    );
    router.request(
        FS_CLOSE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsCloseParams| async move {
            handler.fs_close(params).await
        },
    );
    router.request(
        FS_WRITE_FILE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsWriteFileParams| async move {
            handler.fs_write_file(params).await
        },
    );
    router.request(
        crate::protocol::FS_MUTATE_FILE_IF_MATCHES_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::FsMutateFileIfMatchesParams| async move {
            handler.fs_mutate_file_if_matches(params).await
        },
    );
    router.request(
        crate::protocol::FS_MUTATE_FILE_IF_MATCHES_RETAINED_METHOD,
        |handler: Arc<ExecServerHandler>,
         params: crate::protocol::FsMutateFileIfMatchesParams| async move {
            handler.fs_mutate_file_if_matches(params).await
        },
    );
    router.request(
        FS_CREATE_DIRECTORY_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsCreateDirectoryParams| async move {
            handler.fs_create_directory(params).await
        },
    );
    #[cfg(windows)]
    {
        router.request(
            crate::protocol::FS_CREATE_PATCH_PARENTS_METHOD,
            |handler: Arc<ExecServerHandler>,
             params: crate::protocol::FsCreatePatchParentsParams| async move {
                handler.fs_create_patch_parents(params).await
            },
        );
        router.request(
            crate::protocol::FS_SETTLE_PATCH_PARENTS_METHOD,
            |handler: Arc<ExecServerHandler>,
             params: crate::protocol::FsSettlePatchParentsParams| async move {
                handler.fs_settle_patch_parents(params).await
            },
        );
    }
    router.request(
        FS_GET_METADATA_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsGetMetadataParams| async move {
            handler.fs_get_metadata(params).await
        },
    );
    router.request(
        FS_CANONICALIZE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsCanonicalizeParams| async move {
            handler.fs_canonicalize(params).await
        },
    );
    router.request(
        FS_READ_DIRECTORY_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsReadDirectoryParams| async move {
            handler.fs_read_directory(params).await
        },
    );
    router.request(
        FS_WALK_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsWalkParams| async move {
            handler.fs_walk(params).await
        },
    );
    router.request(
        FS_REMOVE_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsRemoveParams| async move {
            handler.fs_remove(params).await
        },
    );
    router.request(
        FS_COPY_METHOD,
        |handler: Arc<ExecServerHandler>, params: FsCopyParams| async move {
            handler.fs_copy(params).await
        },
    );
    router
}
