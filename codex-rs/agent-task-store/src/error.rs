use crate::AssignmentId;
use crate::AttemptId;
use crate::DependencyBlocker;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("agent task coordinator belongs to root session {expected}, not {requested}")]
    RootSessionMismatch { expected: String, requested: String },
    #[error("{kind} must be a UUIDv7 value, got {value}")]
    InvalidUuidV7 { kind: &'static str, value: String },
    #[error("invalid repository scope: {0}")]
    InvalidScope(String),
    #[error("invalid assignment: {0}")]
    InvalidAssignment(String),
    #[error("assignment {0} does not exist")]
    AssignmentNotFound(AssignmentId),
    #[error("attempt {0} does not exist")]
    AttemptNotFound(AttemptId),
    #[error("attempt {0} is already sealed")]
    AttemptSealed(AttemptId),
    #[error("attempt {0} is not the active current attempt")]
    AttemptNotActive(AttemptId),
    #[error("assignment {0} already has an immutable task capsule")]
    TaskCapsuleAlreadyAttached(AssignmentId),
    #[error("invalid task capsule: {0}")]
    InvalidTaskCapsule(String),
    #[error("attempt {0} already has a sealed receipt")]
    ReceiptAlreadySealed(AttemptId),
    #[error("dependency validation failed: {blockers:?}")]
    DependencyBlocked { blockers: Vec<DependencyBlocker> },
    #[error("only one immutable correction amendment is allowed for assignment {0}")]
    AmendmentLimitReached(AssignmentId),
    #[error("only worker assignments may create a correction attempt: {0}")]
    WorkerCorrectionRequired(AssignmentId),
    #[error("operation requires root authority")]
    RootAuthorityRequired,
    #[error("actor is not authorized to set the {gate} gate")]
    GateAuthorityRequired { gate: String },
    #[error("gate {gate} may be waived only through the root-authorized waiver operation")]
    GateWaiverRequired { gate: String },
    #[error("gate {gate} cannot be waived")]
    GateNotWaivable { gate: String },
    #[error("gate {gate} has no pending gate to waive")]
    GateNotPending { gate: String },
    #[error("gate {gate} is already sealed")]
    GateAlreadySealed { gate: String },
    #[error("receipt criterion results do not match the assignment: {0}")]
    CriterionResultsInvalid(String),
    #[error("receipt references validation calls not owned by the current attempt: {call_ids:?}")]
    ValidationCallOwnership { call_ids: Vec<String> },
    #[error("validation call {0} is terminal and immutable")]
    ValidationCallImmutable(String),
    #[error("receipt references validation calls with incompatible status: {call_ids:?}")]
    ValidationCallStatusInvalid { call_ids: Vec<String> },
    #[error("observation limit must be between 0 and {max}, got {0}", max = crate::MAX_OBSERVATION_LIMIT)]
    InvalidObservationLimit(usize),
    #[error("wake watermark {0} does not belong to this root session")]
    InvalidWakeWatermark(String),
    #[error("wake watermark cannot move backward from sequence {current} to {next}")]
    WakeWatermarkRegression { current: i64, next: i64 },
    #[error("assignment {0} has no durable repository identity")]
    RepositoryBindingMissing(AssignmentId),
    #[error("repository root does not match assignment {0}")]
    RepositoryMismatch(AssignmentId),
    #[error("binding limit must be between 0 and {max}, got {0}", max = crate::MAX_BINDING_LIMIT)]
    InvalidBindingLimit(usize),
    #[error("a retired review cannot establish an archived obligation")]
    RetiredReview,
    #[error("agent task store contains invalid persisted data: {0}")]
    CorruptData(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[doc(hidden)]
    #[error("task store source publication could not promote its read snapshot: {0}")]
    SourceSnapshotContention(#[source] sqlx::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl StoreError {
    /// A failed read of one assignment does not establish unavailability of healthy siblings.
    pub fn is_assignment_local_read_failure(&self) -> bool {
        matches!(self, Self::Io(_) | Self::Json(_) | Self::CorruptData(_)
            | Self::AssignmentNotFound(_) | Self::AttemptNotFound(_) | Self::RepositoryBindingMissing(_))
    }

    /// Availability classification, not permission to replay a committed mutation.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Sql(sqlx::Error::PoolTimedOut) => true,
            Self::Sql(error) | Self::SourceSnapshotContention(error) =>
                sqlite_contention(error).is_some(),
            Self::Io(error) => matches!(
                error.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
            ),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SqliteContention {
    Busy,
    Locked,
}

impl SqliteContention {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Locked => "locked",
        }
    }
}

pub(crate) fn sqlite_contention(error: &sqlx::Error) -> Option<(SqliteContention, i32)> {
    let sqlx::Error::Database(error) = error else {
        return None;
    };
    let extended = error.code()?.parse::<i32>().ok()?;
    let family = match extended & 0xff {
        5 => SqliteContention::Busy,
        6 => SqliteContention::Locked,
        _ => return None,
    };
    Some((family, extended))
}

pub type StoreResult<T> = Result<T, StoreError>;
