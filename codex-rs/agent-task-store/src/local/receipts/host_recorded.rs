//! Changed files a worker's receipt leaves to the host's own write ledger.

use crate::DeclaredChange;
use crate::AgentReceipt;
use crate::SourceWriteOperation;

/// A difference between dispatch and handoff that the worker did not describe.
pub(super) fn change(path: &str, operation: SourceWriteOperation) -> DeclaredChange {
    recorded(path.to_owned(), match operation {
        SourceWriteOperation::Create => "created",
        SourceWriteOperation::Update => "updated",
        SourceWriteOperation::Delete => "deleted",
    })
}

pub(super) fn patched(path: String) -> DeclaredChange {
    recorded(path, "patched")
}

/// Only a completed receipt is compared with the files at dispatch. For any
/// other status, add what the attempt patched to the worker's own rows.
pub(super) fn append_patched(receipt: &mut AgentReceipt, paths: impl Iterator<Item = String>) {
    for path in paths {
        let described = receipt.declared_changes.iter()
            .any(|change| change.path.replace('\\', "/").eq_ignore_ascii_case(&path));
        if !described {
            receipt.declared_changes.push(patched(path));
        }
    }
}

fn recorded(path: String, what: &str) -> DeclaredChange {
    DeclaredChange { path, summary: format!("{what} (host record)") }
}
