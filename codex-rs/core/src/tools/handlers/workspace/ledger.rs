//! Owns the stored record of which session changed which file.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_apply_patch::AppliedPatchDelta;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use sqlx::Row;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqlitePoolOptions;

pub(super) fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

// A conservative locator for contention, legacy rows and compilation rechecks.
// It can alias distinct Windows paths. Never use it as a replay path or proof.
pub(super) fn key(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path)
        .ok()
        .or_else(|| {
            Some(
                std::fs::canonicalize(path.parent()?)
                    .ok()?
                    .join(path.file_name()?),
            )
        })
        .unwrap_or_else(|| path.to_owned());
    canonical
        .to_string_lossy()
        .replace('/', "\\")
        .to_lowercase()
}

fn location(home: &Path) -> PathBuf {
    home.join("workspace-ledger-v1.sqlite")
}

pub(super) async fn open(home: &Path) -> sqlx::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(location(home))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_millis(250));
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    // Serialize first open across sessions. Never backfill a legacy locator:
    // neither a current lookup nor matching bytes prove the original spelling.
    let mut schema = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS mutations(seq INTEGER PRIMARY KEY,path TEXT NOT NULL,owner TEXT NOT NULL,parent TEXT,turn TEXT NOT NULL,pre TEXT,post TEXT,before_text TEXT,after_text TEXT,stamp INTEGER DEFAULT(unixepoch()),endpoint TEXT)").execute(&mut *schema).await?;
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('mutations') WHERE name='endpoint')",
    )
    .fetch_one(&mut *schema)
    .await?
    {
        sqlx::query("ALTER TABLE mutations ADD COLUMN endpoint TEXT").execute(&mut *schema).await?;
    }
    sqlx::query("CREATE INDEX IF NOT EXISTS history ON mutations(path,seq)")
        .execute(&mut *schema)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS endpoint_history ON mutations(endpoint,seq)")
        .execute(&mut *schema)
        .await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS claims(path TEXT,owner TEXT,stage TEXT,stamp INTEGER,PRIMARY KEY(path,owner))").execute(&mut *schema).await?;
    schema.commit().await?;
    Ok(db)
}

pub(super) async fn activity(db: &SqlitePool, path: &str, owner: &str) -> sqlx::Result<Vec<Value>> {
    let rows=sqlx::query("SELECT owner,stage FROM claims WHERE path=? AND owner<>? AND stamp>=unixepoch()-180 LIMIT 8").bind(path).bind(owner).fetch_all(db).await?;
    let mut events:Vec<_>=rows.into_iter().map(|r|json!({"session":r.get::<String,_>(0),"claim":serde_json::from_str::<Value>(r.get(1)).ok()})).collect();
    for r in sqlx::query("SELECT owner,parent,turn,pre,post FROM mutations WHERE path=? AND owner<>? AND stamp>=unixepoch()-900 AND seq>coalesce((SELECT max(seq) FROM mutations WHERE path=? AND owner=?),0) ORDER BY seq DESC LIMIT 8")
        .bind(path).bind(owner).bind(path).bind(owner).fetch_all(db).await?{
        let parent:Option<String>=r.get(1);
        events.push(json!({"session":r.get::<String,_>(0),"parent":parent,"relation":if parent.as_deref()==Some(owner){"child"}else{"sibling"},"turn":r.get::<String,_>(2),"pre":r.get::<Option<String>,_>(3),"post":r.get::<Option<String>,_>(4)}));
    }
    Ok(events)
}

pub(super) async fn reader(home: &Path) -> Option<SqlitePool> {
    if !tokio::fs::try_exists(location(home)).await.ok()? {
        return None;
    }
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(location(home))
                .read_only(true)
                .busy_timeout(Duration::from_millis(50)),
        )
        .await
        .ok()
}

pub(in crate::tools::handlers) async fn read_activity(home: &Path, path: &Path, owner: &str) -> Option<Value> {
    let db = reader(home).await?;
    let rows = activity(&db, &key(path), owner).await.ok()?;
    (!rows.is_empty()).then(|| json!(rows))
}

pub(crate) type Bridge = (PathBuf, String, String, Vec<String>);

pub(in crate::tools::handlers) async fn record(
    home: &Path,
    owner: &str,
    parent: Option<String>,
    turn: &str,
    delta: &AppliedPatchDelta,
) -> sqlx::Result<Vec<Bridge>> {
    if delta.changes().is_empty() || !delta.is_exact() {
        return Ok(Vec::new());
    }
    let db = open(home).await?;
    let mut tx = db.begin().await?;
    let mut bridges = Vec::new();
    for change in delta.changes() {
        for effect in change.endpoints().source_first() {
            let endpoint = delta.endpoint_uri(effect.path);
            let native = endpoint.as_ref().and_then(|uri| uri.to_abs_path().ok());
            let p = key(native.as_ref().map_or(effect.path, |path| path.as_path()));
            let identity = endpoint.as_ref().map(PathUri::as_str);
            let pre = effect.before.map(hash);
            let post = effect.after.map(hash);
            sqlx::query("DELETE FROM claims WHERE path=? AND owner=?")
                .bind(&p)
                .bind(owner)
                .execute(&mut *tx)
                .await?;
            if let (Some(end), Some(uri)) = (&pre, &endpoint) {
                let mut cursor = end.clone();
                let mut writers = Vec::new();
                for r in sqlx::query(
                    "SELECT owner,pre,post,endpoint FROM mutations WHERE endpoint=? OR (endpoint IS NULL AND path=?) ORDER BY seq DESC LIMIT 64",
                )
                .bind(uri.as_str())
                .bind(&p)
                .fetch_all(&mut *tx)
                .await?
                {
                    let who: String = r.get(0);
                    if r.get::<Option<&str>, _>(3).is_none()
                        || r.get::<Option<String>, _>(2).as_ref() != Some(&cursor)
                    {
                        break;
                    }
                    if who == owner {
                        if !writers.is_empty() {
                            bridges.push((uri.to_path_buf(), cursor, end.clone(), writers))
                        }
                        break;
                    }
                    let Some(prev) = r.get::<Option<String>, _>(1) else {
                        break;
                    };
                    cursor = prev;
                    writers.push(who);
                }
            }
            sqlx::query("INSERT INTO mutations(path,owner,parent,turn,pre,post,before_text,after_text,endpoint) VALUES(?,?,?,?,?,?,?,?,?)")
                .bind(&p).bind(owner).bind(&parent).bind(turn).bind(pre).bind(post)
                .bind(effect.before).bind(effect.after).bind(identity).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(bridges)
}
