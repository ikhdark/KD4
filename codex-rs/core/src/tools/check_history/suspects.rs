//! Owns which files changed between the last pass of a check and a failure of it, and who changed them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::SystemTime;

use codex_git_utils::FileChange;
use codex_git_utils::Snapshots;
use codex_git_utils::Tree;

use super::Run;
use super::passes::Pass;
use crate::session::session::Session;
use crate::tools::handlers::workspace::Edit;
use crate::tools::handlers::workspace::edits_after;
use crate::tools::handlers::workspace::key;

/// Who made the newest recorded edit of a file.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Author {
    /// This session or one of its agents.
    Own,
    Other,
    /// A command, an editor or Git changed it.
    Unrecorded,
}

/// What the output of the failed run says about a changed file.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Role {
    /// An error is in it.
    Named,
    /// Only other lines mention it, such as the note that tells where a function is defined.
    Mentioned,
    Silent,
}

pub(crate) struct Suspect {
    /// With `/` and relative to the checkout.
    pub(crate) path: String,
    pub(crate) change: FileChange,
    pub(crate) author: Author,
    pub(crate) role: Role,
    /// The recorded edits since the pass, oldest first.
    edits: Vec<(bool, Option<String>, Option<String>)>,
}

impl Suspect {
    /// Whether this session changed it at all since the pass, whoever was last.
    pub(crate) fn has_own_edit(&self) -> bool {
        self.edits.iter().any(|(own, ..)| *own)
    }

    /// The hashes before the first and after the last edit, if this session made all of them.
    pub(crate) fn own_endpoints(&self) -> Option<(Option<&str>, Option<&str>)> {
        let (first, last) = self.edits.first().zip(self.edits.last())?;
        // Where the next edit found other content, somebody changed it without a record.
        let is_unbroken = self.edits.windows(2).all(|pair| pair[0].2 == pair[1].1);
        (is_unbroken && self.edits.iter().all(|(own, ..)| *own)).then_some((first.1.as_deref(), last.2.as_deref()))
    }
}

/// The change from files with which a check passed to files with which it failed.
pub(crate) struct Suspects {
    pub(crate) snapshots: Snapshots,
    pub(crate) passed: Tree,
    pub(crate) failed: Tree,
    pub(crate) passed_at: SystemTime,
    /// Whether this session saw it pass.
    pub(crate) passed_here: bool,
    /// Files written while one of the two runs read them or right after, so their content then is unknown.
    pub(crate) unsettled: Vec<String>,
    /// Those that the output says most about come first.
    pub(crate) files: Vec<Suspect>,
    /// Files that an error names and that did not change.
    pub(crate) named_unchanged: Vec<String>,
}

impl Suspects {
    pub(crate) fn by(&self, author: Author) -> impl Iterator<Item = &Suspect> {
        self.files.iter().filter(move |file| file.author == author)
    }

    pub(super) async fn find(session: &Session, failed: &Run, pass: Pass) -> Option<Self> {
        let moment = failed.moment().await?;
        let mut unsettled = failed.unsettled(&moment).await;
        unsettled.extend(pass.unsettled.iter().cloned());
        let thread = session.thread_id().to_string();
        // Without the record nobody can tell own changes from those of others, so nothing is said.
        let edits = edits_after(&session.codex_home().await, pass.position).await?;
        let named = failed.failure.iter().flat_map(|failure| &failure.problems)
            .filter_map(|problem| problem.path.clone()).collect::<Vec<_>>();
        let (root, mentioned) = (failed.launch.root.clone(), failed.mentioned.clone());
        let passed_here = pass.thread == thread;
        tokio::task::spawn_blocking(move || {
            let mut changes = moment.snapshots.changes(&pass.tree, &moment.tree)
                .inspect_err(|error| tracing::warn!(%error, "no comparison with the last pass"))
                .ok()?.into_iter().collect::<BTreeMap<_, _>>();
            for path in &unsettled {
                changes.entry(path.clone()).or_insert(FileChange::Changed);
            }
            let (named, named_unchanged) = match_named(&root, &named, &changes);
            let (mentioned, _) = match_named(&root, &mentioned, &changes);
            let mut by_file = BTreeMap::<String, Vec<Edit>>::new();
            for edit in edits {
                by_file.entry(edit.key.clone()).or_default().push(edit);
            }
            let mut files = changes.into_iter().map(|(path, change)| {
                let edits = by_file.remove(&key(&root.join(&path))).unwrap_or_default();
                let author = match edits.last() {
                    Some(edit) if edit.is_by(&thread) => Author::Own,
                    Some(_) => Author::Other,
                    None => Author::Unrecorded,
                };
                let edits = edits.into_iter().map(|edit| (edit.is_by(&thread), edit.before, edit.after)).collect();
                let role = if named.contains(&path) {
                    Role::Named
                } else if mentioned.contains(&path) {
                    Role::Mentioned
                } else {
                    Role::Silent
                };
                Suspect { path, change, author, role, edits }
            }).collect::<Vec<_>>();
            files.sort_by_key(|file| file.role);
            Some(Self {
                snapshots: moment.snapshots, passed: pass.tree, failed: moment.tree, passed_at: pass.at,
                passed_here, unsettled: unsettled.into_iter().collect(), files, named_unchanged,
            })
        }).await.ok()?
    }
}

/// The words of an output that look like a path of a file, without a position after them.
pub(super) fn mentioned_paths(output: &str) -> Vec<String> {
    const MAX_PATHS: usize = 512;
    const MAX_LINE_BYTES: usize = 4096;
    let mut paths = BTreeSet::new();
    for line in output.lines().filter(|line| line.len() <= MAX_LINE_BYTES) {
        for word in line.split(|c: char| c.is_whitespace() || "\"'`()[]<>|,;".contains(c)) {
            let mut path = word.trim_end_matches(['.', ':']);
            while let Some((before, _)) = path.rsplit_once(':')
                .filter(|(_, number)| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
            {
                path = before;
            }
            let extension = path.rsplit_once('.').map(|(_, extension)| extension);
            let is_file = extension.is_some_and(|extension| {
                (1..=5).contains(&extension.len()) && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            });
            if is_file && path.contains(['/', '\\']) && paths.len() < MAX_PATHS {
                paths.insert(path.to_owned());
            }
        }
    }
    paths.into_iter().collect()
}

/// Programs print a path relative to their own folder, so its end decides.
fn match_named(
    root: &Path, named: &[String], changes: &BTreeMap<String, FileChange>,
) -> (BTreeSet<String>, Vec<String>) {
    let root = normalized(&root.to_string_lossy()) + "/";
    let (mut changed, mut unchanged) = (BTreeSet::new(), Vec::new());
    for name in named {
        let whole = normalized(name);
        let path = whole.strip_prefix(&root).unwrap_or(&whole);
        let end = format!("/{path}");
        let found = changes.keys().filter(|change| {
            let change = change.to_lowercase();
            change == path || change.ends_with(&end)
        }).cloned().collect::<Vec<_>>();
        if found.is_empty() && !unchanged.contains(name) {
            unchanged.push(name.clone());
        }
        changed.extend(found);
    }
    (changed, unchanged)
}

fn normalized(path: &str) -> String {
    let path = path.replace('\\', "/").to_lowercase();
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    path.trim_start_matches("./").trim_end_matches('/').to_owned()
}
