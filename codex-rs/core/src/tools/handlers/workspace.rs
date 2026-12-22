//! Advisory WAL, isolated by KD4 home and canonical workspace endpoint.
//! No ledger operation writes source. Inverse plans must return through apply_patch.
use super::{parse_arguments, wait_for_tool_environment};
use crate::FunctionCallError;
use crate::tools::context::{ToolInvocation, ToolPayload, boxed_tool_output};
use crate::tools::registry::{CoreToolRuntime, ToolExecutor};
use codex_apply_patch::{AppliedPatchDelta, AppliedPatchFileChange};
use codex_tools::{JsonSchema, JsonToolOutput, ResponsesApiTool, ToolName, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) mod compilation;

fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}
fn key(path: &Path) -> String {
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
    sqlx::query("CREATE TABLE IF NOT EXISTS mutations(seq INTEGER PRIMARY KEY,path TEXT NOT NULL,owner TEXT NOT NULL,parent TEXT,turn TEXT NOT NULL,pre TEXT,post TEXT,before_text TEXT,after_text TEXT,stamp INTEGER DEFAULT(unixepoch()))").execute(&db).await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS history ON mutations(path,seq)")
        .execute(&db)
        .await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS claims(path TEXT,owner TEXT,stage TEXT,stamp INTEGER,PRIMARY KEY(path,owner))").execute(&db).await?;
    Ok(db)
}
async fn activity(db: &SqlitePool, path: &str, owner: &str) -> sqlx::Result<Vec<Value>> {
    let rows=sqlx::query("SELECT owner,stage FROM claims WHERE path=? AND owner<>? AND stamp>=unixepoch()-180 LIMIT 8").bind(path).bind(owner).fetch_all(db).await?;
    let mut events:Vec<_>=rows.into_iter().map(|r|json!({"session":r.get::<String,_>(0),"claim":serde_json::from_str::<Value>(r.get(1)).ok()})).collect();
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

pub(super) async fn read_activity(home: &Path, path: &Path, owner: &str) -> Option<Value> {
    let db = reader(home).await?;
    let rows = activity(&db, &key(path), owner).await.ok()?;
    (!rows.is_empty()).then(|| json!(rows))
}

pub(crate) type Bridge = (PathBuf, String, String, Vec<String>);
pub(super) async fn record(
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
    for original in delta.changes() {
        let change = delta.endpoint_change(original);
        let mut endpoints = Vec::new();
        match &change.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => endpoints.push((&change.path, overwritten_content.as_ref(), Some(content))),
            AppliedPatchFileChange::Delete { content } => {
                endpoints.push((&change.path, Some(content), None))
            }
            AppliedPatchFileChange::Update {
                move_path,
                old_content,
                new_content,
                overwritten_move_content,
            } => {
                if let Some(to) = move_path {
                    endpoints.push((&change.path, Some(old_content), None));
                    endpoints.push((to, overwritten_move_content.as_ref(), Some(new_content)));
                } else {
                    endpoints.push((&change.path, Some(old_content), Some(new_content)))
                }
            }
        }
        for (path, before, after) in endpoints {
            let p = key(path);
            let pre = before.map(|v| hash(v));
            let post = after.map(|v| hash(v));
            sqlx::query("DELETE FROM claims WHERE path=? AND owner=?")
                .bind(&p)
                .bind(owner)
                .execute(&mut *tx)
                .await?;
            if let Some(end) = &pre {
                let mut cursor = end.clone();
                let mut writers = Vec::new();
                for r in sqlx::query(
                    "SELECT owner,pre,post FROM mutations WHERE path=? ORDER BY seq DESC LIMIT 64",
                )
                .bind(&p)
                .fetch_all(&mut *tx)
                .await?
                {
                    let who: String = r.get(0);
                    if r.get::<Option<String>, _>(2).as_ref() != Some(&cursor) {
                        break;
                    }
                    if who == owner {
                        if !writers.is_empty() {
                            bridges.push((path.clone(), cursor, end.clone(), writers))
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
            sqlx::query("INSERT INTO mutations(path,owner,parent,turn,pre,post,before_text,after_text) VALUES(?,?,?,?,?,?,?,?)")
                .bind(&p).bind(owner).bind(&parent).bind(turn).bind(pre).bind(post).bind(before).bind(after).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(bridges)
}

// Rebase the reverse diff (post -> pre) over edits (post -> current).
// Use LF-inclusive slices to retain exact terminators. No fuzzy relocation.
fn invert(pre: &str, post: &str, current: &str) -> Result<String, Value> {
    let a = post.split_inclusive('\n').collect::<Vec<_>>();
    let b = pre.split_inclusive('\n').collect::<Vec<_>>();
    let mut c = current.split_inclusive('\n').collect::<Vec<_>>();
    let mut config = similar::TextDiff::configure();
    config.timeout(Duration::from_millis(200));
    let own = config.diff_slices(&a, &b);
    let other = config.diff_slices(&a, &c);
    let changes = |op: &&similar::DiffOp| !matches!(op, similar::DiffOp::Equal { .. });
    let mut edits = Vec::new();
    let mut it = other.ops().iter().filter(changes).peekable();
    let mut offset = 0isize;
    for op in own.ops().iter().filter(changes) {
        let old = op.old_range();
        while let Some(x) = it.peek() {
            let r = x.old_range();
            if r.start > old.end {
                break;
            }
            if r.end >= old.start {
                return Err(
                    json!({"reason":"adjacent or overlapping edit","inverse":op.old_range(),"restore":b[op.new_range()],"intervening":r,"observed":c[x.new_range()]}),
                );
            }
            offset += x.new_range().len() as isize - r.len() as isize;
            it.next();
        }
        let i = old
            .start
            .checked_add_signed(offset)
            .ok_or(json!("offset overflow"))?;
        if c.get(i..i + old.len()) != Some(&a[old.clone()]) {
            return Err(json!("preimage mismatch"));
        }
        edits.push((i..i + old.len(), op.new_range()));
    }

    for (dst, src) in edits.into_iter().rev() {
        c.splice(dst, b[src].iter().copied());
    }
    Ok(c.concat())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    paths: Option<Vec<String>>,
    turns: Option<Vec<String>>,
    claims: Option<BTreeMap<String, Value>>,
}
async fn plan(
    db: &SqlitePool,
    owner: &str,
    path: &Path,
    turns: Option<&[String]>,
) -> Result<Value, Value> {
    let rows = sqlx::query("SELECT seq,turn,pre,post FROM mutations WHERE owner=? AND path=? ORDER BY seq DESC LIMIT 257")
        .bind(owner).bind(key(path)).fetch_all(db).await.map_err(|e|json!(e.to_string()))?;
    if rows.len() > 256 {
        return Err(json!("too many changes"));
    }
    let original = match tokio::fs::metadata(path).await {
        Ok(m) if m.len() <= 8 << 20 => Some(
            tokio::fs::read_to_string(path)
                .await
                .map_err(|e| json!(e.to_string()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => return Err(json!("unavailable or oversized source")),
    };
    let mut current = original.clone();
    let mut found = false;
    for row in rows {
        if turns.is_some_and(|ts| !ts.contains(&row.get(1))) {
            continue;
        }
        found = true;
        // Fetch one reversible event at a time and verify its immutable endpoints.
        let event = sqlx::query(
            "SELECT before_text,after_text FROM mutations WHERE seq=? AND owner=? AND path=?",
        )
        .bind(row.get::<i64, _>(0))
        .bind(owner)
        .bind(key(path))
        .fetch_one(db)
        .await
        .map_err(|e| json!(e.to_string()))?;
        let pre: Option<String> = event.get(0);
        let post: Option<String> = event.get(1);
        if pre.as_deref().map(hash) != row.get::<Option<String>, _>(2)
            || post.as_deref().map(hash) != row.get::<Option<String>, _>(3)
        {
            return Err(json!("ledger digest mismatch"));
        }
        current = if post == current {
            pre
        } else if let (Some(a), Some(b), Some(c)) = (pre, post, current) {
            Some(invert(&a, &b, &c)?)
        } else {
            return Err(json!("create/delete endpoint changed"));
        };
    }
    if !found {
        return Err(json!("no matching owned history"));
    }
    if current == original {
        return Ok(Value::Null);
    }
    Ok(match (original, current) {
        (Some(old), Some(new)) if !old.is_empty() => {
            json!(["replace", [path, hash(&old), old, new, 1]])
        }
        (Some(old), None) => json!(["remove", [path, hash(&old)]]),
        (None, Some(new)) => json!(["add", [path, new]]),
        _ => {
            return Err(json!(
                "empty replacement preimage requires manual inversion"
            ));
        }
    })
}

pub(crate) struct WorkspaceHandler;
impl CoreToolRuntime for WorkspaceHandler {}
impl ToolExecutor<ToolInvocation> for WorkspaceHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("workspace_ledger")
    }
    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool{
            name:"workspace_ledger".into(),
            description:"Advisory session claims or dry-run inverse plans for owned paths and optional turn IDs. Never writes source; use revert_owned_changes for authorized guarded publication.".into(),
            strict:false,defer_loading:None,output_schema:None,
            parameters:JsonSchema::object(BTreeMap::from([
                ("paths".into(),JsonSchema::array(JsonSchema::string(None),None)),
                ("turns".into(),JsonSchema::array(JsonSchema::string(None),None)),
                ("claims".into(),JsonSchema::object(BTreeMap::new(),None,Some(true.into()))),
            ]),None,Some(false.into())),
        })
    }
    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let fail = FunctionCallError::RespondToModel;
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(fail("expected ledger arguments".into()));
            };
            let args: Request = parse_arguments(arguments)?;
            let turn = &invocation.step_context.turn;
            let env = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| fail("missing environment".into()))?;
            if env.environment_id != "local"
                || !turn
                    .file_system_sandbox_policy()
                    .has_full_disk_read_access()
                || !turn
                    .file_system_sandbox_policy()
                    .has_full_disk_write_access()
                || codex_sandboxing::retrieval_fixture().is_some()
                || turn.session_source.is_non_root_agent()
            {
                return Err(fail(
                    "workspace plans require an unrestricted local root".into(),
                ));
            }
            let resolve = |name: &str| {
                env.cwd()
                    .join(name)
                    .map_err(|e| fail(e.to_string()))?
                    .to_abs_path()
                    .map(|p| p.as_path().to_path_buf())
                    .map_err(|e| fail(e.to_string()))
            };
            let owner = invocation.session.thread_id.to_string();
            let sql = |e: sqlx::Error| fail(format!("workspace ledger: {e}"));
            let db = open(turn.config.codex_home.as_path()).await.map_err(sql)?;
            let mut value = json!({"conflicts":[],"plan":{}});
            if let Some(claims) = args.claims {
                if claims.len() > 64 || arguments.len() > 32768 {
                    return Err(fail("claim budget exceeded".into()));
                }
                sqlx::query("DELETE FROM claims WHERE stamp<unixepoch()-180")
                    .execute(&db)
                    .await
                    .map_err(sql)?;
                for (path, stage) in claims {
                    let p = key(&resolve(&path)?);
                    let others = activity(&db, &p, &owner).await.map_err(sql)?;
                    if !others.is_empty() {
                        value["workspace_activity"][&path] = json!(others)
                    }
                    sqlx::query("INSERT OR REPLACE INTO claims VALUES(?,?,?,unixepoch())")
                        .bind(p)
                        .bind(&owner)
                        .bind(stage.to_string())
                        .execute(&db)
                        .await
                        .map_err(sql)?;
                }
            } else {
                let paths = match args.paths {
                    Some(paths) => paths,
                    None => {
                        let cwd = resolve(".")?;
                        let root = codex_git_utils::get_git_repo_root(&cwd).unwrap_or(cwd);
                        let root = PathBuf::from(key(&root));
                        sqlx::query_as::<_, (String, String)>(
                            "SELECT DISTINCT path,turn FROM mutations WHERE owner=?",
                        )
                        .bind(&owner)
                        .fetch_all(&db)
                        .await
                        .map_err(sql)?
                        .into_iter()
                        .filter(|(p, t)| {
                            Path::new(p).starts_with(&root)
                                && args.turns.as_ref().is_none_or(|turns| turns.contains(t))
                        })
                        .map(|(p, _)| {
                            p.strip_prefix(r"\\?\")
                                .filter(|s| s.as_bytes().get(1) == Some(&b':'))
                                .unwrap_or(&p)
                                .to_owned()
                        })
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect()
                    }
                };
                if paths.len() > 64 || paths.is_empty() {
                    return Err(fail("select 1-64 owned paths".into()));
                }
                let mut edits = BTreeMap::<String, Vec<Value>>::new();
                let mut conflicts = Vec::new();
                let mut visited = std::collections::BTreeSet::new();
                let mut budget = 0;
                for path in paths {
                    let absolute = resolve(&path)?;
                    if !visited.insert(key(&absolute)) {
                        return Err(fail("duplicate workspace endpoint".into()));
                    }
                    let inverse = plan(&db, &owner, &absolute, args.turns.as_deref()).await;
                    budget += match &inverse {
                        Ok(v) | Err(v) => v.to_string().len(),
                    };
                    if budget > 4 << 20 {
                        return Err(fail(
                            "inverse plan over 4 MiB; narrow paths or turns".into(),
                        ));
                    }
                    match inverse {
                        Ok(row) if !row.is_null() => edits
                            .entry(row[0].as_str().unwrap().to_owned())
                            .or_default()
                            .push(row[1].clone()),
                        Ok(_) => {}
                        Err(reason) => conflicts.push(json!({"path":path,"reason":reason})),
                    }
                }
                if !conflicts.is_empty() {
                    edits.clear()
                }
                value = json!({"conflicts":conflicts,"plan":edits});
            }
            let result = JsonToolOutput::new(value);
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}
