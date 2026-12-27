//! A listing root that is reached through a directory link: where it leads and
//! whether the listing may continue there.

use codex_file_system::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;

const OUTSIDE_WORKSPACE: &str =
    "path goes through a directory link that leaves the working directory, so it was not followed; pass linked_root.target to list it";

pub(super) struct LinkedRoot {
    requested: String,
    pub(super) target: PathUri,
    pub(super) inside_workspace: bool,
}

impl LinkedRoot {
    /// Only for a root the walk already refused. None when no component of the
    /// path is a link, so the refusal has another cause.
    pub(super) async fn resolve(
        filesystem: &dyn ExecutorFileSystem,
        path: &PathUri,
        cwd: &PathUri,
    ) -> Option<Self> {
        let mut linked = false;
        for component in path.ancestors() {
            linked = filesystem.get_metadata(&component).await.ok()?.is_symlink;
            if linked {
                break;
            }
        }
        if !linked {
            return None;
        }
        let target = filesystem.canonicalize(path).await.ok()?;
        let workspace = filesystem.canonicalize(cwd).await.ok()?;
        let inside_workspace = target.ancestors().any(|ancestor| ancestor == workspace);
        Some(Self { requested: path.inferred_native_path_string(), target, inside_workspace })
    }

    pub(super) fn report(&self) -> Value {
        json!({
            "requested": self.requested,
            "target": self.target.inferred_native_path_string(),
        })
    }

    /// The answer for a link that leads out of the workspace.
    pub(super) fn not_followed(&self, environment_id: &str) -> Value {
        json!({
            "path": self.requested, "environment_id": environment_id,
            "linked_root": self.report(), "entries": [],
            "errors": [{"path": self.requested, "message": OUTSIDE_WORKSPACE}],
            "complete": false, "truncated": false,
        })
    }
}
