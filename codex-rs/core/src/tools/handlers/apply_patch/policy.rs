//! The files a patch changes.

use codex_apply_patch::ApplyPatchAction;
use codex_utils_path_uri::PathUri;

pub(in crate::tools::handlers) fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    action.mutation_endpoints().flat_map(|(path, endpoint)| {
        std::iter::once(path.clone()).chain((path != endpoint).then(|| endpoint.clone()))
    }).collect()
}

/// Lists the files a patch changes. A path of another machine is refused.
pub(in crate::tools::handlers) fn local_file_paths(
    action: &ApplyPatchAction,
    cwd: &PathUri,
) -> std::io::Result<Vec<PathUri>> {
    let file_paths = file_paths_for_action(action);
    for path in std::iter::once(cwd).chain(&file_paths) {
        path.to_abs_path()?;
    }
    Ok(file_paths)
}
