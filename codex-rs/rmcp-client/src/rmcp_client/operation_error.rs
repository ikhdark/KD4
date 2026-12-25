//! Owns classifying why an MCP operation failed.

use std::io;
use std::time::Duration;

use super::InitializeTimeoutError;
use crate::stdio_process_error::StdioProcessError;

#[derive(Debug, thiserror::Error)]
pub(super) enum ClientOperationError {
    #[error(transparent)]
    Service(#[from] rmcp::service::ServiceError),
    #[error(
        "MCP tools/call response unavailable; completion unknown; execution may have completed; check its state before retrying: {source}"
    )]
    CompletionUnknown {
        #[source]
        source: anyhow::Error,
    },
    #[error("timed out awaiting {label} after {duration:.0?}{}", if *completion_unknown {
        "; execution may have completed; check its state before retrying"
    } else {
        ""
    })]
    Timeout {
        label: String,
        duration: Duration,
        completion_unknown: bool,
    },
    #[error(
        "MCP server did not answer a liveness ping within {probe:.0?} after an earlier request to it timed out; this tools/call was not sent"
    )]
    Unresponsive { probe: Duration },
    #[error("MCP liveness ping failed; this tools/call was not sent")]
    LivenessProbeFailed,
}

pub(super) fn operation_service_error(error: &anyhow::Error) -> Option<&rmcp::service::ServiceError> {
    // The transparent wrapper exposes its inner error's source, not the
    // ServiceError itself, so inspect the wrapper as well as direct errors.
    error.chain().find_map(|source| {
        if let Some(ClientOperationError::Service(error)) =
            source.downcast_ref::<ClientOperationError>()
        {
            Some(error)
        } else {
            source.downcast_ref::<rmcp::service::ServiceError>()
        }
    })
}

/// Whether an operation failed to use its negotiated transport, as opposed to
/// receiving a protocol error or hitting an operation deadline.
pub fn is_transport_failure(error: &anyhow::Error) -> bool {
    matches!(
        operation_service_error(error),
        Some(rmcp::service::ServiceError::TransportClosed | rmcp::service::ServiceError::TransportSend(_))
    )
}

pub fn is_timeout_error(error: &anyhow::Error) -> bool {
    matches!(
        operation_service_error(error),
        Some(rmcp::service::ServiceError::Timeout { .. })
    ) || error.chain().any(|source| {
        source
            .downcast_ref::<ClientOperationError>()
            .is_some_and(|error| matches!(error, ClientOperationError::Timeout { .. }))
            || source.downcast_ref::<InitializeTimeoutError>().is_some()
            || source.downcast_ref::<io::Error>().is_some_and(|error| {
                error.kind() == io::ErrorKind::TimedOut
            })
            || matches!(
                source.downcast_ref::<StdioProcessError>(),
                Some(StdioProcessError::StartTimedOut)
            )
    })
}
