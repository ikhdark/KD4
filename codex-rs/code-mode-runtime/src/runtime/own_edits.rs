//! Keeps the noted last read of a file current across the session's own patches.

use codex_code_mode_protocol::PatchOutcome;
use codex_protocol::ToolName;
use serde::Deserialize;
use serde_json::Value as JsonValue;

use super::RuntimeState;

/// First part of the fact key `[LAST_READ_FACT, uri]`. Its value is
/// the digest of the revision that the last full read returned.
pub(super) const LAST_READ_FACT: &str = "last_read";

#[derive(Deserialize)]
struct PatchReceipt {
    manifest: Vec<PatchRow>,
}

#[derive(Deserialize)]
struct PatchRow {
    path: String,
    outcome: String,
    rolled_back: bool,
    before: FileIdentity,
    after: FileIdentity,
}

/// An absent file or an uncaptured text has no digest.
#[derive(Deserialize)]
struct FileIdentity {
    sha256: Option<String>,
}

/// The session's own exact edit of a revision it read is no news. An edit of any
/// other revision leaves the last read in place, so the next full read shows what
/// was there. A file this session created or deleted has no earlier text left to
/// compare with.
pub(super) fn note_own_patch(state: &RuntimeState, tool_name: &ToolName, result: &JsonValue) {
    if tool_name.namespace.is_some() || tool_name.name != "apply_patch" {
        return;
    }
    let Ok(patch) = PatchReceipt::deserialize(result) else { return };
    let mut evidence = state.preimages.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for row in patch.manifest {
        if row.outcome != PatchOutcome::Committed.as_str() || row.rolled_back {
            continue;
        }
        let Ok(key) = serde_json::to_string(&(LAST_READ_FACT, &row.path)) else { continue };
        let Some(index) = evidence.facts.iter().position(|(name, _)| *name == key) else { continue };
        match (row.before.sha256, row.after.sha256) {
            (Some(before), Some(after)) => {
                if evidence.facts[index].1 == before {
                    evidence.facts[index].1 = after;
                }
            }
            _ => {
                evidence.facts.remove(index);
            }
        }
    }
}
