//! Journal entries only nominate already fingerprinted local inputs for reobservation.
//! They do not prove which revision a compiler consumed, nor authorize any read.
use crate::session::session::Session;
use crate::session::turn_context::{TurnContext, TurnEnvironment};
use crate::validation_task;
use codex_exec_server::{ExecutorFileSystem, FileSystemSandboxContext};
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::TryStreamExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Fingerprints = BTreeMap<PathBuf, String>;

struct Observation {
    since: i64,
    // Receipt-bound Node inputs use a composite identity, not the byte hash.
    raw: Option<Fingerprints>,
}

#[derive(Default)]
struct Pending(Mutex<BTreeMap<String, Observation>>);

pub(crate) fn remember(
    turn: &TurnContext, call: &str, since: SystemTime, raw: Option<Fingerprints>,
) {
    if !permitted(turn) { return; }
    let Ok(elapsed) = since.duration_since(UNIX_EPOCH) else { return; };
    let pending = turn.extension_data.get_or_init(Pending::default);
    pending.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(call.to_owned(), Observation { since: elapsed.as_secs() as i64, raw });
}

fn permitted(turn: &TurnContext) -> bool {
    turn.file_system_sandbox_policy().has_full_disk_read_access()
        && codex_sandboxing::retrieval_fixture().is_none()
}

struct Snapshot {
    call: String,
    owner: String,
    since: i64,
    inputs: Arc<Fingerprints>,
}

// A watcher can finish after the launch turn's last history capture.
#[derive(Default)]
struct Completed(Mutex<Vec<Snapshot>>);

pub(crate) fn schedule(
    turn: &TurnContext, session: &Session, call: &str, environment: &TurnEnvironment,
) {
    let Some(pending) = turn.extension_data.get::<Pending>() else { return; };
    if environment.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID || !permitted(turn) {
        return;
    }
    // The direct handoff and the later durable End share one admission.
    let Some(observation) = pending.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(call) else { return; };
    let owner = validation_task::reservation_owner(session, turn, call);
    let Some(inputs) = turn.full_suite_budget.observed_compilation_inputs(&owner) else { return; };
    let completed = session.session_extension_data().get_or_init(Completed::default);
    completed.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(Snapshot {
            call: call.to_owned(),
            owner: environment.owner_id(),
            since: observation.since,
            inputs: observation.raw.map(Arc::new).unwrap_or(inputs),
        });
}

#[derive(Default)]
pub(crate) struct Report {
    pub(crate) changes: Vec<Value>,
    pub(crate) incomplete: bool,
}

pub(crate) async fn reconcile(
    session: &Session, turn: &TurnContext, environment: Option<&TurnEnvironment>,
) -> Report {
    let mut report = Report::default();
    let Some(completed) = session.session_extension_data().get::<Completed>() else { return report; };
    let mut snapshots = std::mem::take(&mut *completed.0.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner));
    let Some(env) = environment else { return report; };
    if snapshots.is_empty() || !permitted(turn) || env.environment_id != codex_exec_server::LOCAL_ENVIRONMENT_ID {
        return report;
    }
    let owner = env.owner_id();
    snapshots.retain(|s| s.owner == owner);
    let Some(since) = snapshots.iter().map(|s| s.since).min() else { return report; };
    let fs = env.environment.get_filesystem();
    if !fs.uses_host_native_paths() { return report; }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let sweep = async {
        let db = super::reader(turn.config.codex_home.as_path()).await?;
        // Read a single SQLite snapshot backwards until before admission.
        // Other projects and repeated edits cannot evict rows from a fixed tail.
        let mut rows = sqlx::query_as::<_, (String, Option<String>, i64)>(
            "SELECT path,pre,stamp FROM mutations ORDER BY seq DESC",
        ).fetch(&db);
        let mut candidates = BTreeMap::<String, BTreeMap<String, i64>>::new();
        while let Some((path, pre, stamp)) = rows.try_next().await.ok()? {
            if stamp < since { break; }
            candidates.entry(pre.unwrap_or_else(|| "missing".into())).or_default()
                .entry(path).or_insert(stamp);
        }
        drop(rows);
        if candidates.is_empty() { return Some(()); }
        let affected = tokio::task::spawn_blocking(move || {
            affected_inputs(snapshots, candidates, deadline)
        }).await.ok()??;
        let mut remaining = 16 * 1024 * 1024u64;
        for (index, (path, origins)) in affected.into_iter().enumerate() {
            if index >= 256 {
                report.incomplete = true;
                break;
            }
            let Some(digest) = observe(fs.as_ref(), &path, &mut remaining).await else {
                report.incomplete = true;
                continue;
            };
            for (call, prior) in origins {
                if prior == digest { continue; }
                report.changes.push(serde_json::json!({
                    "compilation_call":call, "path":path,
                    "previous_sha256":(prior != "missing").then_some(&prior),
                    "observed_sha256":(digest != "missing").then_some(&digest),
                    "previously_missing":prior == "missing", "missing":digest == "missing",
                }));
            }
        }
        Some(())
    };
    if tokio::time::timeout_at(deadline, sweep).await.ok().flatten().is_none() {
        report.incomplete = true;
    }
    report
}

type Affected = BTreeMap<PathBuf, Vec<(String, String)>>;

fn affected_inputs(
    snapshots: Vec<Snapshot>,
    candidates: BTreeMap<String, BTreeMap<String, i64>>,
    deadline: tokio::time::Instant,
) -> Option<Affected> {
    let mut affected = Affected::new();
    let mut keys = BTreeMap::new();
    let additions = candidates.get("missing").into_iter().flat_map(|paths| paths.keys())
        .filter_map(|p| p.rsplit('\\').next()).collect::<std::collections::BTreeSet<_>>();
    for snapshot in snapshots {
        for (path, hash) in snapshot.inputs.iter() {
            if tokio::time::Instant::now() >= deadline { return None; }
            let Some(paths) = candidates.get(hash) else { continue; };
            if !path.is_absolute() { continue; }
            // A missing leaf has no canonical alias of its own. Avoid probing
            // every missing Rust module on an unrelated add.
            if hash == "missing" && !path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy().to_lowercase();
                additions.contains(name.as_str())
            }) { continue; }
            let key = keys.entry(path.clone()).or_insert_with(|| super::key(path));
            if paths.get(key).is_some_and(|stamp| *stamp >= snapshot.since) {
                affected.entry(path.clone()).or_default().push((snapshot.call.clone(), hash.clone()));
            }
        }
    }
    Some(affected)
}

// Reuse the executor's capture guard, complete-read and named revision checks.
// A contested or replaced file is unknown, never inferred to have been deleted.
async fn observe(fs: &dyn ExecutorFileSystem, path: &std::path::Path, remaining: &mut u64) -> Option<String> {
    let absolute = AbsolutePathBuf::try_from(path.to_path_buf()).ok()?;
    let uri = PathUri::from_abs_path(&absolute);
    let sandbox = FileSystemSandboxContext::default();
    let metadata = match fs.get_metadata(&uri, Some(&sandbox)).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some("missing".into()),
        Err(_) => return None,
    };
    if !metadata.is_file || metadata.size > (*remaining).min(8 * 1024 * 1024) { return None; }
    *remaining -= metadata.size;
    let limit = usize::try_from(metadata.size).ok()?;
    let bytes = fs.read_file_bounded(&uri, limit, Some(&sandbox)).await.ok()??;
    if bytes.len() != limit { return None; }
    tokio::task::spawn_blocking(move || crate::tool_history::sha256(&bytes)).await.ok()
}
