//! A listing root that is reached through a directory link, and where it leads.

use codex_file_system::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use serde_json::json;

pub(super) struct LinkedRoot {
    requested: String,
    pub(super) target: PathUri,
    inside_workspace: bool,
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
            "inside_workspace": self.inside_workspace,
        })
    }
}
