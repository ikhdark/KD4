//! Decides whether a change would leave new tests in the user's project. Patches and commands both ask here.

use std::path::Path;

use codex_shell_command::launch::TestMarkers;
use codex_shell_command::launch::TestSourceWrite;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

use crate::project_file::belongs_to_project;
use crate::project_file::repository_place;

const MAX_COMMITTED_BYTES: usize = 8 * 1024 * 1024;

pub(crate) const TEST_CREATION_REFUSAL: &str = "This would save new tests in the project, and the user wants no tests to maintain. Run the changed code on a real case with a throwaway program in an ignored folder instead. Changing, deleting or restoring existing tests is fine, and so is moving them within one patch.";

/// One file with its whole text before and after a change; `None` where it does not exist.
pub struct SourceChange<'a> {
    pub path: PathUri,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
}

/// Why a change may not be saved. It counts over all `changes`, so that tests can move between files.
pub async fn test_creation_refusal(
    workspace: &PathUri,
    changes: &[SourceChange<'_>],
) -> Option<&'static str> {
    let markers = |path: &PathUri, text: Option<&str>| {
        text.map(|text| TestMarkers::in_source(path.as_str(), text)).unwrap_or_default()
    };
    let counted = changes
        .iter()
        .map(|change| (&change.path, markers(&change.path, change.before), markers(&change.path, change.after)))
        .filter(|(_, before, after)| before != after)
        .collect::<Vec<_>>();
    // Without a file that gains tests there is nothing to ask Git about.
    if !counted.iter().any(|(_, before, after)| after.add_tests_to(*before)) {
        return None;
    }
    let mut kept = Vec::new();
    for (path, file_before, file_after) in counted {
        if belongs_to_project(workspace, path).await {
            kept.push((path, file_before, file_after));
        }
    }
    let gains_tests = |kept: &[(&PathUri, TestMarkers, TestMarkers)]| {
        let (mut before, mut after) = (TestMarkers::default(), TestMarkers::default());
        for (_, file_before, file_after) in kept {
            before += *file_before;
            after += *file_after;
        }
        after.add_tests_to(before)
    };
    if !gains_tests(&kept) {
        return None;
    }
    // A file may get back what the last commit holds.
    for (path, before, after) in &mut kept {
        if after.add_tests_to(*before)
            && let Some(committed) = committed_markers(path).await
            && committed.add_tests_to(*before)
        {
            *before = committed;
        }
    }
    gains_tests(&kept).then_some(TEST_CREATION_REFUSAL)
}

async fn committed_markers(path: &PathUri) -> Option<TestMarkers> {
    let (root, relative) = repository_place(&path.to_abs_path().ok()?)?;
    codex_git_utils::read_historical_file(root, relative, "HEAD".to_owned(), MAX_COMMITTED_BYTES)
        .await
        .ok()
        .map(|file| TestMarkers::in_source(path.as_str(), &file.contents))
}

/// The same decision for the test source that a command writes, resolved from its folder `cwd`.
pub(crate) async fn command_creates_tests(
    writes: &[TestSourceWrite],
    cwd: &Path,
    workspace: &Path,
) -> bool {
    let mut files = Vec::new();
    for write in writes {
        let path = AbsolutePathBuf::resolve_path_against_base(&write.path, cwd);
        let before = tokio::fs::read_to_string(&path).await.ok();
        let after = match &before {
            Some(before) if write.appends => format!("{before}\n{}", write.source),
            _ => write.source.clone(),
        };
        files.push((PathUri::from_abs_path(&path), before, after));
    }
    let changes = files
        .iter()
        .map(|(path, before, after)| SourceChange {
            path: path.clone(),
            before: before.as_deref(),
            after: Some(after),
        })
        .collect::<Vec<_>>();
    let workspace = PathUri::from_abs_path(&AbsolutePathBuf::resolve_path_against_base(workspace, cwd));
    test_creation_refusal(&workspace, &changes).await.is_some()
}