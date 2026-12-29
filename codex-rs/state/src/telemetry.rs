use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use crate::DB_FALLBACK_METRIC;
use crate::DB_INIT_DURATION_METRIC;
use crate::DB_INIT_METRIC;
use crate::DB_LOG_PHASE_DURATION_METRIC;
use crate::DB_LOG_RETENTION_METRIC;
use tracing::debug;

/// Low-cardinality sink for SQLite startup and fallback telemetry.
///
/// Implementations should absorb delivery failures locally. Database behavior
/// must not depend on whether telemetry export succeeds. Callbacks must not
/// block on I/O or emit events recursively into the SQLite logging sink.
pub trait DbTelemetry: Send + Sync + 'static {
    fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]);
    fn record_duration(&self, name: &str, duration: Duration, tags: &[(&str, &str)]);
}

pub type DbTelemetryHandle = Arc<dyn DbTelemetry>;

static PROCESS_DB_TELEMETRY: OnceLock<DbTelemetryHandle> = OnceLock::new();

/// Install the process-wide SQLite telemetry sink.
///
/// Startup owners should call this once after OTEL initialization. Low-level
/// database paths use the registered sink. Subsequent installs are ignored and
/// keep the first installed sink.
pub fn install_process_db_telemetry(telemetry: DbTelemetryHandle) -> bool {
    if PROCESS_DB_TELEMETRY.set(telemetry).is_ok() {
        true
    } else {
        debug!("process SQLite telemetry sink already installed; ignoring duplicate install");
        false
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DbKind {
    State,
    Logs,
}

impl DbKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Logs => "logs",
        }
    }
}

pub(crate) fn record_init_result<T>(
    db: DbKind,
    phase: &'static str,
    duration: Duration,
    result: &anyhow::Result<T>,
) {
    let outcome = DbOutcome::from_result(result);
    let tags = [
        ("status", outcome.as_ref()),
        ("phase", phase),
        ("db", db.as_str()),
        ("error", outcome.error()),
    ];
    record_counter(DB_INIT_METRIC, &tags);
    record_duration(DB_INIT_DURATION_METRIC, duration, &tags);
}

/// Runtime-level durations have their own dimensions and do not change the
/// existing per-database phase counts. Dropped timers measure how long the
/// caller waited; they do not imply that an admitted worker was stopped.
pub(crate) struct RuntimeInitTimer {
    operation: &'static str,
    phase: &'static str,
    started: Option<Instant>,
}

impl RuntimeInitTimer {
    pub(crate) fn admission(operation: &'static str) -> Self {
        Self::new(operation, "admission_wait")
    }

    pub(crate) fn total(operation: &'static str) -> Self {
        Self::new(operation, "initialization_total")
    }

    fn new(
        operation: &'static str,
        phase: &'static str,
    ) -> Self {
        Self {
            operation,
            phase,
            started: Some(Instant::now()),
        }
    }

    pub(crate) fn finish<T>(mut self, result: &anyhow::Result<T>) {
        self.record(DbOutcome::from_result(result));
    }

    fn record(&mut self, outcome: DbOutcome) {
        if let Some(started) = self.started.take() {
            let tags = [
                ("status", outcome.as_ref()),
                ("phase", self.phase),
                ("db", "runtime"),
                ("error", outcome.error()),
                ("operation", self.operation),
            ];
            record_duration(
                DB_INIT_DURATION_METRIC,
                started.elapsed(),
                &tags,
            );
        }
    }
}

impl Drop for RuntimeInitTimer {
    fn drop(&mut self) {
        self.record(DbOutcome::Cancelled);
    }
}

#[derive(strum::AsRefStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum LogOperation {
    Insert,
    Retention,
}

#[derive(strum::AsRefStr)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum LogPhase {
    PoolAcquire,
    FencePoolAcquire,
    TransactionBegin,
    Execute,
    Commit,
    Decision,
    Deletion,
    Vacuum,
}

#[derive(strum::AsRefStr)]
#[strum(serialize_all = "snake_case", prefix = "cleanup_")]
pub(crate) enum LogRetentionEvent {
    Started,
    Completed,
    ProgressPending,
    Failed,
    RetryPending,
    Coalesced,
}

pub(crate) fn record_log_phase<T>(
    operation: LogOperation,
    phase: LogPhase,
    duration: Duration,
    result: &anyhow::Result<T>,
) {
    let outcome = DbOutcome::from_result(result);
    let tags = [
        ("operation", operation.as_ref()),
        ("phase", phase.as_ref()),
        ("status", outcome.as_ref()),
        ("error", outcome.error()),
    ];
    record_duration(DB_LOG_PHASE_DURATION_METRIC, duration, &tags);
}

pub(crate) fn record_log_retention_event(event: LogRetentionEvent) {
    record_counter(DB_LOG_RETENTION_METRIC, &[("event", event.as_ref())]);
}

/// Counts a thread-path lookup that the database could not answer.
pub fn record_fallback(reason: &'static str) {
    record_counter(
        DB_FALLBACK_METRIC,
        &[("caller", "find_thread_path"), ("reason", reason)],
    );
}

fn record_counter(name: &str, tags: &[(&str, &str)]) {
    if let Some(telemetry) = PROCESS_DB_TELEMETRY.get() {
        telemetry.counter(name, /*inc*/ 1, tags);
    }
}

fn record_duration(
    name: &str,
    duration: Duration,
    tags: &[(&str, &str)],
) {
    if let Some(telemetry) = PROCESS_DB_TELEMETRY.get() {
        telemetry.record_duration(name, duration, tags);
    }
}

#[derive(strum::AsRefStr)]
#[strum(serialize_all = "snake_case")]
enum DbOutcome {
    Success,
    Failed(DbErrorKind),
    Cancelled,
}

impl DbOutcome {
    fn from_result<T>(result: &anyhow::Result<T>) -> Self {
        match result {
            Ok(_) => Self::Success,
            Err(error) => Self::Failed(classify_error(error)),
        }
    }

    fn error(&self) -> &str {
        match self {
            Self::Success | Self::Cancelled => "none",
            Self::Failed(kind) => kind.as_ref(),
        }
    }
}

#[derive(PartialEq, Eq, strum::AsRefStr)]
#[strum(serialize_all = "snake_case")]
enum DbErrorKind {
    Unknown,
    Migration,
    Serde,
    Io,
    PoolTimeout,
    Busy,
    Locked,
    Readonly,
    Corrupt,
    Full,
    Cantopen,
    Schema,
    Constraint,
}

fn classify_error(err: &anyhow::Error) -> DbErrorKind {
    let mut fallback = DbErrorKind::Unknown;
    for cause in err.chain() {
        if let Some(sqlx_err) = cause.downcast_ref::<sqlx::Error>() {
            let kind = classify_sqlx_error(sqlx_err);
            if kind != DbErrorKind::Unknown {
                return kind;
            }
        }
        if cause.is::<sqlx::migrate::MigrateError>() {
            fallback = DbErrorKind::Migration;
        }
        if cause.downcast_ref::<serde_json::Error>().is_some() {
            return DbErrorKind::Serde;
        }
        if cause.downcast_ref::<std::io::Error>().is_some() {
            return DbErrorKind::Io;
        }
    }
    fallback
}

fn classify_sqlx_error(err: &sqlx::Error) -> DbErrorKind {
    match err {
        sqlx::Error::Database(database_error) => {
            let code = database_error
                .code()
                .unwrap_or(Cow::Borrowed("none"))
                .to_string();
            classify_sqlite_code(code.as_str())
        }
        sqlx::Error::PoolTimedOut => DbErrorKind::PoolTimeout,
        sqlx::Error::Io(_) => DbErrorKind::Io,
        sqlx::Error::ColumnDecode { source, .. } if source.is::<serde_json::Error>() => DbErrorKind::Serde,
        sqlx::Error::Decode(source) if source.is::<serde_json::Error>() => DbErrorKind::Serde,
        _ => DbErrorKind::Unknown,
    }
}

fn classify_sqlite_code(code: &str) -> DbErrorKind {
    // SQLite result codes are documented at https://www.sqlite.org/rescode.html.
    // Extended codes preserve the primary code in the low byte.
    let primary_code = code.parse::<i32>().ok().map(|code| code & 0xff);
    match primary_code {
        Some(5) => DbErrorKind::Busy,
        Some(6) => DbErrorKind::Locked,
        Some(8) => DbErrorKind::Readonly,
        Some(10) => DbErrorKind::Io,
        Some(11 | 26) => DbErrorKind::Corrupt,
        Some(13) => DbErrorKind::Full,
        Some(14) => DbErrorKind::Cantopen,
        Some(17) => DbErrorKind::Schema,
        Some(19) => DbErrorKind::Constraint,
        _ => DbErrorKind::Unknown,
    }
}

