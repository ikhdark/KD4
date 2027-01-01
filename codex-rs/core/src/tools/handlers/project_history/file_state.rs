//! Owns whether a file that an earlier turn changed still is what that turn left.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use codex_state::TurnEdit;

/// A shorter path, such as `src/lib.rs`, can name many files.
const MIN_COMPONENTS: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    AsLeft,
    Changed,
    Deleted,
    Elsewhere,
    Unknown,
}

impl State {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::AsLeft => "as_left",
            Self::Changed => "changed",
            Self::Deleted => "deleted",
            Self::Elsewhere => "elsewhere",
            Self::Unknown => "unknown",
        }
    }
}

pub(super) struct FileState {
    /// Relative to the checkout, if the file is in it.
    pub(super) path: String,
    pub(super) state: State,
}

/// What a place holds now.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Content {
    Absent,
    Sha256(String),
    /// Locked, not permitted or no file.
    Unreadable,
}

/// Files that were already looked at, so that one is read once, however many turns changed it.
#[derive(Default)]
struct Contents(HashMap<PathBuf, Content>);

impl Contents {
    fn at(&mut self, path: &Path) -> Content {
        self.0.entry(path.to_path_buf()).or_insert_with(|| match std::fs::read(path) {
            Ok(content) => Content::Sha256(crate::tool_history::sha256(&content)),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Content::Absent,
            Err(_) => Content::Unreadable,
        }).clone()
    }
}

/// The states of each turn's files in `checkout`, which is the main checkout of the project or a worktree of it.
pub(super) async fn states(checkout: &Path, main: &Path, turns: &[Vec<TurnEdit>]) -> Vec<Vec<FileState>> {
    let (checkout, main, turns) = (checkout.to_path_buf(), main.to_path_buf(), turns.to_vec());
    let count = turns.len();
    tokio::task::spawn_blocking(move || {
        let mut contents = Contents::default();
        turns.iter().map(|edits| {
            edits.iter().map(|edit| state(&checkout, &main, edit, &mut contents)).collect()
        }).collect()
    }).await.unwrap_or_else(|_| std::iter::repeat_with(Vec::new).take(count).collect())
}

fn state(checkout: &Path, main: &Path, edit: &TurnEdit, contents: &mut Contents) -> FileState {
    let path = Path::new(&edit.path);
    let shown = |path: &Path, state| FileState { path: path.to_string_lossy().replace('\\', "/"), state };
    if let Some(own) = relative_to(path, checkout).filter(|own| worktree_place(own).is_none()) {
        return shown(&own, compare(edit, contents.at(path)));
    }
    // Work in another checkout can have been merged. The same content at the same place shows that.
    if let Some(place) = relative_to(path, main).map(|own| worktree_place(&own).unwrap_or(own)) {
        return match compare(edit, contents.at(&checkout.join(&place))) {
            State::AsLeft => shown(&place, State::AsLeft),
            State::Unknown => shown(path, State::Unknown),
            State::Changed | State::Deleted | State::Elsewhere => shown(path, State::Elsewhere),
        };
    }
    // The root of a checkout outside the project is not known, so try each folder of the path as the root.
    let components = path.components().filter(|part| matches!(part, Component::Normal(_))).collect::<Vec<_>>();
    let merged = edit.sha256.as_ref().and_then(|left| {
        let left = Content::Sha256(left.clone());
        (0..components.len().saturating_sub(MIN_COMPONENTS - 1))
            .map(|start| components[start..].iter().collect::<PathBuf>())
            .find(|place| contents.at(&checkout.join(place)) == left)
    });
    match merged {
        Some(place) => shown(&place, State::AsLeft),
        None => shown(path, State::Elsewhere),
    }
}

fn compare(edit: &TurnEdit, now: Content) -> State {
    match (now, edit.deleted, &edit.sha256) {
        (Content::Unreadable, ..) => State::Unknown,
        (Content::Absent, true, _) => State::AsLeft,
        (Content::Absent, false, _) => State::Deleted,
        (Content::Sha256(_), true, _) => State::Changed,
        (Content::Sha256(_), false, None) => State::Unknown,
        (Content::Sha256(now), false, Some(left)) if now == *left => State::AsLeft,
        (Content::Sha256(_), false, Some(_)) => State::Changed,
    }
}

/// Windows paths differ in case and can have a `\\?\` prefix.
fn relative_to(path: &Path, folder: &Path) -> Option<PathBuf> {
    let (path, folder) = (dunce::simplified(path), dunce::simplified(folder));
    let mut parts = path.components();
    for expected in folder.components() {
        if !parts.next()?.as_os_str().eq_ignore_ascii_case(expected.as_os_str()) {
            return None;
        }
    }
    Some(parts.as_path().to_path_buf())
}

/// The place in its worktree of a path such as `.claude/worktrees/name/src/lib.rs`.
fn worktree_place(own: &Path) -> Option<PathBuf> {
    let mut parts = own.components();
    let tool = parts.next()?.as_os_str().to_string_lossy().into_owned();
    let folder = parts.next()?;
    parts.next()?;
    let place = parts.as_path();
    (tool.starts_with('.') && folder.as_os_str().eq_ignore_ascii_case("worktrees") && !place.as_os_str().is_empty())
        .then(|| place.to_path_buf())
}