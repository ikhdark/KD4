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

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

// A conservative locator for contention, uncaptured endpoints and the inputs of a run.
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

async fn open(home: &Path) -> sqlx::Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(location(home))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_millis(250));
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    // Serialize first open across sessions.
    let mut schema = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS mutations(seq INTEGER PRIMARY KEY,path TEXT NOT NULL,owner TEXT NOT NULL,parent TEXT,turn TEXT NOT NULL,pre TEXT,post TEXT,stamp INTEGER DEFAULT(unixepoch()),endpoint TEXT)").execute(&mut *schema).await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS history ON mutations(path,seq)")
        .execute(&mut *schema)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS endpoint_history ON mutations(endpoint,seq)")
        .execute(&mut *schema)
        .await?;
    schema.commit().await?;
    Ok(db)
}

async fn activity(db: &SqlitePool, path: &str, owner: &str) -> sqlx::Result<Vec<Value>> {
    let mut events = Vec::new();
    for r in sqlx::query("SELECT owner,parent,turn,pre,post FROM mutations WHERE path=? AND owner<>? AND stamp>=unixepoch()-900 AND seq>coalesce((SELECT max(seq) FROM mutations WHERE path=? AND owner=?),0) ORDER BY seq DESC LIMIT 8")
        .bind(path).bind(owner).bind(path).bind(owner).fetch_all(db).await?{
        let parent:Option<String>=r.get(1);
        events.push(json!({"session":r.get::<String,_>(0),"parent":parent,"relation":if parent.as_deref()==Some(owner){"child"}else{"sibling"},"turn":r.get::<String,_>(2),"pre":r.get::<Option<String>,_>(3),"post":r.get::<Option<String>,_>(4)}));
    }
    Ok(events)
}

async fn reader(home: &Path) -> Option<SqlitePool> {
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

/// The newest recorded edit, so that later ones can be told apart. `None` if the
/// record cannot be read.
pub(super) async fn position(home: &Path) -> Option<i64> {
    if !tokio::fs::try_exists(location(home)).await.ok()? {
        return Some(0);
    }
    sqlx::query_scalar("SELECT coalesce(max(seq),0) FROM mutations").fetch_one(&reader(home).await?).await.ok()
}

/// One published change of one file, by any session of this KD4 home.
pub(super) struct Edit {
    pub(super) seq: i64,
    pub(super) key: String,
    pub(super) path: PathBuf,
    pub(super) owner: String,
    /// The hash of the text it replaced, if there was a file.
    pub(super) before: Option<String>,
}

/// The edits recorded after `position`, oldest first.
pub(super) async fn edits_after(home: &Path, position: i64) -> Vec<Edit> {
    let Some(db) = reader(home).await else { return Vec::new(); };
    let rows = sqlx::query_as::<_, (i64, String, String, String, Option<String>)>(
        "SELECT seq,path,endpoint,owner,pre FROM mutations WHERE seq>? AND endpoint IS NOT NULL ORDER BY seq",
    )
    .bind(position)
    .fetch_all(&db)
    .await
    .unwrap_or_default();
    rows.into_iter().filter_map(|(seq, key, endpoint, owner, before)| {
        let path = PathUri::parse(&endpoint).ok()?.to_abs_path().ok()?.to_path_buf();
        Some(Edit { seq, key, path, owner, before })
    }).collect()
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
                    // An endpoint that was not captured cannot continue the chain.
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
            sqlx::query("INSERT INTO mutations(path,owner,parent,turn,pre,post,endpoint) VALUES(?,?,?,?,?,?,?)")
                .bind(&p).bind(owner).bind(&parent).bind(turn).bind(pre).bind(post)
                .bind(identity).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(bridges)
}
