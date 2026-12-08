use crate::AgentJob;
use crate::AgentJobCreateParams;
use crate::AgentJobItem;
use crate::AgentJobItemCreateParams;
use crate::AgentJobItemStatus;
use crate::AgentJobProgress;
use crate::AgentJobStatus;
use crate::LOGS_DB_FILENAME;
use crate::LogEntry;
use crate::LogQuery;
use crate::LogRow;
use crate::STATE_DB_FILENAME;
use crate::SortKey;
use crate::ThreadMetadata;
use crate::ThreadMetadataBuilder;
use crate::ThreadsPage;
use crate::migrations::migrate_tolerating_concurrent_initializers;
use crate::migrations::repair_legacy_recency_migration_version;
use crate::migrations::repair_legacy_validation_index_migration_order;
use crate::migrations::runtime_logs_migrator;
use crate::migrations::runtime_migrator_for_pool;
use crate::migrations::runtime_state_migrator;
use crate::model::AgentJobRow;
use crate::model::ThreadRow;
use crate::model::anchor_from_item;
use crate::model::datetime_to_epoch_millis;
use crate::model::datetime_to_epoch_seconds;
use crate::model::epoch_millis_to_datetime;
use crate::telemetry::DbKind;
use crate::telemetry::DbTelemetry;
use crate::telemetry::DbTelemetryHandle;
use crate::telemetry::RuntimeInitTimer;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use log::LevelFilter;
use serde_json::Value;
use sqlx::Acquire;
use sqlx::ConnectOptions;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::sqlite::SqliteSynchronous;

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;
use uuid::Uuid;

mod agent_jobs;
mod backfill;
mod external_agent_config_imports;
pub use external_agent_config_imports::{ExternalAgentConfigImportFailureRecord, ExternalAgentConfigImportHistoryCursor, ExternalAgentConfigImportHistoryRecord, ExternalAgentConfigImportSuccessRecord};

mod logs;
pub use logs::LogReader;
pub(crate) use logs::LogRetentionScope;
mod projects;
mod recovery;
mod remote_control;
mod thread_queues;
mod input_receipts;
pub use input_receipts::InputReceipt;
mod threads;

async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    let updated_at: DateTime<Utc> = modified.into();
    Some(updated_at)
}

pub use recovery::RuntimeDbBackup;
pub use recovery::backup_runtime_db_for_fresh_start;
pub use recovery::is_sqlite_corruption_error;
pub use recovery::runtime_db_path_for_corruption_error;
pub use recovery::sqlite_error_detail_is_corruption;
pub use recovery::sqlite_error_detail_is_lock;
pub use remote_control::RemoteControlEnrollmentRecord;
pub use threads::ExplicitThreadGitFields;
pub use threads::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
pub use threads::ThreadFilterOptions;
pub use threads::ThreadGitCompatibilityIntent;
pub use threads::ThreadGitCompatibilityPrepare;
pub use threads::ThreadGitCompatibilityRecord;
pub use threads::ThreadMetadataPatchCommit;
pub use threads::ThreadSpawnEdgeWriteError;

// "Partition" is the retained-log-content bucket we cap at 10 MiB:
// - one bucket per non-null thread_id
// - one bucket per threadless (thread_id IS NULL) non-null process_uuid
// - one bucket for threadless rows with process_uuid IS NULL
// This budget tracks each row's persisted rendered log body plus non-body
// metadata, rather than the exact sum of all persisted SQLite column bytes.
const LOG_PARTITION_SIZE_LIMIT_BYTES: i64 = 10 * 1024 * 1024;
const LOG_PARTITION_ROW_LIMIT: i64 = 1_000;

#[derive(Clone, Copy)]
struct RuntimeDbSpec {
    label: &'static str,
    filename: &'static str,
    kind: DbKind,
    open_phase: &'static str,
    migrate_phase: &'static str,
}

impl RuntimeDbSpec {
    fn path(self, codex_home: &Path) -> PathBuf {
        codex_home.join(self.filename)
    }
}

const STATE_DB: RuntimeDbSpec = RuntimeDbSpec {
    label: "state DB",
    filename: STATE_DB_FILENAME,
    kind: DbKind::State,
    open_phase: "open_state",
    migrate_phase: "migrate_state",
};

const LOGS_DB: RuntimeDbSpec = RuntimeDbSpec {
    label: "log DB",
    filename: LOGS_DB_FILENAME,
    kind: DbKind::Logs,
    open_phase: "open_logs",
    migrate_phase: "migrate_logs",
};

const RUNTIME_DBS: [RuntimeDbSpec; 2] = [STATE_DB, LOGS_DB];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeDbPath {
    pub label: &'static str,
    pub path: PathBuf,
}

#[derive(Clone)]
pub struct StateRuntime {
    codex_home: PathBuf,
    default_provider: String,
    pool: Arc<sqlx::SqlitePool>,
    input_receipts_pool: Arc<tokio::sync::Mutex<Option<sqlx::SqlitePool>>>,
    import_history_scan: Arc<tokio::sync::Mutex<Option<tokio::fs::ReadDir>>>,
    logs_pool: Arc<std::sync::OnceLock<SqlitePool>>,
    logs_initialization: Arc<tokio::sync::Mutex<()>>,
    deleted_thread_log_cleanup: Arc<logs::DeletedThreadLogCleanup>,
    agent_job_runner_instance_id: String,
    // Capability for owning jobs; the actual lease is enrolled on first use.
    agent_job_runner_registered: bool,
    agent_job_runner_enrollment: Arc<tokio::sync::Mutex<bool>>,
    agent_job_runner_heartbeat_shutdown: tokio::sync::watch::Sender<bool>,
    agent_job_updates: tokio::sync::watch::Sender<u64>,
    db_telemetry: Option<DbTelemetryHandle>,
    thread_updated_at_millis: Arc<AtomicI64>,
    thread_recency_at_millis: Arc<AtomicI64>,
    backfill_worker: Arc<backfill::BackfillWorker>,
}

impl StateRuntime {
    /// Initialize the state runtime using the provided Codex home and default provider.
    ///
    /// This opens (and migrates) the SQLite databases under `codex_home`,
    /// keeping logs in a dedicated file to reduce lock contention with the
    /// rest of the state store.
    pub async fn init(codex_home: PathBuf, default_provider: String) -> anyhow::Result<Arc<Self>> {
        Self::init_serialized(
            codex_home,
            default_provider,
            /*telemetry_override*/ None,
            /*register_job_runner*/ true,
        )
        .await
    }

    /// Open state for non-owning access without starting a job-runner lease.
    /// State migrations remain enabled; this is not a SQLite read-only pool.
    /// The log database is opened and migrated only on the first log operation.
    pub async fn init_for_read(codex_home: PathBuf, default_provider: String) -> anyhow::Result<Arc<Self>> {
        Self::init_serialized(codex_home, default_provider, None, false).await
    }


    async fn init_serialized(
        codex_home: PathBuf,
        default_provider: String,
        telemetry_override: Option<DbTelemetryHandle>,
        register_job_runner: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let operation = if register_job_runner {
            "init"
        } else {
            "init_for_read"
        };
        let telemetry = telemetry_override.clone();
        let total = RuntimeInitTimer::total(telemetry.as_deref(), operation);
        let state_only_path = (!register_job_runner).then(|| STATE_DB.path(&codex_home));
        let result = run_owned_initialization(
            codex_home,
            state_only_path.as_deref(),
            telemetry.as_deref(),
            operation,
            move |home| {
                Self::init_inner(home, default_provider, telemetry_override, register_job_runner)
            },
        )
        .await;
        total.finish(&result);
        result
    }

    /// Recheck and rebuild only the requested database. The next full startup
    /// will report any independent failure in the other database.
    pub async fn recover_for_fresh_start(
        database_path: PathBuf,
        _default_provider: String,
    ) -> anyhow::Result<Vec<RuntimeDbBackup>> {
        let total = RuntimeInitTimer::total(None, "recover_for_fresh_start");
        let result = async {
            let home = database_path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("database has no parent"))?
                .to_path_buf();
            let spec = RUNTIME_DBS
                .into_iter()
                .find(|spec| database_path.file_name().is_some_and(|name| name == spec.filename))
                .ok_or_else(|| anyhow::anyhow!("unrecognized runtime database: {}", database_path.display()))?;
            let mut backups = recovery::repair_obstructed_sqlite_home(&home)
                .await?
                .unwrap_or_default();
            let recovery_path = database_path.clone();
            run_owned_initialization(
                home,
                Some(&database_path),
                None,
                "recover_for_fresh_start",
                move |_| async move {
                    let path = recovery_path.as_path();
                    if let Err(error) = Self::recheck_runtime_database(path, spec).await {
                        if !is_sqlite_corruption_error(&error) {
                            return Err(error);
                        }
                        backups.extend(recovery::backup_runtime_db_files(path).await?);
                        Self::recheck_runtime_database(path, spec).await?;
                    }
                    Ok(backups)
                },
            )
            .await
        }
        .await;
        total.finish(&result);
        result
    }

    async fn recheck_runtime_database(path: &Path, spec: RuntimeDbSpec) -> anyhow::Result<()> {
        let migrator = match spec.kind {
            DbKind::State => runtime_state_migrator(),
            DbKind::Logs => runtime_logs_migrator(),
        };
        let pool = open_sqlite(path, &migrator, spec, None).await?;
        let result = if matches!(spec.kind, DbKind::State) {
            read_initialized_state(&pool, path, None).await.map(|_| ())
        } else {
            Ok(())
        };
        pool.close().await;
        result
    }

    async fn init_inner(
        codex_home: PathBuf,
        default_provider: String,
        telemetry_override: Option<DbTelemetryHandle>,
        register_job_runner: bool,
    ) -> anyhow::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&codex_home).await?;

        let state_migrator = runtime_state_migrator();
        let state_path = STATE_DB.path(codex_home.as_path());
        let telemetry = telemetry_override.as_deref();
        let (pool, logs_pool) = if register_job_runner {
            let logs_migrator = runtime_logs_migrator();
            let logs_path = LOGS_DB.path(codex_home.as_path());
            // Await both independent openers so failure cleanup can close
            // the pool that succeeded concurrently.
            let (state, logs) = tokio::join!(
                open_state_sqlite(&state_path, &state_migrator, telemetry),
                open_logs_sqlite(&logs_path, &logs_migrator, telemetry),
            );
            if state.is_err() || logs.is_err() {
                for pool in [state.as_ref().ok(), logs.as_ref().ok()].into_iter().flatten() {
                    pool.close().await;
                }
            }
            (state?, Some(logs?))
        } else {
            (open_state_sqlite(&state_path, &state_migrator, telemetry).await?, None)
        };
        let pool = Arc::new(pool);
        let (thread_updated_at_millis, thread_recency_at_millis) =
            match read_initialized_state(pool.as_ref(), &state_path, telemetry).await {
                Ok(value) => value,
                Err(err) => {
                    if let Some(logs_pool) = &logs_pool {
                        close_sqlite_pools(&[pool.as_ref(), logs_pool]).await;
                    } else {
                        pool.close().await;
                    }
                    return Err(err);
                }
            };
        let thread_updated_at_millis = thread_updated_at_millis.unwrap_or(0);
        let thread_recency_at_millis = thread_recency_at_millis.unwrap_or(0);
        let agent_job_runner_instance_id = Uuid::new_v4().to_string();
        let (agent_job_runner_heartbeat_shutdown, _) =
            tokio::sync::watch::channel(false);
        let runtime = Arc::new(Self {
            pool,
            input_receipts_pool: Default::default(),
            import_history_scan: Default::default(),
            logs_pool: Arc::new(logs_pool.map_or_else(
                std::sync::OnceLock::new,
                std::sync::OnceLock::from,
            )),
            logs_initialization: Default::default(),
            deleted_thread_log_cleanup: Default::default(),
            agent_job_runner_instance_id,
            agent_job_runner_registered: register_job_runner,
            agent_job_runner_enrollment: Arc::new(tokio::sync::Mutex::new(false)),
            agent_job_runner_heartbeat_shutdown,
            agent_job_updates: tokio::sync::watch::channel(0).0,
            db_telemetry: telemetry_override,
            codex_home,
            default_provider,
            thread_updated_at_millis: Arc::new(AtomicI64::new(thread_updated_at_millis)),
            thread_recency_at_millis: Arc::new(AtomicI64::new(thread_recency_at_millis)),
            backfill_worker: Default::default(),
        });
        if register_job_runner {
            runtime.schedule_deleted_thread_log_cleanup();
        }
        Ok(runtime)
    }

    async fn logs_pool(&self) -> anyhow::Result<&SqlitePool> {
        if let Some(pool) = self.logs_pool.get() {
            return Ok(pool);
        }
        let owner = Arc::clone(&self.logs_initialization).lock_owned().await;
        if let Some(pool) = self.logs_pool.get() {
            return Ok(pool);
        }
        if self.is_closed() {
            return Err(sqlx::Error::PoolClosed.into());
        }

        let logs = Arc::clone(&self.logs_pool);
        let telemetry = self.db_telemetry.clone();
        let logs_path = LOGS_DB.path(&self.codex_home);
        let operation = "open_deferred_logs";
        let total = RuntimeInitTimer::total(self.db_telemetry.as_deref(), operation);
        let result = run_owned_initialization(
            self.codex_home.clone(),
            Some(&logs_path),
            self.db_telemetry.as_deref(),
            operation,
            move |home| async move {
                // Transfer publication custody once admitted. A cancelled log
                // caller cannot race close or force a second migration.
                let _owner = owner;
                let migrator = runtime_logs_migrator();
                let pool =
                    open_logs_sqlite(&LOGS_DB.path(&home), &migrator, telemetry.as_deref()).await?;
                logs.get_or_init(|| pool);
                Ok(())
            },
        )
        .await;
        total.finish(&result);
        result?;
        self.logs_pool.get().ok_or_else(|| {
            anyhow::anyhow!("log database initialization did not publish a pool")
        })
    }

    /// Return the configured Codex home directory for this runtime.
    pub fn codex_home(&self) -> &Path {
        self.codex_home.as_path()
    }

    pub fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    /// Close all SQLite pools and wait for outstanding pool workers to exit.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "enrollment custody serializes runner unregistration against heartbeat registration"
    )]
    pub async fn close(&self) {
        // Registration and close share custody: a cancelled observer cannot
        // enroll a heartbeat after shutdown or leave enrollment half-settled.
        let mut enrolled = self.agent_job_runner_enrollment.lock().await;
        self.agent_job_runner_heartbeat_shutdown.send_replace(true);
        if *enrolled && let Err(error) = agent_jobs::unregister_agent_job_runner_instance(
            self.pool.as_ref(),
            self.agent_job_runner_instance_id.as_str(),
        )
        .await
        {
            warn!(%error, "failed to unregister agent job runner instance");
        }
        *enrolled = false;
        drop(enrolled);
        // Release the directory cursor before closing the state pool.
        *self.import_history_scan.lock().await = None;
        // Retain lazy-pool custody until the primary pool is closed. An
        // admission cannot initialize a fresh writer after shutdown checked it.
        let input_receipts_pool = self.input_receipts_pool.lock().await;
        if let Some(pool) = input_receipts_pool.as_ref() {
            pool.close().await;
        }
        let logs_initialization = self.logs_initialization.lock().await;
        if let Some(pool) = self.logs_pool.get() {
            pool.close().await;
        }
        self.pool.close().await;
        drop(logs_initialization);
        drop(input_receipts_pool);
    }
}

async fn run_owned_initialization<T, Fut>(
    home: PathBuf,
    database: Option<&Path>,
    telemetry: Option<&dyn DbTelemetry>,
    operation: &'static str,
    initialize: impl FnOnce(PathBuf) -> Fut + Send + 'static,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let admission = RuntimeInitTimer::admission(telemetry, operation);
    let owners = recovery::lock_runtime_initialization(&home, database)
        .await
        .map_err(anyhow::Error::from);
    admission.finish(&owners);
    let owners = owners?;
    // The owned task retains exclusion through pool cleanup even if its
    // caller stops waiting during a migration.
    tokio::spawn(async move {
        let _owners = owners;
        initialize(home).await
    })
    .await?
}

async fn read_initialized_state(
    pool: &SqlitePool,
    state_path: &Path,
    telemetry: Option<&dyn DbTelemetry>,
) -> anyhow::Result<(Option<i64>, Option<i64>)> {
    let started = Instant::now();
    let backfill_state_result = ensure_backfill_state_row_in_pool(pool)
        .await
        .map_err(|source| {
            anyhow::Error::new(recovery::RuntimeDbInitError::new(
                STATE_DB.label,
                "ensure backfill state",
                state_path,
                source,
            ))
        });
    crate::telemetry::record_init_result(
        telemetry,
        DbKind::State,
        "ensure_backfill_state",
        started.elapsed(),
        &backfill_state_result,
    );
    backfill_state_result?;
    let started = Instant::now();
    let thread_timestamp_millis_result: anyhow::Result<(Option<i64>, Option<i64>)> =
        sqlx::query_as(
            r#"
SELECT
(SELECT MAX(updated_at_ms) FROM threads),
(SELECT MAX(recency_at_ms) FROM threads)
            "#,
        )
        .fetch_one(pool)
        .await
        .map_err(|source| {
            anyhow::Error::new(recovery::RuntimeDbInitError::new(
                STATE_DB.label,
                "initialize thread timestamps",
                state_path,
                source.into(),
            ))
        });
    crate::telemetry::record_init_result(
        telemetry,
        DbKind::State,
        "post_init_query",
        started.elapsed(),
        &thread_timestamp_millis_result,
    );
    thread_timestamp_millis_result
}

async fn close_sqlite_pools(pools: &[&SqlitePool]) {
    for pool in pools {
        pool.close().await;
    }
}

fn base_sqlite_options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .log_statements(LevelFilter::Off)
}

async fn open_state_sqlite(
    path: &Path,
    migrator: &Migrator,
    telemetry_override: Option<&dyn DbTelemetry>,
) -> anyhow::Result<SqlitePool> {
    // New state DBs should use incremental auto-vacuum, but retrofitting an
    // existing DB requires a full VACUUM. Do not attempt that during process
    // startup: it is maintenance work that can contend with foreground writers.
    open_sqlite(path, migrator, STATE_DB, telemetry_override).await
}

async fn open_logs_sqlite(
    path: &Path,
    migrator: &Migrator,
    telemetry_override: Option<&dyn DbTelemetry>,
) -> anyhow::Result<SqlitePool> {
    open_sqlite(path, migrator, LOGS_DB, telemetry_override).await
}

// The budget limits retry admission, not the duration of an admitted SQLite operation.
async fn wait_for_sqlite_startup_retry(started: Instant) -> bool {
    let deadline = started + Duration::from_secs(5);
    let now = Instant::now();
    if now >= deadline {
        return false;
    }

    let retry_at = deadline.min(now + Duration::from_millis(25));
    tokio::time::sleep_until(tokio::time::Instant::from_std(retry_at)).await;
    Instant::now() < deadline
}

/// Connect a SQLite pool using the shared bounded retry for startup PRAGMA contention.
pub async fn connect_sqlite_pool_with_retry(
    options: SqliteConnectOptions,
    max_connections: u32,
    started: Instant,
) -> anyhow::Result<SqlitePool> {
    // Initial WAL/auto-vacuum pragmas can report SQLITE_BUSY before SQLite's
    // busy handler takes effect when another process creates the same database.
    loop {
        let result = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options.clone())
            .await;
        match result {
            Ok(pool) => return Ok(pool),
            Err(error) => {
                if !sqlite_error_detail_is_lock(&error.to_string())
                    || !wait_for_sqlite_startup_retry(started).await
                {
                    return Err(error.into());
                }
            }
        }
    }
}

async fn open_sqlite(
    path: &Path,
    migrator: &Migrator,
    spec: RuntimeDbSpec,
    telemetry_override: Option<&dyn DbTelemetry>,
) -> anyhow::Result<SqlitePool> {
    let started = Instant::now();
    let pool_result = open_runtime_sqlite_pool(path, started).await;
    crate::telemetry::record_init_result(
        telemetry_override,
        spec.kind,
        spec.open_phase,
        started.elapsed(),
        &pool_result,
    );
    let pool = pool_result
        .map_err(|source| recovery::RuntimeDbInitError::new(spec.label, "open", path, source))?;
    let started = Instant::now();
    let pool_ref = &pool;
    let migrate_result = migrate_tolerating_concurrent_initializers(pool_ref, move || async move {
        if matches!(spec.kind, DbKind::State) {
            repair_legacy_validation_index_migration_order(pool_ref, migrator).await?;
            repair_legacy_recency_migration_version(pool_ref, migrator).await?;
        }
        // Build per-version checksum overrides only after all legacy rows have
        // their deployed versions.
        let migrator = runtime_migrator_for_pool(pool_ref, migrator).await?;
        if matches!(spec.kind, DbKind::State) {
            crate::migrations::run_state_migrations(pool_ref, &migrator).await?;
        } else {
            migrator.run(pool_ref).await.map_err(anyhow::Error::from)?;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    crate::telemetry::record_init_result(
        telemetry_override,
        spec.kind,
        spec.migrate_phase,
        started.elapsed(),
        &migrate_result,
    );
    if let Err(source) = migrate_result {
        pool.close().await;
        return Err(recovery::RuntimeDbInitError::new(spec.label, "migrate", path, source).into());
    }
    Ok(pool)
}

async fn open_runtime_sqlite_pool(path: &Path, started: Instant) -> anyhow::Result<SqlitePool> {
    let options = base_sqlite_options(path);
    loop {
        let pool = connect_sqlite_pool_with_retry(options.clone(), 5, started).await?;
        // The pool has one connection and is not published until initialization
        // completes. Durable settings belong here, not on every lazy connection.
        let initialized: anyhow::Result<()> = async {
            let mut connection = pool.acquire().await?;
            let empty = sqlx::query_scalar::<_, bool>(
                "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
            )
            .fetch_one(&mut *connection)
            .await?;
            if empty {
                // A header left by interrupted initialization is not a schema.
                // Set auto-vacuum before WAL writes the first database page.
                let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
                    .fetch_one(&mut *connection)
                    .await?;
                if mode == 0 {
                    sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
                        .execute(&mut *connection)
                        .await?;
                }
                sqlx::query("PRAGMA journal_mode = WAL")
                    .execute(&mut *connection)
                    .await?;
            }
            let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut *connection)
                .await?;
            let (synchronous, pragma) = if journal == "delete" {
                (SqliteSynchronous::Extra, "PRAGMA synchronous = EXTRA")
            } else {
                (SqliteSynchronous::Normal, "PRAGMA synchronous = NORMAL")
            };
            sqlx::query(pragma).execute(&mut *connection).await?;
            // Match lazy connections without repeating journal/vacuum setters.
            pool.set_connect_options(options.clone().synchronous(synchronous));
            connection.return_to_pool().await;
            Ok(())
        }
        .await;
        match initialized {
            Ok(()) => return Ok(pool),
            Err(error) => {
                // Release every worker before retrying, and preserve the actual
                // initialization error rather than an after_connect timeout.
                pool.close().await;
                if !sqlite_error_detail_is_lock(&error.to_string())
                    || !wait_for_sqlite_startup_retry(started).await
                {
                    return Err(error);
                }
            }
        }
    }
}

pub(super) async fn ensure_backfill_state_row_in_pool(
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<()> {
    // Eagerly check if the operation would have no effect to avoid blocking waiting for a SQLite
    // writer for no reason in the hot startup path.
    if sqlx::query_scalar::<_, i64>("SELECT 1 FROM backfill_state WHERE id = 1")
        .fetch_optional(pool)
        .await?
        .is_some()
    {
        return Ok(());
    }

    sqlx::query(
        r#"
INSERT INTO backfill_state (id, status, last_watermark, last_success_at, updated_at)
VALUES (?, ?, NULL, NULL, ?)
ON CONFLICT(id) DO NOTHING
            "#,
    )
    .bind(1_i64)
    .bind(crate::BackfillStatus::Pending.as_str())
    .bind(Utc::now().timestamp())
    .execute(pool)
    .await?;
    Ok(())
}

pub fn state_db_filename() -> String {
    STATE_DB.filename.to_string()
}

pub fn state_db_path(codex_home: &Path) -> PathBuf {
    STATE_DB.path(codex_home)
}

pub fn logs_db_filename() -> String {
    LOGS_DB.filename.to_string()
}

pub fn logs_db_path(codex_home: &Path) -> PathBuf {
    LOGS_DB.path(codex_home)
}

pub fn runtime_db_paths(codex_home: &Path) -> Vec<RuntimeDbPath> {
    RUNTIME_DBS
        .iter()
        .map(|spec| RuntimeDbPath {
            label: spec.label,
            path: spec.path(codex_home),
        })
        .collect()
}

/// Run SQLite's built-in integrity check against an existing database file.
pub async fn sqlite_integrity_check(path: &Path) -> anyhow::Result<Vec<String>> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .log_statements(LevelFilter::Off);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(&pool)
        .await?;
    pool.close().await;
    Ok(rows)
}


