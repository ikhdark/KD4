//! Owns the vocabulary that decides which queue or reserved slot admits a request.

use std::path::PathBuf;

/// Resource admission is independent of semantic serialization: process cleanup
/// still follows process registration, but must not need an ordinary work slot.
pub fn client_request_is_control(method: &str) -> bool {
    matches!(
        method,
        "turn/interrupt" | "turn/start/cancel" | "command/exec/terminate" | "process/kill"
            | "thread/backgroundTerminals/clean" | "thread/backgroundTerminals/terminate"
            | "thread/incrementElicitation" | "thread/decrementElicitation"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientRequestSerializationScope {
    Global(&'static str),
    GlobalSharedRead(&'static str),
    Thread {
        thread_id: String,
    },
    /// Out-of-band control traffic for a thread, such as `turn/interrupt`.
    ///
    /// Shares the thread's queue key so control work is still serialized against that
    /// thread, but runs in a reserved lane ahead of queued mutations. Control requests
    /// cannot reorder two mutations relative to each other.
    ThreadControl {
        thread_id: String,
    },
    ThreadPath {
        path: PathBuf,
    },
    CommandExecProcess {
        process_id: String,
    },
    Process {
        process_handle: String,
    },
    FuzzyFileSearchSession {
        session_id: String,
    },
    FsWatch {
        watch_id: String,
    },
}
