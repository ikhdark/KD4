//! Owns which files of this session changed between its turns, by whoever it was.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::SystemTime;

use codex_protocol::models::ResponseItem;
use serde::Serialize;
use serde_json::json;

use super::ledger::Content;
use super::ledger::Edit;
use super::ledger::before_own_edits;
use super::ledger::edits_after;
use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const NOTICE_ID: &str = "changed_while_away";
const LIMIT: Duration = Duration::from_secs(2);
/// A large record can take longer the first time it is read.
const MAX_LOOKUPS: u8 = 2;
const MAX_FILES: usize = 256;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ROWS: usize = 12;

const NOTE: &str = "These files no longer are what this session left at the end of its last turn. Your earlier reads and edits of them are out of date: read them again before you rely on them, and keep the changes of others.";

/// What changed the file since.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum By {
    AnotherSession,
    /// A command, an editor or Git.
    NotRecorded,
}

/// What the session knew when it was last active.
#[derive(Default)]
struct LastActive(Mutex<Known>);

#[derive(Default)]
struct Known {
    /// When the session last made a request.
    at: Option<SystemTime>,
    turn: String,
    /// The lookups that this turn may still make.
    lookups: u8,
    /// The content for which a notice was already given.
    told: BTreeMap<String, Content>,
}

/// A file that this session edited, by the newest recorded edit of it.
struct Left {
    path: PathBuf,
    own: Content,
    /// The newest edit is by another session.
    is_foreign: bool,
}

/// Called before each request. Only the first one of a turn can find something.
pub(crate) async fn notice(session: &Session, turn: &TurnContext) -> Option<ResponseItem> {
    let active = session.session_extension_data().get_or_init(LastActive::default);
    let (last_active, already_told) = {
        let mut known = active.0.lock().unwrap_or_else(PoisonError::into_inner);
        let is_first = known.turn != turn.sub_id;
        if is_first {
            known.turn.clone_from(&turn.sub_id);
            known.lookups = MAX_LOOKUPS;
        }
        // Later in the turn this session itself can have written the file since.
        let last_active = known.at.replace(SystemTime::now()).filter(|_| is_first);
        if known.lookups == 0 {
            return None;
        }
        known.lookups -= 1;
        (last_active, known.told.clone())
    };
    let home = turn.config.codex_home.to_path_buf();
    let thread = session.thread_id().to_string();
    let find = async {
        let position = before_own_edits(&home, &thread).await?;
        // An unreadable record names no file here; runs that depend on it say so themselves.
        let edits = edits_after(&home, position).await.unwrap_or_default();
        tokio::task::spawn_blocking(move || changed(edits, &thread, last_active, &already_told)).await.ok()
    };
    let found = tokio::time::timeout(LIMIT, find).await.ok()?;
    let (rows, told) = {
        let mut known = active.0.lock().unwrap_or_else(PoisonError::into_inner);
        known.lookups = 0;
        let (rows, told) = found?;
        known.told.extend(told.clone());
        (rows, told)
    };
    if told.is_empty() {
        return None;
    }
    let total = rows.len();
    let shown = rows.into_iter().take(MAX_ROWS)
        .map(|(path, state, by)| json!({"path": path, "state": state, "by": by})).collect::<Vec<_>>();
    let value = json!({"files": shown, "omitted": total.saturating_sub(MAX_ROWS), "note": NOTE});
    Some(AdditionalContextUserFragment::runtime_notice(NOTICE_ID, &value.to_string()))
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Changed,
    Deleted,
    /// The session had removed it.
    Recreated,
}

fn changed(
    edits: Vec<Edit>, thread: &str, last_active: Option<SystemTime>, already_told: &BTreeMap<String, Content>,
) -> (Vec<(PathBuf, State, By)>, BTreeMap<String, Content>) {
    let mut files = BTreeMap::<String, Left>::new();
    for edit in edits {
        if edit.is_by(thread) {
            files.insert(edit.key, Left { path: edit.path, own: edit.after, is_foreign: false });
        } else if let Some(file) = files.get_mut(&edit.key) {
            file.is_foreign = true;
        }
    }
    let (mut rows, mut told) = (Vec::new(), BTreeMap::new());
    for (key, Left { path, own, is_foreign }) in files.into_iter().take(MAX_FILES) {
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => continue,
        };
        // A command that this session ran can also have formatted or deleted the file after its last patch.
        // Only a later write came from somewhere else. Nobody knows when a deletion was, nor what was
        // later after a restart.
        let is_later = last_active.zip(metadata.as_ref().and_then(|file| file.modified().ok()))
            .is_some_and(|(active, modified)| modified > active);
        if !is_foreign && !is_later || metadata.as_ref().is_some_and(|file| file.len() > MAX_FILE_BYTES) {
            continue;
        }
        let content = match &metadata {
            Some(_) => match std::fs::read(&path) {
                Ok(bytes) => Some(crate::tool_history::sha256(&bytes)),
                Err(_) => continue,
            },
            None => None,
        };
        if content == own || already_told.get(&key) == Some(&content) {
            continue;
        }
        let state = match (&content, &own) {
            (None, _) => State::Deleted,
            (_, None) => State::Recreated,
            _ => State::Changed,
        };
        rows.push((path, state, if is_foreign { By::AnotherSession } else { By::NotRecorded }));
        told.insert(key, content);
    }
    (rows, told)
}
