//! Owns what others changed last in this checkout, and whether they have stopped changing it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use codex_protocol::ThreadId;
use codex_verification::changes::eligible_build_input;
use serde_json::Value;
use serde_json::json;

use super::ledger::IN_PROGRESS;
use super::ledger::Recent;
use super::ledger::STAMP_STEP;
use super::ledger::key;
use super::ledger::recent;
use crate::git_workspace::nearest_git_marker;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// How long others must not have edited, to count as done for now. In 19 recorded builds that had stopped
/// at an unfinished change, 18 waits for this ended within 5 minutes, and another edit of the same project
/// soon followed in 8 cases. After 60 seconds it did in 12.
const QUIET: Duration = Duration::from_secs(90);
const MAX_TITLE_CHARS: usize = 100;
const TITLE_LIMIT: Duration = Duration::from_millis(250);
const MAX_LISTED_PATHS: usize = 5;
/// Another session can hold the record for a moment.
const RETRY_DELAY: Duration = Duration::from_millis(500);

const SEVERAL_CHECKOUTS: &str = "checkout_edits paths must belong to one Git checkout; wait for each checkout separately";

codex_protocol::wire_status!(EditStatus {
    Settled => "settled",
    Active => "active",
    Unknown => "unknown",
});

/// A checkout, as the record of edits knows it and the session that asks.
pub(crate) struct Checkout {
    home: PathBuf,
    root: PathBuf,
    thread: String,
    /// The thread that the user works with. It is the same one, unless an agent asks.
    main_thread: String,
}

/// What others did in a checkout.
pub(crate) struct Look {
    /// Their newest edit of each file, newest first.
    edits: Vec<Recent>,
    /// How much longer nobody may edit for it to settle.
    left: Duration,
}

impl Look {
    pub(crate) fn status(&self) -> EditStatus {
        if self.left.is_zero() { EditStatus::Settled } else { EditStatus::Active }
    }
}

impl Checkout {
    pub(crate) async fn of(session: &Session, turn: &TurnContext, folder: &Path) -> Option<Self> {
        Some(Self {
            home: turn.config.codex_home.as_path().to_owned(),
            root: session.services.git_workspace.resolve_workspace_root(folder).await.ok()??,
            thread: session.thread_id().to_string(),
            main_thread: crate::session::candidate::root_thread(session).await,
        })
    }

    /// The one checkout that holds all the paths, or what is wrong with them.
    pub(crate) async fn with(
        session: &Session, turn: &TurnContext, paths: &[PathBuf],
    ) -> Result<Option<Self>, String> {
        let mut found: Option<Self> = None;
        for path in paths {
            let mut existing = path.as_path();
            while !tokio::fs::try_exists(existing).await.unwrap_or(false) {
                let Some(parent) = existing.parent() else { return Ok(None) };
                existing = parent;
            }
            let Some(checkout) = Self::of(session, turn, existing).await else { return Ok(None) };
            if found.as_ref().is_some_and(|found| found.root != checkout.root) {
                return Err(SEVERAL_CHECKOUTS.into());
            }
            found = Some(checkout);
        }
        Ok(found)
    }

    /// A session answers for its agents. To an agent, the edits of the rest of its team are those of others.
    pub(super) fn is_own(&self, edit: &Recent) -> bool {
        edit.owner == self.thread || self.thread == self.main_thread && edit.session == self.thread
    }

    fn is_by_team(&self, edit: &Recent) -> bool {
        edit.session == self.main_thread || edit.owner == self.main_thread
    }

    /// Who made the edit, as the user or the team can recognize it.
    pub(super) async fn author(&self, session: &Session, edit: &Recent) -> Value {
        if self.is_by_team(edit) {
            json!({"agent": edit.owner, "of_this_session": true})
        } else {
            label(session, &edit.session).await
        }
    }

    pub(super) fn relative<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.root).unwrap_or(path)
    }

    /// The edits in this checkout since then, by anybody, newest first.
    pub(super) async fn edits(&self, since: SystemTime) -> Option<Vec<Recent>> {
        let edits = recent(&self.home, since).await?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let root_key = key(&root);
            let mut checkouts = HashMap::<PathBuf, bool>::new();
            edits.into_iter().filter(|edit| {
                let Some(folder) = edit.path.parent() else { return false };
                // A linked worktree can lie inside the checkout and is a checkout of its own.
                Path::new(&edit.key).starts_with(&root_key) && *checkouts.entry(folder.to_owned()).or_insert_with(|| {
                    nearest_git_marker(folder, |_| {}).ok().flatten()
                        .is_some_and(|(nearest, _)| key(nearest) == root_key)
                })
            }).collect()
        }).await.ok()
    }

    /// The build inputs that others changed below the paths, and whether they have stopped. `None` if
    /// the record cannot be read.
    pub(crate) async fn look(&self, paths: &[PathBuf]) -> Option<Look> {
        let now = SystemTime::now();
        let folders = paths.iter().map(|path| key(path)).collect::<Vec<_>>();
        let root = key(&self.root);
        let mut edits = self.edits(now.checked_sub(IN_PROGRESS)?).await?;
        let mut seen = BTreeSet::new();
        // An own edit of the same file does not end the work of the others on it.
        edits.retain(|edit| {
            !self.is_own(edit)
                && Path::new(&edit.key).strip_prefix(&root).is_ok_and(eligible_build_input)
                && (folders.is_empty() || folders.iter().any(|folder| Path::new(&edit.key).starts_with(folder)))
                && seen.insert(edit.key.clone())
        });
        let left = edits.first().map_or(Duration::ZERO, |newest| {
            (newest.at + STAMP_STEP + QUIET).duration_since(now).unwrap_or_default()
        });
        Some(Look { edits, left })
    }

    /// Returns when nobody else has changed a build input below the paths for a while.
    pub(crate) async fn settled(&self, paths: &[PathBuf]) -> Option<Look> {
        let mut retried = false;
        loop {
            match self.look(paths).await {
                // Nothing can settle earlier. An edit made until then starts the time again.
                Some(look) if !look.left.is_zero() => {
                    retried = false;
                    tokio::time::sleep(look.left).await;
                }
                None if !retried => {
                    retried = true;
                    tokio::time::sleep(RETRY_DELAY).await;
                }
                found => return found,
            }
        }
    }

    /// One row for each other author, the one with the newest edit first.
    pub(crate) async fn describe(&self, session: &Session, look: &Look) -> Vec<Value> {
        let author = |edit: &Recent| if self.is_by_team(edit) { edit.owner.clone() } else { edit.session.clone() };
        let mut authors = Vec::<(String, Vec<&Recent>)>::new();
        for edit in &look.edits {
            let id = author(edit);
            match authors.iter_mut().find(|(known, _)| *known == id) {
                Some((_, edits)) => edits.push(edit),
                None => authors.push((id, vec![edit])),
            }
        }
        let mut rows = Vec::new();
        for (_, edits) in authors {
            let paths = edits.iter().take(MAX_LISTED_PATHS).map(|edit| self.relative(&edit.path)).collect::<Vec<_>>();
            rows.push(json!({
                "by": self.author(session, edits[0]).await,
                "last_edit_seconds_ago": seconds_since(edits[0].at),
                "files": edits.len(),
                "newest": paths,
            }));
        }
        rows
    }
}

pub(super) fn seconds_since(at: SystemTime) -> u64 {
    SystemTime::now().duration_since(at).unwrap_or_default().as_secs()
}

/// A session as its user can recognize it.
pub(crate) async fn label(session: &Session, thread: &str) -> Value {
    let title = async {
        let db = session.services.state_db.as_ref()?;
        let metadata = db.get_thread(ThreadId::from_string(thread).ok()?).await.ok()??;
        Some(metadata.thread_name()?.chars().take(MAX_TITLE_CHARS).collect::<String>())
    };
    let mut fields = BTreeMap::from([("thread_id", thread.to_owned())]);
    // The ID alone still tells sessions apart.
    if let Ok(Some(title)) = tokio::time::timeout(TITLE_LIMIT, title).await {
        fields.insert("title", title);
    }
    json!(fields)
}
