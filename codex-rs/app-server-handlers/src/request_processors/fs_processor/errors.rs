//! Owns how a file-system failure is reported to the client.

use std::io;

use codex_app_server_protocol_types::FsWriteFileParams;
use codex_app_server_protocol_types::JSONRPCErrorError;

use crate::error_code::internal_error;
use crate::error_code::invalid_request;

fn metadata_error_kind(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::InvalidInput => "invalid_input",
        io::ErrorKind::AlreadyExists => "already_exists",
        io::ErrorKind::NotADirectory => "not_directory",
        io::ErrorKind::IsADirectory => "is_directory",
        io::ErrorKind::Unsupported => "unsupported",
        io::ErrorKind::Interrupted => "interrupted",
        io::ErrorKind::TimedOut => "timed_out",
        _ => "other",
    }
}

pub(super) fn map_metadata_error(source: io::Error) -> JSONRPCErrorError {
    let kind = metadata_error_kind(source.kind());
    let os_error_code = source.raw_os_error();
    let mut error = map_fs_error(source);
    let data = error.data.get_or_insert_with(|| serde_json::json!({}));
    if let Some(data) = data.as_object_mut() {
        data.insert("kdrFs".to_owned(), serde_json::json!({
            "version": 1, "errorKind": kind, "osErrorCode": os_error_code
        }));
    }
    error
}

pub(super) fn write_file_size_error() -> JSONRPCErrorError {
    invalid_request(format!(
        "fs/writeFile data exceeds maximum size of {} bytes",
        FsWriteFileParams::MAX_DECODED_BYTES
    ))
}

pub(super) fn map_fs_error(err: io::Error) -> JSONRPCErrorError {
    let mut error = if err.kind() == io::ErrorKind::InvalidInput {
        invalid_request(err.to_string())
    } else {
        internal_error(err.to_string())
    };
    if let Some(copy) = codex_file_system::CopyFailure::from_io_error(&err) {
        error.data = Some(serde_json::json!({"copy": copy}));
    }
    error
}
