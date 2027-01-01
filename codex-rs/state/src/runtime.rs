//! Starts, recovers and closes one StateRuntime.

use crate::migrations::runtime_logs_migrator;
use crate::migrations::runtime_state_migrator;
use crate::telemetry::DbKind;
use crate::telemetry::RuntimeInitTimer;
use chrono::Utc;
use codex_protocol::ThreadId;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tracing::warn;

mod backfill;
mod deleted_thread_logs;
mod durability;

mod logs;
pub use logs::LogReader;
pub(crate) use logs::LogRetentionScope;
mod projects;
pub use projects::is_deleted_project_key_error;
pub use projects::is_project_cursor_error;
pub use projects::is_project_move_error;
mod recovery;
mod remote_control;
mod thread_queues;
pub use thread_queues::QUEUE_DB_LABEL;
pub use thread_queues::PromptStore;
pub use thread_queues::QueueDbFault;
pub use thread_queues::QueueDbUnavailable;
pub use thread_queues::check_queue_db_authority;
pub use thread_queues::queue_db_fault;
pub use thread_queues::queue_db_is_required;
pub use thread_queues::queue_db_path;
pub use thread_queues::queued_prompts_in_state_db;
mod input_receipts;
pub use input_receipts::InputReceipt;
mod threads;
mod turn_history;
pub use turn_history::*;
mod connections;
mod database_files;

pub use projects::PROJECT_NOT_FOUND;
pub use projects::THREAD_NOT_FOUND;
pub use projects::project_not_found;
pub use projects::thread_not_found;
pub use recovery::RuntimeDbBackup;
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
pub use connections::connect_sqlite_pool_with_retry;
pub use connections::sqlite_integrity_check;
pub use database_files::LOG_DB_LABEL;
pub use database_files::RuntimeDbPath;
pub use database_files::STATE_DB_LABEL;
pub use database_files::logs_db_path;
pub use database_files::runtime_db_paths;
pub use database_files::state_db_path;
pub(crate) use connections::open_read_only_state_pool;
pub(super) use backfill::ensure_backfill_state_row_in_pool;
use connections::close_sqlite_pools;
use connections::open_logs_sqlite;
use connections::open_sqlite;
use connections::open_state_sqlite;
use database_files::LOGS_DB;
use database_files::RUNTIME_DBS;
use database_files::RuntimeDbSpec;
use database_files::STATE_DB;

#[derive(Clone)]
pub struct StateRuntime {
    codex_home: PathBuf,
    resumed_backups: Vec<RuntimeDbBackup>,
    pool: Arc<sqlx::SqlitePool>,
    input_receipts_pool: Arc<tokio::sync::OnceCell<Option<sqlx::SqlitePool>>>,
    logs_pool: SqlitePool,
    /// Decided once at startup; a usable file is found by the next start.
    queue_pool: Result<SqlitePool, QueueDbUnavailable>,
    queue_db_created: bool,
    deleted_thread_log_cleanup: Arc<deleted_thread_logs::DeletedThreadLogCleanup>,
    closing: Arc<AtomicBool>,
    thread_updated_at_millis: Arc<AtomicI64>,
    thread_recency_at_millis: Arc<AtomicI64>,
    backfill_worker: Arc<backfill::BackfillWorker>,
}

impl StateRuntime {
    /// Initialize the state runtime in the provided SQLite home.
    ///
    /// This opens (and migrates) the SQLite databases under `sqlite_home`,
    /// keeping logs in a dedicated file to reduce lock contention with the
    /// rest of the state store. Databases that belong to a rollout home other
    /// than the canonical `rollout_root` are refused before any change.
    pub async fn init(sqlite_home: PathBuf, rollout_root: &Path) -> anyhow::Result<Arc<Self>> {
        let total = RuntimeInitTimer::total("init");
        let result = async {
            let root = rollout_root_text(rollout_root)?;
            run_owned_initialization(sqlite_home, None, "init", move |home, initialization| {
                Self::init_inner(home, root, initialization)
            })
            .await
        }
        .await;
        total.finish(&result);
        result
    }

    /// Recheck and rebuild only the requested database. The next full startup
    /// will report any independent failure in the other database.
    pub async fn recover_for_fresh_start(
        database_path: PathBuf,
        rollout_root: &Path,
    ) -> anyhow::Result<Vec<RuntimeDbBackup>> {
        let total = RuntimeInitTimer::total("recover_for_fresh_start");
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
            let root = rollout_root_text(rollout_root)?;
            run_owned_initialization(
                home,
                Some(&database_path),
                "recover_for_fresh_start",
                move |home, mut initialization| async move {
                    backfill::refuse_other_home(&home, &root).await?;
                    let path = recovery_path.as_path();
                    if let Err(error) =
                        Self::recheck_runtime_database(path, spec, &mut initialization).await
                    {
                        if !is_sqlite_corruption_error(&error) {
                            return Err(error);
                        }
                        initialization.backup(path).await?;
                        Self::recheck_runtime_database(path, spec, &mut initialization).await?;
                    }
                    backups.extend(initialization.backups);
                    Ok(backups)
                },
            )
            .await
        }
        .await;
        total.finish(&result);
        result
    }

    async fn recheck_runtime_database(
        path: &Path,
        spec: RuntimeDbSpec,
        initialization: &mut recovery::Initialization,
    ) -> anyhow::Result<()> {
        let migrator = match spec.kind {
            DbKind::State => runtime_state_migrator(),
            DbKind::Logs => runtime_logs_migrator(),
        };
        let pool = open_sqlite(path, &migrator, initialization, spec).await?;
        let result = if matches!(spec.kind, DbKind::State) {
            read_initialized_state(&pool, path).await.map(|_| ())
        } else {
            Ok(())
        };
        pool.close().await;
        result
    }

    async fn init_inner(
        codex_home: PathBuf,
        root: String,
        mut state_init: recovery::Initialization,
    ) -> anyhow::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&codex_home).await?;
        // Opening already resumes quarantines and migrates both databases.
        backfill::refuse_other_home(&codex_home, &root).await?;

        let state_migrator = runtime_state_migrator();
        let state_path = STATE_DB.path(codex_home.as_path());
        let logs_migrator = runtime_logs_migrator();
        let logs_path = LOGS_DB.path(codex_home.as_path());
        // Ask before this process holds connections of its own.
        let queues_held = thread_queues::held_by_older_version(&state_path, &logs_path).await?;
        // Await both independent openers so failure cleanup can close
        // the pool that succeeded concurrently.
        let mut logs_init = state_init.clone();
        let (state, logs) = tokio::join!(
            open_state_sqlite(&state_path, &state_migrator, &mut state_init),
            open_logs_sqlite(&logs_path, &logs_migrator, &mut logs_init),
        );
        if state.is_err() || logs.is_err() {
            for pool in [state.as_ref().ok(), logs.as_ref().ok()].into_iter().flatten() {
                pool.close().await;
            }
        }
        let pool = Arc::new(state?);
        let logs_pool = logs?;
        let (thread_updated_at_millis, thread_recency_at_millis) =
            match read_initialized_state(pool.as_ref(), &state_path).await {
                Ok(value) => value,
                Err(err) => {
                    close_sqlite_pools(&[pool.as_ref(), &logs_pool]).await;
                    return Err(err);
                }
            };
        let thread_updated_at_millis = thread_updated_at_millis.unwrap_or(0);
        let thread_recency_at_millis = thread_recency_at_millis.unwrap_or(0);
        let queue_pool = async {
            backfill::bind_rollout_root(&pool, &root).await?;
            if queues_held {
                warn!("queued prompts stay with the older KD4 version that is still using this home");
                return Ok(Err(QueueDbUnavailable::HeldByOlderVersion));
            }
            thread_queues::open_queue_pool(&codex_home, &pool).await
        }
        .await;
        let (queue_pool, queue_db_created) = match queue_pool {
            Ok(Ok((queues, created))) => (Ok(queues), created),
            Ok(Err(unavailable)) => (Err(unavailable), false),
            Err(err) => {
                close_sqlite_pools(&[pool.as_ref(), &logs_pool]).await;
                return Err(err);
            }
        };
        state_init.backups.extend(logs_init.backups);
        let runtime = Arc::new(Self {
            resumed_backups: state_init.backups,
            pool,
            input_receipts_pool: Default::default(),
            logs_pool,
            queue_pool,
            queue_db_created,
            deleted_thread_log_cleanup: Default::default(),
            closing: Default::default(),
            codex_home,
            thread_updated_at_millis: Arc::new(AtomicI64::new(thread_updated_at_millis)),
            thread_recency_at_millis: Arc::new(AtomicI64::new(thread_recency_at_millis)),
            backfill_worker: Default::default(),
        });
        runtime.schedule_deleted_thread_log_cleanup();
        Ok(runtime)
    }

    /// Quarantines completed on restart, including any moves made before the interruption.
    pub fn resumed_backups(&self) -> &[RuntimeDbBackup] {
        &self.resumed_backups
    }

    /// Return the configured Codex home directory for this runtime.
    pub fn codex_home(&self) -> &Path {
        self.codex_home.as_path()
    }

    pub fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Close all SQLite pools and wait for outstanding pool workers to exit.
    pub async fn close(&self) {
        self.closing.store(true, Ordering::Release);
        // Wait for an admitted writer or seal the empty cell before shutdown.
        if let Some(pool) = self.input_receipts_pool.get_or_init(|| async { None }).await {
            pool.close().await;
        }
        if let Ok(queues) = &self.queue_pool {
            queues.close().await;
        }
        self.logs_pool.close().await;
        self.pool.close().await;
    }
}

fn rollout_root_text(root: &Path) -> anyhow::Result<String> {
    root.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("thread index rollout home is not a UTF-8 path"))
}

async fn run_owned_initialization<T, Fut>(
    home: PathBuf,
    database: Option<&Path>,
    operation: &'static str,
    initialize: impl FnOnce(PathBuf, recovery::Initialization) -> Fut + Send + 'static,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let admission = RuntimeInitTimer::admission(operation);
    let owners = recovery::lock_runtime_initialization(&home, database)
        .await
        .map_err(anyhow::Error::from);
    admission.finish(&owners);
    let owners = owners?;
    // The owned task retains exclusion through pool cleanup even if its
    // caller stops waiting during a migration.
    tokio::spawn(async move {
        initialize(home, recovery::Initialization::new(owners)).await
    })
    .await?
}

async fn read_initialized_state(
    pool: &SqlitePool,
    state_path: &Path,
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
        DbKind::State,
        "post_init_query",
        started.elapsed(),
        &thread_timestamp_millis_result,
    );
    thread_timestamp_millis_result
}
