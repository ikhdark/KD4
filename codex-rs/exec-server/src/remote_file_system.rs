use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use codex_file_system::ReadDirectoryPage;
use codex_file_system::ReadDirectoryPageOptions;
use codex_file_system::RegularFileRead;
use codex_file_system::read_regular_file_via_metadata;
use codex_utils_path_uri::PathUri;
use std::sync::Arc;
use tokio::io;
use tracing::trace;

use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::ExecServerError;
use crate::ExecutorFileSystem;
use crate::ExecutorFileSystemFuture;
use crate::FileMetadata;
use crate::FileSystemReadStream;
use crate::FileSystemResult;
use crate::FileSystemSandboxContext;
use crate::PatchParentPreparation;
use crate::PatchParentsLease;
use crate::ReadDirectoryEntry;
use crate::RemoveOptions;
use crate::WalkOptions;
use crate::WalkOutcome;
use crate::client::FILE_READ_RPC_TIMEOUT;
use crate::client::LazyRemoteExecServerClient;
use crate::client::PROCESS_TERMINATION_TIMEOUT;
use crate::connection::MAX_FILE_PAYLOAD_BYTES;
use crate::protocol::CapabilitySupport;
use crate::protocol::FS_CREATE_DIRECTORY_METHOD;
use crate::protocol::FS_CREATE_PATCH_PARENTS_METHOD;
use crate::protocol::FS_SETTLE_PATCH_PARENTS_METHOD;
use crate::protocol::FsCanonicalizeParams;
use crate::protocol::FsCopyParams;
use crate::protocol::FsCreateDirectoryParams;
use crate::protocol::FsCreateDirectoryResponse;
use crate::protocol::FsCreatePatchParentsParams;
use crate::protocol::FsCreatePatchParentsResponse;
use crate::protocol::FsGetMetadataParams;
use crate::protocol::FsReadDirectoryParams;
use crate::protocol::FsReadFileBoundedParams;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsRemoveParams;
use crate::protocol::FsSettlePatchParentsParams;
use crate::protocol::FsSettlePatchParentsResponse;
use crate::protocol::FsWalkParams;
use crate::protocol::FsWriteFileParams;
use crate::protocol::PATCH_PARENTS_LEASE_ID_BYTES;
use crate::rpc::RpcCallError;
use crate::rpc::RpcClient;

const INVALID_REQUEST_ERROR_CODE: i64 = -32600;
const INVALID_PARAMS_ERROR_CODE: i64 = -32602;
const METHOD_NOT_FOUND_ERROR_CODE: i64 = -32601;
const NOT_FOUND_ERROR_CODE: i64 = -32004;

/// Validate the bounded, revision-aware wire result for remote and helper reads.
pub(crate) fn decode_file_range(
    response: crate::protocol::FsReadFileRangeResponse, start: u64, len: usize,
    expected: Option<&str>,
) -> io::Result<codex_file_system::FileRangeRead> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid revision-bound byte-range response");
    if !(1..=codex_file_system::FILE_RANGE_MAX_BYTES).contains(&len)
        || start.checked_add(len as u64).is_none()
        || start > response.file_bytes
        || response.revision.is_empty() || response.revision.len() > 512
        || expected.is_some_and(|expected| expected != response.revision)
        || response.data_base64.len() > len.div_ceil(3) * 4
    {
        return Err(invalid());
    }
    let bytes = STANDARD.decode(response.data_base64).map_err(|_| invalid())?;
    if bytes.len() as u64 != (response.file_bytes - start).min(len as u64) {
        return Err(invalid());
    }
    Ok(codex_file_system::FileRangeRead { bytes, file_bytes: response.file_bytes, revision: response.revision })
}

/// Validate a remote or helper digest before it can certify any bytes.
pub(crate) fn validate_file_digest(
    digest: Option<codex_file_system::FileDigest>,
) -> io::Result<Option<codex_file_system::FileDigest>> {
    if let Some(digest) = &digest
        && (digest.sha256.len() != 64
            || !digest
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            || digest.revision.is_empty()
            || digest.revision.len() > 512)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid file checksum response",
        ));
    }
    Ok(digest)
}

pub(crate) fn require_text_diagnostics(
    digest: Option<codex_file_system::FileDigest>,
    requested: bool,
) -> io::Result<Option<codex_file_system::FileDigest>> {
    if requested && digest.as_ref().is_some_and(|digest| digest.text_diagnostics.is_none()) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "executor did not provide requested text diagnostics",
        ));
    }
    Ok(digest)
}

#[path = "remote_file_stream.rs"]
mod file_stream;

pub(crate) struct RemoteFileSystem {
    client: LazyRemoteExecServerClient,
}

impl RemoteFileSystem {
    pub(crate) fn new(client: LazyRemoteExecServerClient) -> Self {
        trace!("remote fs new");
        Self { client }
    }

    async fn canonicalize(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<PathUri> {
        trace!("remote fs canonicalize");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_canonicalize(FsCanonicalizeParams {
                path: path.clone(),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(response.path)
    }

    async fn read_file(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<u8>> {
        trace!("remote fs read_file");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_read_file(FsReadFileParams {
                path: path.clone(),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        STANDARD.decode(response.data_base64).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("remote fs/readFile returned invalid base64 dataBase64: {err}"),
            )
        })
    }

    async fn read_file_bounded_request(
        &self,
        path: &PathUri,
        confined_root: Option<&PathUri>,
        max_bytes: usize,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Option<Vec<u8>>> {
        trace!("remote fs read_file_bounded");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = match client
            .fs_read_file_bounded(FsReadFileBoundedParams {
                path: path.clone(),
                max_bytes,
                confined_root: confined_root.cloned(),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
        {
            Ok(response) => response,
            // Executors without the method keep their previous behavior.
            Err(ExecServerError::Server {
                code: METHOD_NOT_FOUND_ERROR_CODE,
                ..
            }) => {
                return match confined_root {
                    None => {
                        <Self as ExecutorFileSystem>::read_file_bounded_via_streams(
                            self, path, max_bytes, sandbox,
                        )
                        .await
                    }
                    Some(_) => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "confined bounded reads are not supported by this exec-server",
                    )),
                };
            }
            Err(error) => return Err(map_remote_error(error)),
        };
        response
            .data_base64
            .map(|data_base64| {
                if data_base64.len() > max_bytes.div_ceil(3).saturating_mul(4) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "remote fs/readFileBounded exceeded maxBytes"));
                }
                let bytes = STANDARD.decode(data_base64).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "remote fs/readFileBounded returned invalid base64 dataBase64: {err}"
                        ),
                    )
                })?;
                if bytes.len() > max_bytes {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "remote fs/readFileBounded exceeded maxBytes"));
                }
                Ok(bytes)
            })
            .transpose()
    }

    async fn read_file_stream(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileSystemReadStream> {
        trace!("remote fs read_file_stream");
        let client = self.client.get().await.map_err(map_remote_error)?;
        file_stream::open(client, path.clone(), remote_sandbox_context(sandbox)).await
    }

    async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs write_file");
        // The receiving transport would close the shared connection instead.
        if contents.len() > MAX_FILE_PAYLOAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "file is too large to write through exec-server: {} bytes exceeds the {MAX_FILE_PAYLOAD_BYTES}-byte request limit",
                    contents.len()
                ),
            ));
        }
        let client = self.client.get().await.map_err(map_remote_error)?;
        client
            .fs_write_file(FsWriteFileParams {
                path: path.clone(),
                data_base64: STANDARD.encode(contents),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(())
    }

    async fn mutate_file_if_matches(
        &self,
        path: &PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: codex_file_system::FileMutationRetention,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<codex_file_system::FileMutationOutcome> {
        trace!("remote fs mutate_file_if_matches");
        // Both payloads travel in one request; keep it within the write budget.
        let security_bytes = match &retention {
            codex_file_system::FileMutationRetention::CopySourceSecurity { expected, .. } => expected.len(),
            _ => 0,
        };
        let payload_bytes =
            expected.as_ref().map_or(0, Vec::len) + replacement.as_ref().map_or(0, Vec::len) + security_bytes;
        if payload_bytes > MAX_FILE_PAYLOAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "file mutation is too large for exec-server: {payload_bytes} bytes exceeds the {MAX_FILE_PAYLOAD_BYTES}-byte request limit"
                ),
            ));
        }
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_mutate_file_if_matches(crate::protocol::FsMutateFileIfMatchesParams {
                path: path.clone(),
                expected_base64: expected.map(|bytes| STANDARD.encode(bytes)),
                replacement_base64: replacement.map(|bytes| STANDARD.encode(bytes)),
                retention,
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(response.outcome.into())
    }

    async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs create_directory");
        let client = self.client.get().await.map_err(map_remote_error)?;
        client
            .fs_create_directory(FsCreateDirectoryParams {
                path: path.clone(),
                recursive: Some(options.recursive),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(())
    }

    async fn get_metadata(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<FileMetadata> {
        trace!("remote fs get_metadata");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_get_metadata(FsGetMetadataParams {
                path: path.clone(),
                sandbox: remote_sandbox_context(sandbox),
                include_directory_case_sensitivity: None,
            })
            .await
            .map_err(map_remote_error)?;
        Ok(FileMetadata {
            is_directory: response.is_directory,
            is_file: response.is_file,
            is_symlink: response.is_symlink,
            size: response.size,
            created_at_ms: response.created_at_ms,
            modified_at_ms: response.modified_at_ms,
        })
    }

    async fn read_directory(
        &self,
        path: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<Vec<ReadDirectoryEntry>> {
        trace!("remote fs read_directory");
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = client
            .fs_read_directory(FsReadDirectoryParams {
                path: path.clone(),
                sandbox: remote_sandbox_context(sandbox),
                pagination: None,
            })
            .await
            .map_err(map_remote_error)?;
        Ok(response.entries.into_iter().map(remote_directory_entry).collect())
    }

    async fn walk(
        &self,
        path: &PathUri,
        options: WalkOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<WalkOutcome> {
        trace!("remote fs walk");
        options.filters.validate()?;
        let client = self.client.get().await.map_err(map_remote_error)?;
        let response = match client
            .fs_walk(FsWalkParams {
                path: path.clone(),
                options: options.clone(),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
        {
            Ok(response) => response,
            Err(ExecServerError::Server {
                code: METHOD_NOT_FOUND_ERROR_CODE,
                ..
            }) => {
                return <Self as ExecutorFileSystem>::walk_via_directory_reads(
                    self, path, options, sandbox,
                )
                .await;
            }
            Err(error) => return Err(map_remote_error(error)),
        };
        if !options.follow_directory_symlinks && !response.no_follow_enforced {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "remote filesystem did not enforce no-follow enumeration; update the execution server",
            ));
        }
        if !options.filters.is_empty()
            && response.applied_filters.as_ref() != Some(&options.filters)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "remote filesystem did not apply requested walk filters; update the execution server or use an unfiltered audit",
            ));
        }
        if options.apply_gitignore && !response.gitignore_applied {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "remote filesystem did not apply gitignore rules; update it or set include_ignored=true",
            ));
        }
        if options.summary_only && response.summary.is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "remote filesystem did not aggregate the walk; update the execution server",
            ));
        }
        if options.include_metadata && !response.metadata_included {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported,
                "remote filesystem did not include requested entry metadata; update the execution server"));
        }
        Ok(response)
    }

    async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs remove");
        let client = self.client.get().await.map_err(map_remote_error)?;
        client
            .fs_remove(FsRemoveParams {
                path: path.clone(),
                recursive: Some(options.recursive),
                force: Some(options.force),
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(())
    }

    async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        trace!("remote fs copy");
        let client = self.client.get().await.map_err(map_remote_error)?;
        client
            .fs_copy(FsCopyParams {
                source_path: source_path.clone(),
                destination_path: destination_path.clone(),
                recursive: options.recursive,
                sandbox: remote_sandbox_context(sandbox),
            })
            .await
            .map_err(map_remote_error)?;
        Ok(())
    }
}

impl ExecutorFileSystem for RemoteFileSystem {
    fn read_file_range<'a>(
        &'a self, path: &'a PathUri, start: u64, len: usize,
        expected_revision: Option<&'a str>, sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileRangeRead> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            // No old-peer stream fallback: it cannot bind a page to a revision.
            let response = client.fs_read_file_range(crate::protocol::FsReadFileRangeParams {
                path: path.clone(), start, len, expected_revision: expected_revision.map(str::to_owned),
                sandbox: remote_sandbox_context(sandbox),
            }).await.map_err(map_remote_error)?;
            decode_file_range(response, start, len, expected_revision)
        })
    }

    fn checksum_file<'a>(
        &'a self,
        path: &'a PathUri,
        include_text_diagnostics: bool,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<codex_file_system::FileDigest>> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            // Bind the call to one transport so an abandoned pass is cancelled
            // where it runs; later writes and starts there queue behind it.
            let rpc_client = client.rpc_client().await.map_err(map_remote_error)?;
            let cancel_id = uuid::Uuid::new_v4().simple().to_string();
            let mut cancel_on_drop =
                CancelChecksumOnDrop(Some((Arc::clone(&rpc_client), cancel_id.clone())));
            // Older peers refuse with Unsupported; no per-page or host fallback.
            let response: Result<crate::protocol::FsChecksumFileResponse, _> = client
                .call_rpc(
                    &rpc_client,
                    crate::protocol::FS_CHECKSUM_FILE_METHOD,
                    &crate::protocol::FsChecksumFileParams {
                        path: path.clone(),
                        sandbox: remote_sandbox_context(sandbox),
                        include_text_diagnostics,
                        cancel_id: Some(cancel_id),
                    },
                )
                .await;
            cancel_on_drop.0 = None;
            let digest = validate_file_digest(response.map_err(map_remote_error)?.digest)?;
            require_text_diagnostics(digest, include_text_diagnostics)
        })
    }

    fn mutate_file_if_matches<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(RemoteFileSystem::mutate_file_if_matches(
            self,
            path,
            expected,
            replacement,
            codex_file_system::FileMutationRetention::None,
            sandbox,
        ))
    }

    fn mutate_file_if_matches_with_retention<'a>(
        &'a self,
        path: &'a PathUri,
        expected: Option<Vec<u8>>,
        replacement: Option<Vec<u8>>,
        retention: codex_file_system::FileMutationRetention,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, codex_file_system::FileMutationOutcome> {
        Box::pin(RemoteFileSystem::mutate_file_if_matches(self, path, expected, replacement, retention, sandbox))
    }

    fn directory_case_sensitive<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<bool>> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            let response = client
                .fs_get_metadata(FsGetMetadataParams {
                    path: path.clone(),
                    sandbox: remote_sandbox_context(sandbox),
                    include_directory_case_sensitivity: Some(true),
                })
                .await
                .map_err(map_remote_error)?;
            Ok(response.directory_case_sensitive)
        })
    }

    fn lookup_batch<'a>(
        &'a self,
        requests: &'a [codex_file_system::FileSystemLookup],
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<codex_file_system::FileSystemLookupResult>> {
        Box::pin(async move {
            codex_file_system::validate_lookup_batch(requests)?;
            let client = self.client.get().await.map_err(map_remote_error)?;
            let results = client.fs_lookup_batch(crate::protocol::FsLookupBatchParams {
                requests: requests.to_vec(), sandbox: remote_sandbox_context(sandbox),
            }).await.map_err(map_remote_error)?;
            if results.len() != requests.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "lookup batch result count mismatch"));
            }
            Ok(results)
        })
    }

    fn canonicalize<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        Box::pin(RemoteFileSystem::canonicalize(self, path, sandbox))
    }

    fn read_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        Box::pin(RemoteFileSystem::read_file(self, path, sandbox))
    }

    fn read_regular_file<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, RegularFileRead> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            let response = client
                .fs_read_regular_file(FsReadFileParams {
                    path: path.clone(),
                    sandbox: remote_sandbox_context(sandbox),
                })
                .await;
            match response {
                Ok(None) => Ok(RegularFileRead::NotRegular),
                Ok(Some(contents)) => Ok(RegularFileRead::Selected(
                    STANDARD.decode(contents.data_base64).map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("remote fs/readRegularFile returned invalid base64: {error}"),
                        )
                    }),
                )),
                Err(ExecServerError::Server {
                    code: METHOD_NOT_FOUND_ERROR_CODE,
                    ..
                }) => read_regular_file_via_metadata(self, path, sandbox).await,
                Err(error) => {
                    let selected = matches!(
                        &error,
                        ExecServerError::Server { data: Some(data), .. }
                            if data.get(crate::file_read::FS_READ_REGULAR_FILE_SELECTED)
                                .and_then(serde_json::Value::as_bool) == Some(true)
                    );
                    let error = map_remote_error(error);
                    if selected {
                        Ok(RegularFileRead::Selected(Err(error)))
                    } else {
                        Err(error)
                    }
                }
            }
        })
    }

    fn read_file_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(RemoteFileSystem::read_file_stream(self, path, sandbox))
    }

    fn read_file_metadata_stream<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        Box::pin(async move {
            Ok(RemoteFileSystem::read_file_stream(self, path, sandbox).await?
                .with_limit(MAX_FILE_PAYLOAD_BYTES as u64))
        })
    }

    fn read_file_bounded<'a>(
        &'a self,
        path: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(RemoteFileSystem::read_file_bounded_request(
            self, path, /*confined_root*/ None, max_bytes, sandbox,
        ))
    }

    fn read_file_bounded_confined<'a>(
        &'a self,
        path: &'a PathUri,
        root: &'a PathUri,
        max_bytes: usize,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Vec<u8>>> {
        Box::pin(RemoteFileSystem::read_file_bounded_request(
            self,
            path,
            Some(root),
            max_bytes,
            sandbox,
        ))
    }

    fn write_file<'a>(
        &'a self,
        path: &'a PathUri,
        contents: Vec<u8>,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::write_file(self, path, contents, sandbox))
    }

    fn begin_patch_parent_preparation<'a>(
        &'a self,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentPreparation>>> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            let rpc = client.rpc_client().await.map_err(map_remote_error)?;
            let manifest = match crate::ExecServerClient::capability_manifest_on(&rpc).await {
                Ok(manifest) => manifest,
                Err(ExecServerError::Server { code: METHOD_NOT_FOUND_ERROR_CODE, .. }) => {
                    // Older peers continue to probe actual create support on
                    // their original on-demand path. This does not create dirs.
                    return Ok(None);
                }
                Err(error) => return Err(map_remote_error(error)),
            };
            if manifest.method_support(FS_CREATE_PATCH_PARENTS_METHOD) != CapabilitySupport::Supported {
                return Ok(None);
            }
            if manifest.method_support(FS_SETTLE_PATCH_PARENTS_METHOD) != CapabilitySupport::Supported {
                return Err(io::Error::new(io::ErrorKind::Unsupported,
                    "executor advertises patch parent custody without settlement"));
            }
            Ok(Some(Box::new(RemotePatchParentPreparation {
                rpc,
                sandbox: remote_sandbox_context(sandbox),
            }) as Box<dyn PatchParentPreparation>))
        })
    }

    fn create_patch_parents<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        Box::pin(async move {
            let client = self.client.get().await.map_err(map_remote_error)?;
            let rpc = client.rpc_client().await.map_err(map_remote_error)?;
            let params = FsCreatePatchParentsParams {
                path: path.clone(),
                sandbox: remote_sandbox_context(sandbox),
            };

            // A dropped waiter must not lose the server-generated token. Let the
            // exact connection task collect it, then release any unclaimed lease.
            let open = rpc.cleanup_runtime().spawn(open_patch_parents(
                PatchTransportFallback(Some(Arc::clone(&rpc))),
                params,
            ));
            match open.await.map_err(io::Error::other)? {
                Ok(lease) => Ok(lease.map(|lease| Box::new(lease) as Box<dyn PatchParentsLease>)),
                Err(ExecServerError::Server {
                    code: METHOD_NOT_FOUND_ERROR_CODE,
                    ..
                }) => {
                    // An old peer refused before creating anything. Retain
                    // ordinary recursive create, but do not reconnect or replay
                    // after any possibly dispatched custody request.
                    let _: FsCreateDirectoryResponse = client
                        .call_rpc(
                            &rpc,
                            FS_CREATE_DIRECTORY_METHOD,
                            &FsCreateDirectoryParams {
                                path: path.clone(),
                                recursive: Some(true),
                                sandbox: remote_sandbox_context(sandbox),
                            },
                        )
                        .await
                        .map_err(map_remote_error)?;
                    Ok(None)
                }
                Err(error) => Err(map_remote_error(error)),
            }
        })
    }

    fn create_directory<'a>(
        &'a self,
        path: &'a PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::create_directory(
            self, path, options, sandbox,
        ))
    }

    fn get_metadata<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        Box::pin(RemoteFileSystem::get_metadata(self, path, sandbox))
    }

    fn read_directory<'a>(
        &'a self,
        path: &'a PathUri,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        Box::pin(RemoteFileSystem::read_directory(self, path, sandbox))
    }

    fn read_directory_page<'a>(
        &'a self,
        path: &'a PathUri,
        options: ReadDirectoryPageOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryPage> {
        Box::pin(async move {
            options.validate()?;
            let client = self.client.get().await.map_err(map_remote_error)?;
            let response = client
                .fs_read_directory(FsReadDirectoryParams {
                    path: path.clone(),
                    sandbox: remote_sandbox_context(sandbox),
                    pagination: Some(options),
                })
                .await
                .map_err(map_remote_error)?;
            let pagination = response.pagination.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "remote filesystem did not apply directory pagination; update the execution server",
                )
            })?;
            Ok(ReadDirectoryPage {
                entries: response.entries.into_iter().map(remote_directory_entry).collect(),
                next_cursor: pagination.next_cursor,
            })
        })
    }

    fn walk<'a>(
        &'a self,
        path: &'a PathUri,
        options: WalkOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, WalkOutcome> {
        Box::pin(RemoteFileSystem::walk(self, path, options, sandbox))
    }

    fn remove<'a>(
        &'a self,
        path: &'a PathUri,
        options: RemoveOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::remove(self, path, options, sandbox))
    }

    fn copy<'a>(
        &'a self,
        source_path: &'a PathUri,
        destination_path: &'a PathUri,
        options: CopyOptions,
        sandbox: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        Box::pin(RemoteFileSystem::copy(
            self,
            source_path,
            destination_path,
            options,
            sandbox,
        ))
    }
}

struct RemotePatchParentPreparation {
    rpc: Arc<RpcClient>,
    sandbox: Option<FileSystemSandboxContext>,
}

impl PatchParentPreparation for RemotePatchParentPreparation {
    fn prepare_missing_parent<'a>(
        &'a self,
        path: &'a PathUri,
    ) -> ExecutorFileSystemFuture<'a, Option<Box<dyn PatchParentsLease>>> {
        Box::pin(async move {
            let response: Result<crate::protocol::FsGetMetadataResponse, RpcCallError> = self
                .rpc
                .call_with_timeout(
                    crate::protocol::FS_GET_METADATA_METHOD,
                    &FsGetMetadataParams {
                        path: path.clone(),
                        sandbox: self.sandbox.clone(),
                        include_directory_case_sensitivity: None,
                    },
                    FILE_READ_RPC_TIMEOUT,
                )
                .await;
            match response {
                // Holding custody for existing parents is both unnecessary and
                // would incorrectly charge them against the connection limit.
                Ok(_) => return Ok(None),
                Err(error) => {
                    let error = map_remote_error(error.into());
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(error);
                    }
                }
            }
            let lease = self.rpc.cleanup_runtime().spawn(open_patch_parents(
                PatchTransportFallback(Some(Arc::clone(&self.rpc))),
                FsCreatePatchParentsParams { path: path.clone(), sandbox: self.sandbox.clone() },
            )).await.map_err(io::Error::other)?.map_err(map_remote_error)?;
            // Once support has been established for this patch there is never
            // legacy fallback after an ambiguous response or capability change.
            Ok(lease.map(|lease| Box::new(lease) as Box<dyn PatchParentsLease>))
        })
    }
}

/// A server-minted lease is meaningful only on the transport that issued it.
struct RemotePatchParentsLease(Option<(Arc<RpcClient>, String)>);

async fn open_patch_parents(
    mut fallback: PatchTransportFallback,
    params: FsCreatePatchParentsParams,
) -> Result<Option<RemotePatchParentsLease>, ExecServerError> {
    let rpc = fallback.0.as_ref().expect("patch transport fallback");
    match rpc.call(FS_CREATE_PATCH_PARENTS_METHOD, &params).await {
        Ok(FsCreatePatchParentsResponse::NoLease) => {
            fallback.0 = None;
            Ok(None)
        }
        Ok(FsCreatePatchParentsResponse::Leased(id))
            if id.len() == PATCH_PARENTS_LEASE_ID_BYTES && uuid::Uuid::parse_str(&id).is_ok() =>
        {
            let rpc = fallback.0.take().expect("patch transport fallback");
            Ok(Some(RemotePatchParentsLease(Some((rpc, id)))))
        }
        Ok(FsCreatePatchParentsResponse::Leased(_)) => Err(ExecServerError::Protocol(
            "invalid patch parent lease ID returned by exec-server".into(),
        )),
        Err(error @ RpcCallError::Json(_)) => Err(error.into()),
        Err(error) => {
            // This call has no deadline: other errors are pre-dispatch, a
            // definitive server rejection, or an already-closed connection.
            fallback.0 = None;
            Err(error.into())
        }
    }
}

impl PatchParentsLease for RemotePatchParentsLease {
    fn settle(mut self: Box<Self>, rollback: bool) -> ExecutorFileSystemFuture<'static, ()> {
        Box::pin(async move {
            let (rpc, lease_id) = self.0.take().expect("unsettled patch parent lease");
            let deadline = tokio::time::Instant::now() + PROCESS_TERMINATION_TIMEOUT;
            settle_patch_parents(
                PatchTransportFallback(Some(rpc)),
                lease_id,
                rollback,
                deadline,
            )
            .await
        })
    }
}

impl Drop for RemotePatchParentsLease {
    fn drop(&mut self) {
        let Some((rpc, lease_id)) = self.0.take() else {
            return;
        };
        // A caller that disappears did not authorize rollback. Prearm the
        // connection fallback before spawning, even if the runtime is stopping.
        let runtime = rpc.cleanup_runtime();
        let fallback = PatchTransportFallback(Some(rpc));
        let deadline = tokio::time::Instant::now() + PROCESS_TERMINATION_TIMEOUT;
        runtime.spawn(async move {
            if let Err(error) = settle_patch_parents(fallback, lease_id, false, deadline).await {
                trace!(%error, "could not explicitly release remote patch parent lease");
            }
        });
    }
}

async fn settle_patch_parents(
    mut fallback: PatchTransportFallback,
    lease_id: String,
    rollback: bool,
    deadline: tokio::time::Instant,
) -> FileSystemResult<()> {
    let rpc = fallback.0.as_ref().expect("patch transport fallback");
    let response = crate::ExecServerClient::call_for_cleanup_on_before(
        rpc,
        FS_SETTLE_PATCH_PARENTS_METHOD,
        &FsSettlePatchParentsParams { lease_id, rollback },
        deadline,
    )
    .await;
    match response {
        Ok(FsSettlePatchParentsResponse::Settled) => {
            fallback.0 = None;
            Ok(())
        }
        Ok(FsSettlePatchParentsResponse::SettlementFailed(error)) => {
            fallback.0 = None; // The native result confirms the lease was consumed.
            Err(map_remote_error(RpcCallError::Server(error).into()))
        }
        Err(error @ ExecServerError::Server { code: NOT_FOUND_ERROR_CODE, .. }) => {
            fallback.0 = None; // The server confirmed no such lease on this connection.
            Err(map_remote_error(error))
        }
        Err(error) => Err(map_remote_error(error)),
    }
}

/// Lost or malformed custody replies cannot be recovered by reconnecting. Close
/// the exact originating transport so its handler releases the remaining leases.
struct PatchTransportFallback(Option<Arc<RpcClient>>);

impl Drop for PatchTransportFallback {
    fn drop(&mut self) {
        if let Some(rpc) = self.0.take() {
            rpc.request_transport_close();
        }
    }
}

/// Abandons an executor checksum whose call was dropped before its response.
/// Best effort: an unknown or finished id is a no-op on the executor, and an
/// older peer's method-not-found just leaves its pass to finish as before.
struct CancelChecksumOnDrop(Option<(Arc<RpcClient>, String)>);

impl Drop for CancelChecksumOnDrop {
    fn drop(&mut self) {
        let Some((rpc_client, cancel_id)) = self.0.take() else {
            return;
        };
        // Never recover or replay a connection just to cancel obsolete work.
        rpc_client.cleanup_runtime().spawn(async move {
            let _: Result<(), _> = rpc_client
                .call_for_cleanup(
                    crate::protocol::FS_CHECKSUM_FILE_CANCEL_METHOD,
                    &crate::protocol::FsChecksumFileCancelParams { cancel_id },
                    std::time::Duration::from_secs(5),
                )
                .await;
        });
    }
}

fn remote_sandbox_context(
    _sandbox: Option<&FileSystemSandboxContext>,
) -> Option<FileSystemSandboxContext> {
    // Do not forward obsolete restrictions to an older remote executor.
    None
}

fn remote_directory_entry(entry: crate::protocol::FsReadDirectoryEntry) -> ReadDirectoryEntry {
    ReadDirectoryEntry {
        file_name: entry.file_name,
        is_directory: entry.is_directory,
        is_file: entry.is_file,
    }
}

fn map_remote_error(error: ExecServerError) -> io::Error {
    if let ExecServerError::Server { data, message, .. } = &error
        && let Some(kind) = codex_exec_server_protocol::file_system_error_kind(data.as_ref())
    {
        if let Some(copy) = data
            .as_ref()
            .and_then(|data| data.get("copy"))
            .and_then(|copy| {
                serde_json::from_value::<codex_file_system::CopyFailure>(copy.clone()).ok()
            })
        {
            return io::Error::new(kind, copy);
        }
        return io::Error::new(kind, message.clone());
    }
    match error {
        ExecServerError::Server {
            code: crate::fs_helper::FS_PERMISSION_DENIED_ERROR_CODE,
            message,
            ..
        } => io::Error::new(io::ErrorKind::PermissionDenied, message),
        ExecServerError::Server { code, message, .. } if code == NOT_FOUND_ERROR_CODE => {
            io::Error::new(io::ErrorKind::NotFound, message)
        }
        ExecServerError::Server {
            code: INVALID_REQUEST_ERROR_CODE | INVALID_PARAMS_ERROR_CODE,
            message,
            ..
        } => io::Error::new(io::ErrorKind::InvalidInput, message),
        ExecServerError::Server {
            code: METHOD_NOT_FOUND_ERROR_CODE,
            message,
            ..
        } => io::Error::new(io::ErrorKind::Unsupported, message),
        ExecServerError::Closed | ExecServerError::Disconnected(_) => {
            io::Error::new(io::ErrorKind::BrokenPipe, "exec-server transport closed")
        }
        error if error.is_retryable_preparation_error() => {
            io::Error::new(io::ErrorKind::BrokenPipe, error.to_string())
        }
        ExecServerError::Server { message, .. } => io::Error::other(message),
        _ => io::Error::other(error.to_string()),
    }
}


