//! Owns why an artifact read failed, as told to the model.

use std::fmt;

const ARTIFACT_EXPIRED_MESSAGE: &str = concat!(
    "artifact handle could not be resolved in this thread. This does not establish execution, failure or absence of effects. ",
    "Keep output already delivered and reconcile missing evidence with the original owner; that output does not cover missing selections. ",
    "Inspect affected state only to verify effects, not to recover output. Do not replay the producer for recovery.",
);

// A command's output writer holds its artifact until the process exits; a
// yielded poll does not release it.
const ARTIFACT_WRITING_MESSAGE: &str = "artifact is still being written; command logs become readable when capture finalizes, not merely on yield or exit. For a live command, resume it with manage_process/interact using its original session_id and incarnation; do not poll this artifact or rerun the producer. Other writes may still be pending";

// Sentences of every message about a handle that another thread owns.
pub const OWNERSHIP_CAVEAT: &str = "this ownership hint does not authenticate its bytes or retention. ";
pub const DESCENDANT_RECHECKED: &str = "that call re-verifies the descendant lineage.";
pub const DO_NOT_REPLAY: &str = "Do not replay its producer.";
pub const PRIOR_OUTPUT: &str = "Output already in context remains usable.";

#[derive(Debug, PartialEq, Eq)]
pub enum ReadToolOutputError {
    InvalidArtifactId,
    InvalidRange(String),
    /// Fewer selectors in one call can fit.
    SelectorsOverBudget,
    Expired,
    StillWriting,
    Io(String),
    Corrupt(String),
    /// The handle is missing here but retained in another thread's namespace.
    /// Reading stays confined to the calling thread; this only names the owner.
    OwnedByOtherThread {
        owner_thread_id: String,
        /// True only when the owner is a known spawned descendant of the caller.
        /// Subtree membership cannot be certified complete, so false is unknown.
        known_descendant: bool,
    },
}

const SELECTORS_OVER_BUDGET: &str =
    "the selector and its recovery record do not fit the output budget; select a smaller part of the same artifact and do not rerun the producer";

impl ReadToolOutputError {
    pub(super) fn read_failed(err: impl fmt::Display) -> Self {
        Self::Io(format!("failed to read artifact: {err}"))
    }

    pub(super) fn inspect_failed(err: std::io::Error) -> Self {
        Self::Io(format!("failed to inspect artifact: {err}"))
    }

    pub(super) fn invalid_line_index() -> Self {
        Self::Corrupt("artifact line index does not match its validated snapshot".into())
    }

    pub fn for_model(&self) -> String {
        match self {
            Self::InvalidArtifactId => "artifact_id must be a UUID".to_string(),
            Self::SelectorsOverBudget => SELECTORS_OVER_BUDGET.into(),
            Self::InvalidRange(message) | Self::Io(message) | Self::Corrupt(message) => message.clone(),
            Self::Expired => ARTIFACT_EXPIRED_MESSAGE.to_string(),
            Self::StillWriting => ARTIFACT_WRITING_MESSAGE.to_string(),
            // The descendant hint uses the same live-subtree relation that
            // admits `source_thread_id`; that call re-verifies it.
            Self::OwnedByOtherThread { owner_thread_id, known_descendant } => {
                let message = |relation: &str, recovery: fmt::Arguments<'_>| {
                    format!(
                        "artifact handle was found in another thread ({owner_thread_id}{relation}), not this one; {OWNERSHIP_CAVEAT}{recovery} {DO_NOT_REPLAY}"
                    )
                };
                if *known_descendant {
                    message(", a descendant agent of this thread", format_args!(
                        "To recover it, call read_tool_output again with source_thread_id \"{owner_thread_id}\" and the same artifact_id and selectors; {DESCENDANT_RECHECKED} {PRIOR_OUTPUT}"
                    ))
                } else {
                    message("", format_args!(
                        "If the owner is independently verified as a descendant, use read_tool_output with that source_thread_id, the same artifact_id and the original selectors. \
                         Otherwise ask the owning thread to recover those selectors. Output already in context covers only what it delivered."
                    ))
                }
            }
        }
    }
}
