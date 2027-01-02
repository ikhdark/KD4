//! Names the recent turns of other sessions that changed a file which this turn just edited.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_protocol::ThreadId;
use codex_state::StateRuntime;
use codex_state::TurnHistoryHit;
use codex_state::TurnHistoryQuery;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

use super::Project;
use super::REFRESH_LIMIT;
use super::excerpt;
use super::project;
use super::time;

const EARLIER_EDITS: &str = concat!(
    "Earlier turns of this project changed files that you just edited. Keep what those changes were for. ",
    "project_history({thread, turn}) gives one in full:",
);
const RECENT: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_FILES: usize = 8;
const MAX_TURNS: usize = 3;
/// Own turns can rank before the first one of another session.
const ROWS_PER_FILE: usize = 6;
const ASKED_BYTES: usize = 160;

#[derive(Default)]
struct EarlierEdits(Mutex<State>);

#[derive(Default)]
struct State {
    /// Files of this session that were looked up. Each is looked up once.
    asked: BTreeSet<PathBuf>,
    /// Turns that a notice already named.
    told: BTreeSet<String>,
    is_looking: bool,
    found: Option<String>,
}

/// Called before each request. The lookup runs beside the work, and a later request carries the result.
pub(crate) async fn notice(session: &Session, turn: &TurnContext, tracker: &SharedTurnDiffTracker) -> Option<String> {
    if turn.session_source.is_non_root_agent() {
        return None;
    }
    let edited = tracker.lock().await.patched_paths();
    let earlier = session.services.session_extension_data.get_or_init(EarlierEdits::default);
    let (files, found) = {
        let mut state = earlier.0.lock().unwrap_or_else(PoisonError::into_inner);
        let found = state.found.take();
        let files = if state.is_looking {
            Vec::new()
        } else {
            edited.into_iter().filter(|path| !state.asked.contains(path)).take(MAX_FILES).collect()
        };
        (files, found)
    };
    if !files.is_empty()
        && let Some(db) = session.state_db()
    {
        {
            let mut state = earlier.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.asked.extend(files.iter().cloned());
            state.is_looking = true;
        }
        let (own, cwd) = (session.thread_id, turn.config.cwd.to_path_buf());
        tokio::spawn(async move {
            let turns = look_up(&db, own, &cwd, &files).await
                .inspect_err(|error| tracing::debug!(%error, "earlier edits were not looked up"))
                .unwrap_or_default();
            let mut state = earlier.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.is_looking = false;
            let rows = turns.into_iter()
                .filter(|(hit, _)| state.told.insert(hit.turn.turn_id.clone()))
                .take(MAX_TURNS)
                .map(|(hit, files)| row(&hit, &files))
                .collect::<Vec<_>>();
            if !rows.is_empty() {
                state.found = Some(format!("{EARLIER_EDITS}\n{}", rows.join("\n")));
            }
        });
    }
    found
}

/// The turns of other sessions, newest first, each with the looked-up files that it changed.
async fn look_up(
    db: &Arc<StateRuntime>, own: ThreadId, cwd: &Path, files: &[PathBuf],
) -> anyhow::Result<Vec<(TurnHistoryHit, Vec<String>)>> {
    let Project { scope, checkout, .. } = project(cwd).await;
    codex_rollout::refresh_turn_history(db, &scope, REFRESH_LIMIT).await?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut turns = BTreeMap::<String, (TurnHistoryHit, Vec<String>)>::new();
    for file in files {
        // Another checkout of the project has the file under the same name. Git and the tracker can
        // spell the same folder with and without the verbatim prefix.
        let Ok(name) = dunce::simplified(file).strip_prefix(dunce::simplified(&checkout)) else { continue };
        let name = name.to_string_lossy().replace('\\', "/");
        let query = TurnHistoryQuery {
            files: vec![name.clone()],
            since_ms: Some(now - RECENT.as_millis() as i64),
            limit: ROWS_PER_FILE,
            ..TurnHistoryQuery::default()
        };
        let found = db.search_turn_history(&scope, &query, now).await?;
        let other = found.hits.into_iter().map(|(hit, _)| hit).find(|hit| {
            hit.thread_id != own && hit.parent_thread_id.as_deref() != Some(own.to_string().as_str())
        });
        if let Some(hit) = other {
            turns.entry(hit.turn.turn_id.clone()).or_insert_with(|| (hit, Vec::new())).1.push(name);
        }
    }
    let mut turns = turns.into_values().collect::<Vec<_>>();
    turns.sort_by_key(|(hit, _)| std::cmp::Reverse(hit.turn.ended_at_ms));
    Ok(turns)
}

fn row(hit: &TurnHistoryHit, files: &[String]) -> String {
    serde_json::json!({
        "files": files,
        "ended": time(hit.turn.ended_at_ms),
        "asked": excerpt::start(&hit.turn.request, ASKED_BYTES),
        "thread": hit.thread_id.to_string(),
        "turn": hit.turn.turn_id,
    }).to_string()
}