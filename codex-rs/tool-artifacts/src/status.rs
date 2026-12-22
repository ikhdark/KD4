//! Artifact wire labels used by producers, recovery, and response schemas.
//! Unknown wire values must not become affirmative observations.
pub(crate) use codex_protocol::wire_status as artifact_status;
pub use codex_protocol::artifact::{HistoricalAuthenticity, RetrievalAvailability, SelectionStatus};

artifact_status!(ArtifactAccess {
    Readable => "readable",
    OtherThread => "other_thread",
    Unavailable => "unavailable",
    Invalid => "invalid",
    Writing => "writing",
});

artifact_status!(ArtifactAccessReason {
    InvalidArtifactId => "invalid_artifact_id",
    RetentionPending => "retention_pending",
    DifferentOwner => "different_owner",
    NotFoundInCallingThread => "not_found_in_calling_thread",
    StorageError => "storage_error",
});

artifact_status!(RetentionObservation {
    Retained => "retained",
    Unknown => "unknown",
});

artifact_status!(RetentionLimitReason {
    PerCommandLogCeiling => "per_command_log_ceiling",
    PerArtifactSafetyLimit => "per_artifact_safety_limit",
});
