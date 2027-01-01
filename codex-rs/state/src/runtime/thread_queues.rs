//! Owns durable thread-queue storage and its migration from the disposable catalog.

use super::RuntimeDbPath;
use super::StateRuntime;
use super::connections::read_existing;
use super::open_read_only_state_pool;
use super::state_db_path;
use codex_protocol::ThreadId;
use log::LevelFilter;
use sqlx::ConnectOptions as _;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::sqlite::SqliteSynchronous;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use uuid::Uuid;

const QUEUE_DATABASE: &str = "thread-queues.sqlite";
// An update starts the new version while the old one may still be closing.
const OLDER_VERSION_EXIT_WAIT: Duration = Duration::from_secs(5);
const QUEUES_HELD_BY_OLDER_VERSION: &str = "queued prompts are unavailable: an older KD4 version is still using this home. Close it, then restart this one";
/// Names the queue database in diagnostics.
pub const QUEUE_DB_LABEL: &str = "queue DB";

const CATALOG_IS_BOUND: &str =
    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'thread_queue_binding')";
const AUTHORITY_MATCHES: &str = "SELECT EXISTS(SELECT 1 FROM main.queue_authority q
         JOIN catalog.thread_queue_binding b ON q.identity = b.identity
         JOIN catalog.backfill_state s ON s.id = 1
         WHERE q.id = 1 AND (q.rollout_root IS NULL OR q.rollout_root = s.rollout_root))";
const AUTHORITY_MISMATCH: &str = "queue authority does not match the catalog or rollout home";

// Not one of `runtime_db_paths`: those can be quarantined and rebuilt, this one cannot.
pub fn queue_db_path(home: &Path) -> RuntimeDbPath {
    RuntimeDbPath { label: QUEUE_DB_LABEL, path: home.join(QUEUE_DATABASE) }
}

/// Whether startup refuses to run without the queue database. Writes nothing.
pub async fn queue_db_is_required(home: &Path) -> anyhow::Result<bool> {
    let catalog = state_db_path(home);
    if !tokio::fs::try_exists(&catalog).await? {
        return Ok(false);
    }
    let pool = open_read_only_state_pool(&catalog).await?;
    let bound = sqlx::query_scalar(CATALOG_IS_BOUND).fetch_one(&pool).await;
    pool.close().await;
    Ok(bound?)
}

/// Fails where startup would refuse an intact queue database as not the catalog's own. Writes nothing.
pub async fn check_queue_db_authority(home: &Path) -> anyhow::Result<()> {
    let pool = open_read_only_state_pool(&home.join(QUEUE_DATABASE)).await?;
    let matched = async {
        let catalog = state_db_path(home);
        let catalog = catalog.to_str().ok_or_else(|| anyhow::anyhow!("invalid catalog path"))?;
        let mut connection = pool.acquire().await?;
        sqlx::query("ATTACH DATABASE ? AS catalog").bind(catalog).execute(&mut *connection).await?;
        anyhow::Ok(sqlx::query_scalar::<_, bool>(AUTHORITY_MATCHES).fetch_one(&mut *connection).await?)
    }
    .await;
    pool.close().await;
    anyhow::ensure!(matched?, AUTHORITY_MISMATCH);
    Ok(())
}

impl StateRuntime {
    fn queues(&self) -> anyhow::Result<&SqlitePool> {
        self.queue_pool.as_ref().ok_or_else(|| anyhow::anyhow!(QUEUES_HELD_BY_OLDER_VERSION))
    }

    /// The caller holds the per-thread queue lock across read/modify/write.
    /// A loaded thread may precede backfill: absence from the index must not
    /// mask its queue. Only a committed deletion witness retires custody.
    pub async fn read_thread_queue(&self, thread_id: ThreadId) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query_scalar(
            "SELECT payload FROM main.thread_queues WHERE thread_id = ?1
             AND NOT EXISTS (SELECT 1 FROM catalog.deleted_thread_owners WHERE thread_id = ?1)",
        )
        .bind(thread_id.to_string())
        .fetch_optional(self.queues()?)
        .await?)
    }

    /// Read just the published revision of locally subscribed queues.
    pub async fn read_thread_queue_revisions(
        &self,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<Vec<(ThreadId, u64)>> {
        let mut revisions = Vec::new();
        for chunk in thread_ids.chunks(64) {
            let mut query = sqlx::QueryBuilder::new(
                // The JSON text operator preserves unsigned revisions above
                // SQLite's signed integer range instead of converting them to REAL.
                "SELECT q.thread_id, q.payload -> '$.revision'
                 FROM main.thread_queues q JOIN catalog.threads t ON q.thread_id = t.id
                 WHERE t.archived = 0 AND json_valid(q.payload) AND q.thread_id IN (",
            );
            {
                let mut values = query.separated(", ");
                for id in chunk {
                    values.push_bind(id.to_string());
                }
            }
            query.push(")");
            for (id, revision) in query
                .build_query_as::<(String, Option<String>)>()
                .fetch_all(self.queues()?)
                .await?
            {
                if let (Ok(id), Some(revision)) = (ThreadId::from_string(&id), revision)
                    && let Ok(revision) = revision.parse()
                {
                    revisions.push((id, revision));
                }
            }
        }
        Ok(revisions)
    }

    /// Persist only for an existing, unarchived thread. This also fences a queue
    /// write racing thread deletion or archival.
    pub async fn write_thread_queue(
        &self,
        thread_id: ThreadId,
        payload: &str,
    ) -> anyhow::Result<()> {
        // Reserve both SQLite writers through commit, but change only the
        // queue DB. Never rely on cross-database atomicity with a WAL catalog.
        let mut tx = self.queues()?.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "UPDATE main.queue_authority SET rollout_root =
                (SELECT rollout_root FROM catalog.backfill_state WHERE id = 1)
             WHERE rollout_root IS NULL",
        )
        .execute(&mut *tx)
        .await?;
        let result = sqlx::query(
            "INSERT INTO main.thread_queues (thread_id, payload)
             SELECT id, ? FROM catalog.threads WHERE id = ? AND archived = 0
             ON CONFLICT(thread_id) DO UPDATE SET payload = excluded.payload",
        )
        .bind(payload)
        .bind(thread_id.to_string())
        .execute(&mut *tx)
        .await?;
        anyhow::ensure!(result.rows_affected() == 1, "thread not found or archived");
        tx.commit().await?;
        Ok(())
    }

    /// Run only after the catalog commit. A cancelled or failed purge is
    /// retried from the same permanent deletion witnesses on the next open.
    pub(in crate::runtime) async fn purge_deleted_thread_queues(
        &self,
        thread_ids_json: &str,
    ) -> anyhow::Result<()> {
        // The later migration purges by the same witnesses.
        let Some(queues) = &self.queue_pool else { return Ok(()) };
        sqlx::query(
            "DELETE FROM main.thread_queues
             WHERE thread_id IN (SELECT value FROM json_each(?))
               AND thread_id IN (SELECT thread_id FROM catalog.deleted_thread_owners)",
        )
        .bind(thread_ids_json)
        .execute(queues)
        .await?;
        Ok(())
    }
}

/// The rollout home whose prompts the queue database holds, read without changing it.
pub(super) async fn recorded_rollout_root(home: &Path) -> anyhow::Result<Option<String>> {
    Ok(read_existing(
        &home.join(QUEUE_DATABASE),
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'queue_authority')",
        "SELECT rollout_root FROM queue_authority WHERE id = 1",
    )
    .await?
    .flatten())
}

/// Whether a running older version still serves its queues from the catalog, so that moving
/// them would break it. Every version that knows the new place has already moved them, and the
/// initialization locks, which the caller holds, keep out a process that is just starting.
pub(super) async fn held_by_older_version(catalog: &Path, logs: &Path) -> anyhow::Result<bool> {
    let legacy = read_existing(
        catalog,
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'thread_queues')",
        "SELECT thread_id FROM thread_queues LIMIT 1",
    )
    .await?
    .is_some();
    let deadline = Instant::now() + OLDER_VERSION_EXIT_WAIT;
    while legacy && (has_open_connection(catalog)? || has_open_connection(logs)?) {
        if Instant::now() >= deadline {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(false)
}

/// SQLite keeps a shared lock on a WAL database for as long as a connection is open.
fn has_open_connection(path: &Path) -> std::io::Result<bool> {
    let file = match std::fs::File::options().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock() {
        Ok(()) => file.unlock().map(|()| false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

pub(super) async fn open_queue_pool(
    home: &Path,
    catalog: &SqlitePool,
) -> anyhow::Result<SqlitePool> {
    // Never classify damage to the non-rebuildable queue as disposable
    // catalog corruption. Startup must stop rather than quarantine either.
    open_authority(home, catalog)
        .await
        .map_err(|error| anyhow::anyhow!("cannot open {QUEUE_DATABASE}: {error}"))
}

async fn open_authority(home: &Path, catalog: &SqlitePool) -> anyhow::Result<SqlitePool> {
    let bound: bool = sqlx::query_scalar(CATALOG_IS_BOUND).fetch_one(catalog).await?;
    let catalog_path = catalog
        .connect_options()
        .get_filename()
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("invalid catalog path"))?
        .to_owned();
    let options = SqliteConnectOptions::new()
        .filename(home.join(QUEUE_DATABASE))
        .synchronous(SqliteSynchronous::Extra)
        .pragma("secure_delete", "ON")
        .log_statements(LevelFilter::Off);
    let queues = SqlitePoolOptions::new()
        .max_connections(5)
        .after_connect(move |connection, _| {
            let path = catalog_path.clone();
            Box::pin(async move {
                sqlx::query("ATTACH DATABASE ? AS catalog")
                    .bind(path)
                    .execute(&mut *connection)
                    .await?;
                sqlx::query("PRAGMA catalog.synchronous = EXTRA")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options.clone().create_if_missing(!bound))
        .await?;
    queues.set_connect_options(options);
    if let Err(error) = initialize(&queues, bound).await {
        queues.close().await;
        return Err(error);
    }
    Ok(queues)
}

async fn initialize(queues: &SqlitePool, bound: bool) -> anyhow::Result<()> {
    if !bound {
        migrate(queues).await?;
    }
    let matched: bool = sqlx::query_scalar(AUTHORITY_MATCHES).fetch_one(queues).await?;
    anyhow::ensure!(matched, AUTHORITY_MISMATCH);

    // Never infer deletion from an empty, rebuilding or incomplete catalog.
    sqlx::query(
        "DELETE FROM main.thread_queues
         WHERE thread_id IN (SELECT thread_id FROM catalog.deleted_thread_owners)",
    )
    .execute(queues)
    .await?;
    Ok(())
}

// Each commit changes only one database. The renamed table is both the frozen
// source and a restart witness: an older client cannot keep accepting writes
// into a catalog that this process has already copied.
async fn migrate(queues: &SqlitePool) -> anyhow::Result<()> {
    let mut freeze = queues.begin_with("BEGIN IMMEDIATE").await?;
    let legacy: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM catalog.sqlite_schema WHERE name = 'thread_queues')",
    )
    .fetch_one(&mut *freeze)
    .await?;
    if legacy {
        sqlx::query("ALTER TABLE catalog.thread_queues RENAME TO thread_queue_import")
            .execute(&mut *freeze)
            .await?;
    }
    freeze.commit().await?;

    let mut copy = queues.begin_with("BEGIN IMMEDIATE").await?;
    let fresh: bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT 1 FROM main.sqlite_schema)")
        .fetch_one(&mut *copy)
        .await?;
    if fresh {
        sqlx::query(
            "CREATE TABLE main.queue_authority (
                id INTEGER PRIMARY KEY CHECK (id = 1), identity TEXT NOT NULL, rollout_root TEXT
             )",
        )
        .execute(&mut *copy)
        .await?;
        sqlx::query("INSERT INTO main.queue_authority (id, identity) VALUES (1, ?)")
            .bind(Uuid::new_v4().to_string())
            .execute(&mut *copy)
            .await?;
        sqlx::query(
            "CREATE TABLE main.thread_queues (thread_id TEXT PRIMARY KEY NOT NULL, payload TEXT NOT NULL)",
        )
        .execute(&mut *copy)
        .await?;
    }
    let root: Option<String> = sqlx::query_scalar(
        "SELECT rollout_root FROM catalog.backfill_state WHERE id = 1",
    )
    .fetch_one(&mut *copy)
    .await?;
    let owner: Option<String> = sqlx::query_scalar(
        "SELECT rollout_root FROM main.queue_authority WHERE id = 1",
    )
    .fetch_one(&mut *copy)
    .await?;
    anyhow::ensure!(
        root.is_none() || owner.is_none() || root == owner,
        "queue authority belongs to a different rollout home"
    );
    if owner.is_none() && root.is_some() {
        sqlx::query("UPDATE main.queue_authority SET rollout_root = ? WHERE id = 1")
            .bind(&root)
            .execute(&mut *copy)
            .await?;
    }
    // Copy opaque bytes, including archived queues and future versions. A
    // restart may find the same bytes already committed; a disagreement is
    // never resolved by comparing revisions (no-op receipts can share one).
    sqlx::query(
        "INSERT INTO main.thread_queues (thread_id, payload)
         SELECT thread_id, payload FROM catalog.thread_queue_import WHERE true
         ON CONFLICT(thread_id) DO NOTHING",
    )
    .execute(&mut *copy)
    .await?;
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM catalog.thread_queue_import old
         LEFT JOIN main.thread_queues q USING (thread_id) WHERE q.payload IS NOT old.payload)",
    )
    .fetch_one(&mut *copy)
    .await?;
    anyhow::ensure!(!conflict, "conflicting legacy and durable thread queues; preserved both");
    copy.commit().await?;

    let mut retire = queues.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("CREATE TABLE catalog.thread_queue_binding (identity TEXT PRIMARY KEY NOT NULL)")
        .execute(&mut *retire)
        .await?;
    sqlx::query(
        "INSERT INTO catalog.thread_queue_binding SELECT identity FROM main.queue_authority WHERE id = 1",
    )
    .execute(&mut *retire)
    .await?;
    if let Some(owner) = owner {
        // Rebuilding a catalog cannot grant another rollout home access.
        sqlx::query("UPDATE catalog.backfill_state SET rollout_root = ? WHERE id = 1 AND rollout_root IS NULL")
            .bind(owner)
            .execute(&mut *retire)
            .await?;
    }
    sqlx::query("DROP TABLE catalog.thread_queue_import")
        .execute(&mut *retire)
        .await?;
    retire.commit().await?;
    Ok(())
}
