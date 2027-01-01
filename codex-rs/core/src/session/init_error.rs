use codex_protocol::error::CodexErr;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::unsupported_operation;

pub(super) fn map_session_init_error(err: &anyhow::Error) -> CodexErr {
    if let Some(ThreadStoreError::Unsupported { operation }) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<ThreadStoreError>())
    {
        return CodexErr::UnsupportedOperation(unsupported_operation(operation));
    }

    if err.is::<super::session::ResumedHistoryChanged>() {
        return CodexErr::InvalidRequest(crate::thread_manager::RESUMED_HISTORY_CHANGED.into());
    }

    // Session startup also performs network-policy and configuration I/O.
    // An I/O kind alone cannot identify a storage path or justify data repair.
    CodexErr::Fatal(format!("Failed to initialize session: {err:#}"))
}
