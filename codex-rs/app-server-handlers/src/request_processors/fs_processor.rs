//! The fs/* RPC operations.

mod errors;
mod observation;

use crate::connection_rpc_gate::ConnectionRpcGate;
use crate::error_code::invalid_request;
use crate::fs_watch::FsWatchManager;
use crate::outgoing_message::ConnectionId;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::FsCopyParams;
use codex_app_server_protocol_types::FsCopyResponse;
use codex_app_server_protocol_types::FsCreateDirectoryParams;
use codex_app_server_protocol_types::FsCreateDirectoryResponse;
use codex_app_server_protocol_types::FsGetMetadataParams;
use codex_app_server_protocol_types::FsGetMetadataResponse;
use codex_app_server_protocol_types::FsReadDirectoryEntry;
use codex_app_server_protocol_types::FsReadDirectoryPageInfo;
use codex_app_server_protocol_types::FsReadDirectoryParams;
use codex_app_server_protocol_types::FsReadDirectoryResponse;
use codex_app_server_protocol_types::FsReadFileParams;
use codex_app_server_protocol_types::FsReadFileRangeParams;
use codex_app_server_protocol_types::FsReadFileRangeResponse;
use codex_app_server_protocol_types::FsReadFileResponse;
use codex_app_server_protocol_types::FsRemoveParams;
use codex_app_server_protocol_types::FsRemoveResponse;
use codex_app_server_protocol_types::FsUnwatchParams;
use codex_app_server_protocol_types::FsUnwatchResponse;
use codex_app_server_protocol_types::FsWatchParams;
use codex_app_server_protocol_types::FsWatchResponse;
use codex_app_server_protocol_types::FsWriteFileParams;
use codex_app_server_protocol_types::FsWriteFileResponse;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_exec_server::CopyOptions;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::RemoveOptions;
use codex_file_system::DEFAULT_READ_DIRECTORY_PAGE_LIMIT;
use codex_file_system::ReadDirectoryPageOptions;
use codex_utils_path_uri::PathUri;
use std::sync::Arc;
use errors::map_fs_error;
use errors::map_metadata_error;
use errors::write_file_size_error;
use observation::FsOutcome;
use observation::finish_fs_observation;
use observation::fs_observation;
use observation::observe_fs_error;

const MAX_READ_DIRECTORY_NAME_BYTES: usize = 10 * 1024 * 1024;
const _: () = assert!(FsReadFileRangeParams::MAX_BYTES == codex_file_system::FILE_RANGE_MAX_BYTES);

#[derive(Clone)]
pub(crate) struct FsRequestProcessor {
    environment_manager: Arc<EnvironmentManager>,
    fs_watch_manager: FsWatchManager,
}

impl FsRequestProcessor {
    pub(crate) fn new(
        environment_manager: Arc<EnvironmentManager>,
        fs_watch_manager: FsWatchManager,
    ) -> Self {
        Self {
            environment_manager,
            fs_watch_manager,
        }
    }

    // Some mobile clients join a Windows package root to an icon that
    // already contains it: /C:\pkg/C:\pkg\assets\icon.png. Recover only
    // that exact duplicate, never a relative path or an unrelated target.
    pub(crate) fn remote_asset_path(path: &str) -> Option<&str> {
        let (root, asset) = path.strip_prefix('/')?.split_once('/')?;
        let drive = root.as_bytes();
        if !drive.first()?.is_ascii_alphabetic() || drive.get(1..3)? != b":\\" {
            return None;
        }
        let name = asset.strip_prefix(root)?.strip_prefix("\\assets\\")?;
        if name.contains(['\\', '/'])
            || !asset[2..].split('\\').skip(1).all(|part| {
                !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains([':', '/', '\0'])
            })
        {
            return None;
        }
        Some(asset)
    }

    fn file_system(&self) -> Arc<dyn ExecutorFileSystem> {
        self.environment_manager.environment().get_filesystem()
    }

    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        self.fs_watch_manager.connection_closed(connection_id).await;
    }

    pub(crate) async fn read_file(
        &self,
        params: FsReadFileParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<FsReadFileResponse, JSONRPCErrorError> {
        let mut observation = fs_observation(diagnostic_operation, "fs/readFile");
        let max_bytes = params.max_bytes.unwrap_or(FsReadFileParams::DEFAULT_BYTES);
        if max_bytes > FsReadFileParams::MAX_BYTES {
            finish_fs_observation(&mut observation, FsOutcome::InvalidSizeLimit, || {
                serde_json::json!({"max_bytes":FsReadFileParams::MAX_BYTES})
            });
            return Err(invalid_request(format!(
                "fs/readFile maxBytes exceeds maximum of {} bytes",
                FsReadFileParams::MAX_BYTES
            )));
        }
        let path = PathUri::from_abs_path(&params.path);
        let bytes = self
            .file_system()
            .read_file_bounded(&path, max_bytes, /*sandbox*/ None)
            .await
            .inspect_err(|error| observe_fs_error(&mut observation, error))
            .map_err(map_fs_error)?
            .ok_or_else(|| {
                finish_fs_observation(&mut observation, FsOutcome::SizeLimitOrChangedDuringRead, || {
                    serde_json::json!({"max_bytes":max_bytes})
                });
                let mut error = invalid_request(format!(
                    "fs/readFile file exceeds maximum size of {max_bytes} bytes or changed while reading"
                ));
                error.data = Some(serde_json::json!({
                    "reason": "fileReadLimitOrRevisionChanged",
                    "maxBytes": max_bytes,
                }));
                error
            })?;
        finish_fs_observation(&mut observation, FsOutcome::Read, || serde_json::json!({"bytes":bytes.len()}));
        Ok(FsReadFileResponse {
            data_base64: STANDARD.encode(bytes),
        })
    }

    pub(crate) async fn read_file_range(
        &self,
        params: FsReadFileRangeParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<FsReadFileRangeResponse, JSONRPCErrorError> {
        let mut observation = fs_observation(diagnostic_operation, "fs/readFileRange");
        let max_bytes = codex_file_system::FILE_RANGE_MAX_BYTES;
        if params.len > max_bytes {
            finish_fs_observation(&mut observation, FsOutcome::RangeLimit, || serde_json::json!({"max_bytes":max_bytes}));
            return Err(invalid_request(format!(
                "fs/readFileRange len exceeds maximum of {max_bytes} bytes"
            )));
        }
        let path = PathUri::from_abs_path(&params.path);
        let read = self
            .file_system()
            .read_file_range(
                &path,
                params.start,
                params.len,
                params.expected_revision.as_deref(),
                /*sandbox*/ None,
            )
            .await
            .inspect_err(|error| observe_fs_error(&mut observation, error))
            .map_err(map_fs_error)?;
        finish_fs_observation(&mut observation, FsOutcome::Read, || serde_json::json!({
            "bytes":read.bytes.len(), "file_bytes":read.file_bytes,
            "start":params.start, "requested_bytes":params.len,
            "expected_revision_supplied":params.expected_revision.is_some()}));
        Ok(FsReadFileRangeResponse {
            data_base64: STANDARD.encode(read.bytes),
            file_bytes: read.file_bytes,
            revision: read.revision,
        })
    }

    pub(crate) async fn write_file(
        &self,
        params: FsWriteFileParams,
    ) -> Result<FsWriteFileResponse, JSONRPCErrorError> {
        if params.data_base64.len() > FsWriteFileParams::MAX_BASE64_BYTES {
            return Err(write_file_size_error());
        }
        let bytes = STANDARD.decode(params.data_base64).map_err(|err| {
            invalid_request(format!(
                "fs/writeFile requires valid base64 dataBase64: {err}"
            ))
        })?;
        if bytes.len() > FsWriteFileParams::MAX_DECODED_BYTES {
            return Err(write_file_size_error());
        }
        let path = PathUri::from_abs_path(&params.path);
        self.file_system()
            .write_file(&path, bytes, /*sandbox*/ None)
            .await
            .map_err(map_fs_error)?;
        Ok(FsWriteFileResponse {})
    }

    pub(crate) async fn create_directory(
        &self,
        params: FsCreateDirectoryParams,
    ) -> Result<FsCreateDirectoryResponse, JSONRPCErrorError> {
        let path = PathUri::from_abs_path(&params.path);
        self.file_system()
            .create_directory(
                &path,
                CreateDirectoryOptions {
                    recursive: params.recursive.unwrap_or(true),
                },
                /*sandbox*/ None,
            )
            .await
            .map_err(map_fs_error)?;
        Ok(FsCreateDirectoryResponse {})
    }

    pub(crate) async fn get_metadata(
        &self,
        params: FsGetMetadataParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<FsGetMetadataResponse, JSONRPCErrorError> {
        let mut observation = fs_observation(diagnostic_operation, "fs/getMetadata");
        let path = PathUri::from_abs_path(&params.path);
        let metadata = self
            .file_system()
            .get_metadata(&path, /*sandbox*/ None)
            .await
            .inspect_err(|error| observe_fs_error(&mut observation, error))
            .map_err(map_metadata_error)?;
        finish_fs_observation(&mut observation, FsOutcome::MetadataRead, || serde_json::json!({
            "file_bytes":metadata.size, "is_file":metadata.is_file,
            "is_directory":metadata.is_directory, "is_symlink":metadata.is_symlink}));
        Ok(FsGetMetadataResponse {
            is_directory: metadata.is_directory,
            is_file: metadata.is_file,
            is_symlink: metadata.is_symlink,
            size: metadata.size,
            created_at_ms: metadata.created_at_ms,
            modified_at_ms: metadata.modified_at_ms,
        })
    }

    pub(crate) async fn read_directory(
        &self,
        params: FsReadDirectoryParams,
        diagnostic_operation: Option<&str>,
    ) -> Result<FsReadDirectoryResponse, JSONRPCErrorError> {
        let mut observation = fs_observation(diagnostic_operation, "fs/readDirectory");
        if let Some(operation) = diagnostic_operation {
            let _ = codex_protocol::timing::observations::record(
                "mobile_directory_path_decoded", "", "", operation,
                Self::directory_path_facts(Some(&params.path.as_path().to_string_lossy())),
            );
        }
        let path = PathUri::from_abs_path(&params.path);
        let file_system = self.file_system();
        if let Some(pagination) = params.pagination {
            let page = file_system
                .read_directory_page(
                    &path,
                    ReadDirectoryPageOptions {
                        limit: pagination.limit.unwrap_or(DEFAULT_READ_DIRECTORY_PAGE_LIMIT),
                        cursor: pagination.cursor,
                    },
                    /*sandbox*/ None,
                )
                .await
                .inspect_err(|error| observe_fs_error(&mut observation, error))
                .map_err(map_fs_error)?;
            finish_fs_observation(&mut observation, FsOutcome::DirectoryPageRead, || {
                serde_json::json!({
                    "entry_count": page.entries.len(),
                    "has_more": page.next_cursor.is_some()
                })
            });
            return Ok(FsReadDirectoryResponse {
                entries: page.entries.into_iter().map(app_directory_entry).collect(),
                pagination: Some(FsReadDirectoryPageInfo {
                    next_cursor: page.next_cursor,
                }),
            });
        }

        // Requests without a cursor contract must never succeed with a prefix.
        let max_entries = FsReadDirectoryResponse::MAX_ENTRIES;
        let batch = file_system
            .read_directory_bounded(&path, max_entries + 1, /*sandbox*/ None)
            .await
            .inspect_err(|error| observe_fs_error(&mut observation, error))
            .map_err(map_fs_error)?;
        let entries = batch.entries;
        if batch.limit_reached || entries.len() > max_entries
            || entries.iter().try_fold(0usize, |bytes, entry| bytes.checked_add(entry.file_name.len()))
                .is_none_or(|bytes| bytes > MAX_READ_DIRECTORY_NAME_BYTES)
        {
            finish_fs_observation(&mut observation, FsOutcome::ResponseBudgetExceeded, || serde_json::json!({
                "entry_count":entries.len(), "entry_limit_reached":batch.limit_reached}));
            return Err(invalid_request(
                "fs/readDirectory exceeds the directory response budget; set pagination to read a page",
            ));
        }
        finish_fs_observation(&mut observation, FsOutcome::DirectoryRead, || {
            let git_entry = entries.iter().find(|entry| entry.file_name == ".git");
            serde_json::json!({"entry_count":entries.len(),
                "git_entry_present":git_entry.is_some(),
                "git_entry_is_directory":git_entry.map(|entry| entry.is_directory),
                "git_entry_is_file":git_entry.map(|entry| entry.is_file)})
        });
        Ok(FsReadDirectoryResponse {
            entries: entries.into_iter().map(app_directory_entry).collect(),
            pagination: None,
        })
    }

    pub(crate) async fn remove(
        &self,
        params: FsRemoveParams,
    ) -> Result<FsRemoveResponse, JSONRPCErrorError> {
        let path = PathUri::from_abs_path(&params.path);
        self.file_system()
            .remove(
                &path,
                RemoveOptions {
                    recursive: params.recursive.unwrap_or(true),
                    force: params.force.unwrap_or(true),
                },
                /*sandbox*/ None,
            )
            .await
            .map_err(map_fs_error)?;
        Ok(FsRemoveResponse {})
    }

    pub(crate) async fn copy(
        &self,
        params: FsCopyParams,
    ) -> Result<FsCopyResponse, JSONRPCErrorError> {
        let source_path = PathUri::from_abs_path(&params.source_path);
        let destination_path = PathUri::from_abs_path(&params.destination_path);
        self.file_system()
            .copy(
                &source_path,
                &destination_path,
                CopyOptions {
                    recursive: params.recursive,
                },
                /*sandbox*/ None,
            )
            .await
            .map_err(map_fs_error)?;
        Ok(FsCopyResponse {})
    }

    pub(crate) async fn watch(
        &self,
        connection_id: ConnectionId,
        params: FsWatchParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<FsWatchResponse, JSONRPCErrorError> {
        self.fs_watch_manager
            .watch_with_gate(connection_id, params, rpc_gate)
            .await
    }

    pub(crate) async fn unwatch(
        &self,
        connection_id: ConnectionId,
        params: FsUnwatchParams,
    ) -> Result<FsUnwatchResponse, JSONRPCErrorError> {
        self.fs_watch_manager.unwatch(connection_id, params).await
    }
}

fn app_directory_entry(entry: codex_file_system::ReadDirectoryEntry) -> FsReadDirectoryEntry {
    FsReadDirectoryEntry {
        file_name: entry.file_name,
        is_directory: entry.is_directory,
        is_file: entry.is_file,
    }
}
