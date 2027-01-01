//! Owns the stored record of which session changed which file.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use codex_apply_patch::AppliedPatchDelta;
use codex_utils_path_uri::PathUri;
use futures::TryStreamExt;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::SqliteJournalMode;
use sqlx::sqlite::SqlitePoolOptions;

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

// A conservative locator for contention, uncaptured endpoints and the inputs of a run.
// It can alias distinct Windows paths. Never use it as a replay path or proof.
pub(crate) fn key(path: &Path) -> String {
    // A deleted file can have lost its folder as well.
    let canonical = path.ancestors().find_map(|folder| {
        let real = std::fs::canonicalize(folder).ok()?;
        Some(match path.strip_prefix(folder) {
            Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
            _ => real,
        })
    });
    canonical
        .unwrap_or_else(|| path.to_owned())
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

/// How long after an edit the work that it belongs to can still be going on.
pub(super) const IN_PROGRESS: Duration = Duration::from_secs(15 * 60);

// Older builds stored the whole texts of a file before its stamp and endpoint, up to tens of
// megabytes a row, and SQLite reads through them to reach either. No row below the newest edit that
// is an hour too old is asked for its stamp. The hour keeps edits from before a clock was set back.
async fn activity(db: &mut SqliteConnection, path: &str, owner: &str) -> sqlx::Result<Vec<Value>> {
    let mut events = Vec::new();
    for r in sqlx::query("SELECT owner,parent,turn,pre,post FROM mutations WHERE path=? AND owner<>? AND stamp>=unixepoch()-? AND seq>max(coalesce((SELECT max(seq) FROM mutations WHERE path=? AND owner=?),0),coalesce((SELECT seq FROM mutations WHERE stamp<unixepoch()-4500 ORDER BY seq DESC LIMIT 1),0)) ORDER BY seq DESC LIMIT 8")
        .bind(path).bind(owner).bind(IN_PROGRESS.as_secs().cast_signed()).bind(path).bind(owner).fetch_all(db).await?{
        let parent:Option<String>=r.get(1);
        events.push(json!({"session":r.get::<String,_>(0),"parent":parent,"relation":if parent.as_deref()==Some(owner){"child"}else{"sibling"},"turn":r.get::<String,_>(2),"pre":r.get::<Option<String>,_>(3),"post":r.get::<Option<String>,_>(4)}));
    }
    Ok(events)
}

async fn reader(home: &Path) -> Option<SqliteConnection> {
    let path = location(home);
    if !tokio::fs::try_exists(&path).await.ok()? {
        return None;
    }
    // One lookup owns this connection. Don't start a pool and its maintenance tasks.
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        // `left_by` stops early. Do not read rows ahead of it.
        .row_buffer_size(1)
        .busy_timeout(Duration::from_millis(50));
    let deadline = tokio::time::Instant::now() + SqlitePoolOptions::new().get_acquire_timeout();
    let connection = tokio::time::timeout_at(deadline, options.connect()).await.ok()?.ok()?;
    (tokio::time::Instant::now() < deadline).then_some(connection)
}

/// The newest recorded edit, so that later ones can be told apart. `None` if the
/// record cannot be read.
pub(crate) async fn position(home: &Path) -> Option<i64> {
    if !tokio::fs::try_exists(location(home)).await.ok()? {
        return Some(0);
    }
    sqlx::query_scalar("SELECT coalesce(max(seq),0) FROM mutations").fetch_one(&mut reader(home).await?).await.ok()
}

/// One published change of one file, by any session of this KD4 home.
pub(crate) struct Edit {
    pub(super) seq: i64,
    pub(crate) key: String,
    pub(super) path: PathBuf,
    pub(super) owner: String,
    /// The thread that the user works with, for an edit by one of its agents.
    parent: Option<String>,
    /// The hash of the text it replaced, if there was a file.
    pub(crate) before: Option<String>,
    /// The hash of the text it left, if it left a file.
    pub(crate) after: Option<String>,
}

impl Edit {
    /// Whether this thread or one of its agents made it.
    pub(crate) fn is_by(&self, thread: &str) -> bool {
        self.owner == thread || self.parent.as_deref() == Some(thread)
    }
}

/// The edits recorded after `position`, oldest first. `None` if the record cannot be read.
pub(crate) async fn edits_after(home: &Path, position: i64) -> Option<Vec<Edit>> {
    if !tokio::fs::try_exists(location(home)).await.ok()? {
        // Nothing was ever recorded, unless a position says that the record has been lost.
        return (position == 0).then(Vec::new);
    }
    let mut db = reader(home).await?;
    let rows = sqlx::query_as::<_, (i64, String, String, String, Option<String>, Option<String>, Option<String>)>(
        "SELECT seq,path,endpoint,owner,parent,pre,post FROM mutations WHERE seq>? AND endpoint IS NOT NULL ORDER BY seq",
    )
    .bind(position)
    .fetch_all(&mut db)
    .await
    .ok()?;
    Some(rows.into_iter().filter_map(|(seq, key, endpoint, owner, parent, before, after)| {
        let path = PathUri::parse(&endpoint).ok()?.to_abs_path().ok()?.to_path_buf();
        Some(Edit { seq, key, path, owner, parent, before, after })
    }).collect())
}

/// The position just before the first of this thread's own recent edits. Only the leading columns are
/// read: an old record can hold whole files in front of the others.
pub(super) async fn before_own_edits(home: &Path, thread: &str) -> Option<i64> {
    const RECENT: i64 = 3_000;
    sqlx::query_scalar::<_, Option<i64>>(
        "SELECT min(seq)-1 FROM (SELECT seq,owner,parent FROM mutations ORDER BY seq DESC LIMIT ?) WHERE owner=? OR parent=?",
    )
    .bind(RECENT)
    .bind(thread)
    .bind(thread)
    .fetch_one(&mut reader(home).await?)
    .await
    .ok()?
}

/// One recorded edit, with everything that tells whose it is.
#[derive(Debug)]
pub(super) struct Recent {
    pub(super) key: String,
    pub(super) path: PathBuf,
    /// The thread that made it.
    pub(super) owner: String,
    /// The thread that the user works with, also for an edit by one of its agents.
    pub(super) session: String,
    pub(super) content: Content,
    /// It can be up to `STAMP_STEP` younger.
    pub(super) at: SystemTime,
}

/// The edits since then, newest first. `None` if the record cannot be read.
pub(super) async fn recent(home: &Path, since: SystemTime) -> Option<Vec<Recent>> {
    if !tokio::fs::try_exists(location(home)).await.ok()? {
        return Some(Vec::new());
    }
    let since = since.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs().cast_signed();
    let mut db = reader(home).await?;
    // Times have no index. Edits are recorded in their order, so stop at the first older one.
    let mut rows = sqlx::query_as::<_, (String, Option<String>, String, Option<String>, Content, i64)>(
        "SELECT path,endpoint,owner,parent,post,stamp FROM mutations ORDER BY seq DESC",
    )
    .fetch(&mut db);
    let mut edits = Vec::new();
    while let Some((key, endpoint, owner, parent, content, stamp)) = rows.try_next().await.ok()? {
        if stamp < since {
            break;
        }
        let path = endpoint.and_then(|uri| PathUri::parse(&uri).ok()?.to_abs_path().ok());
        edits.extend(path.map(|path| Recent {
            key, path: path.to_path_buf(), session: parent.unwrap_or_else(|| owner.clone()), owner,
            content, at: time(stamp),
        }));
    }
    Some(edits)
}

/// The hash of a file's content. None where there is no file.
pub(crate) type Content = Option<String>;

/// More edits of one file than other sessions make while this one works on it.
const MAX_CHAIN: i64 = 64;
const CHAIN_LIMIT: Duration = Duration::from_secs(1);
/// The record counts whole seconds, so an edit can be this much younger than its time says.
pub(super) const STAMP_STEP: Duration = Duration::from_secs(1);

/// The last edit of a file, as the session that made it knows it itself.
#[derive(Debug)]
pub(crate) struct OwnEdit {
    pub(crate) content: Content,
    pub(crate) at: SystemTime,
}

/// What this session left of a file that others changed after it.
#[derive(Debug)]
pub(crate) struct Left {
    pub(crate) content: Content,
    /// A time at which this session was done with it.
    pub(crate) done: SystemTime,
    /// Nobody else changed it before this time.
    pub(crate) until: SystemTime,
}

/// Who left a file in one of its states, by an unbroken chain of recorded edits.
#[derive(Debug)]
enum LeftBy {
    /// Only other sessions, since it held the earlier content. That ended no earlier than this.
    Others(SystemTime),
    /// Other sessions, on top of an edit of this one.
    OthersAfterOwn(Left),
    /// This session, or an edit that nobody recorded.
    Unknown,
}

/// One state of a file.
struct State {
    path: PathBuf,
    content: Content,
    /// An earlier content, at which the search for who changed it can end, and when an edit left that,
    /// if it is known.
    since: Option<(Content, Option<SystemTime>)>,
}

fn time(stamp: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(stamp.max(0).cast_unsigned())
}

/// Agents name the thread of their session, `root`, as their parent. `stored_at` is the second in which
/// the state was stored, and edits after that say nothing about it. Without it the state is the one on
/// disk: if the newest edit did not leave that, nobody recorded who did.
async fn left_by(db: &mut SqliteConnection, root: &str, state: &State, stored_at: Option<i64>) -> sqlx::Result<LeftBy> {
    let mut rows = sqlx::query_as::<_, (String, Option<String>, Content, Content, i64, Option<String>)>(
        "SELECT owner,parent,pre,post,stamp,endpoint FROM mutations WHERE path=? ORDER BY seq DESC LIMIT ?",
    )
    .bind(key(&state.path))
    .bind(MAX_CHAIN)
    .fetch(db);
    let is_later = |stamp: i64, after: &Content| {
        stored_at.is_some_and(|stored| stamp > stored || stamp == stored && *after != state.content)
    };
    let mut next = rows.try_next().await?;
    while next.as_ref().is_some_and(|(_, _, _, after, stamp, _)| is_later(*stamp, after)) {
        next = rows.try_next().await?;
    }
    let mut content = state.content.clone();
    let mut until = None;
    while let Some((owner, parent, before, after, stamp, endpoint)) = next {
        // An endpoint that was not captured cannot continue the chain.
        if endpoint.is_none() || after != content {
            break;
        }
        if owner == root || parent.as_deref() == Some(root) {
            let Some(until) = until else { break };
            return Ok(LeftBy::OthersAfterOwn(Left { content, done: time(stamp) + STAMP_STEP, until }));
        }
        let since = time(stamp);
        (content, until) = (before, Some(since));
        next = rows.try_next().await?;
        // The same content can also have come back, after somebody had changed what the edit left.
        let is_reached = state.since.as_ref().is_some_and(|(earlier, at)| {
            let older = next.as_ref().map(|(.., stamp, _)| time(*stamp));
            *earlier == content && at.is_none_or(|at| older.is_none_or(|older| older <= at))
        });
        if is_reached {
            return Ok(LeftBy::Others(since));
        }
    }
    Ok(LeftBy::Unknown)
}

/// If the record does not answer in time, nothing is known about any of the files.
async fn all_left_by(home: &Path, root: &str, files: Vec<State>, stored_at: Option<i64>) -> Vec<(PathBuf, LeftBy)> {
    if files.is_empty() {
        return Vec::new();
    }
    let find = async {
        let Some(mut db) = reader(home).await else { return Vec::new() };
        let mut found = Vec::new();
        for state in files {
            let by = left_by(&mut db, root, &state, stored_at).await;
            found.extend(by.ok().map(|by| (state.path, by)));
        }
        found
    };
    tokio::time::timeout(CHAIN_LIMIT, find).await.unwrap_or_default()
}

/// Those of the files that only other sessions have changed between the two contents, of which the later
/// one is on disk or was stored in that second. Without a full record, a file stays with the session
/// that asks.
pub(crate) async fn changed_by_others(
    home: &Path, root: &str, files: Vec<(PathBuf, Content, Content)>, stored_at: Option<i64>,
) -> BTreeSet<PathBuf> {
    let files = files.into_iter().map(|(path, before, content)| State { path, content, since: Some((before, None)) }).collect();
    let found = all_left_by(home, root, files, stored_at).await.into_iter();
    found.filter(|(_, by)| matches!(by, LeftBy::Others(_))).map(|(path, _)| path).collect()
}

/// Those of the files, as they are now, that other sessions changed after this one had. Each comes with
/// the last edit that this session itself knows of, which the record can lack.
pub(crate) async fn changed_later_by_others(
    home: &Path, root: &str, files: Vec<(PathBuf, Content, Option<OwnEdit>)>,
) -> BTreeMap<PathBuf, Left> {
    let mut known = BTreeMap::new();
    let files = files.into_iter().map(|(path, content, last)| {
        let since = last.as_ref().map(|last| (last.content.clone(), Some(last.at)));
        known.extend(last.map(|last| (path.clone(), last)));
        State { path, content, since }
    }).collect();
    let found = all_left_by(home, root, files, /*stored_at*/ None).await.into_iter();
    found.filter_map(|(path, by)| {
        let left = match by {
            LeftBy::Others(until) => {
                let OwnEdit { content, at } = known.remove(&path)?;
                Left { content, done: at, until }
            }
            LeftBy::OthersAfterOwn(left) => left,
            LeftBy::Unknown => return None,
        };
        Some((path, left))
    }).collect()
}

pub(in crate::tools::handlers) async fn read_activity(home: &Path, path: &Path, owner: &str) -> Option<Value> {
    let mut db = reader(home).await?;
    let rows = activity(&mut db, &key(path), owner).await.ok()?;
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
                // Both endpoints come from the index, never from behind the texts of an older build.
                for r in sqlx::query(
                    "SELECT owner,pre,post,endpoint,seq FROM mutations INDEXED BY endpoint_history WHERE endpoint=?
                     UNION ALL
                     SELECT owner,pre,post,NULL,seq FROM mutations m INDEXED BY history WHERE path=?
                       AND EXISTS(SELECT 1 FROM mutations n INDEXED BY endpoint_history WHERE n.endpoint IS NULL AND n.seq=m.seq)
                     ORDER BY seq DESC LIMIT 64",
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
