//! Changed files a worker's receipt leaves to the host's own write ledger.

use crate::DeclaredChange;
use crate::ReceiptDraft;
use crate::SourceWriteOperation;

/// A difference between dispatch and handoff that the worker did not describe.
pub(super) fn change(path: &str, operation: SourceWriteOperation) -> DeclaredChange {
    recorded(path.to_owned(), match operation {
        SourceWriteOperation::Create => "created",
        SourceWriteOperation::Update => "updated",
        SourceWriteOperation::Delete => "deleted",
    })
}

/// Only a completed receipt is compared with the files at dispatch. For any
/// other status, add what the attempt patched to the worker's own rows.
pub(super) fn append_patched(assignment: &crate::Assignment, draft: &mut ReceiptDraft) {
    for path in draft.host_written_paths.take().unwrap_or_default() {
        if crate::scope::is_worker_scratch(assignment, &path) {
            continue;
        }
        let described = draft.declared_changes.iter()
            .any(|change| change.path.replace('\\', "/").eq_ignore_ascii_case(&path));
        if !described {
            draft.declared_changes.push(recorded(path, "patched"));
        }
    }
}

fn recorded(path: String, what: &str) -> DeclaredChange {
    DeclaredChange { path, summary: format!("{what} (host record)") }
}
