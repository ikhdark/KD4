//! Owns whether this process runs in an isolated exec workspace.

use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;

use super::Config;

// A fresh JSON exec owns its process. Thread configuration is reloaded by the
// embedded server, so bind the launch paths once, not from project settings.
static ISOLATED_EXEC_PATHS: std::sync::OnceLock<(AbsolutePathBuf, AbsolutePathBuf)> =
    std::sync::OnceLock::new();

impl Config {
    /// Only an isolated output capture can establish this presentation scope.
    /// An explicit home or a workspace called "work" alone is not sufficient.
    pub fn bind_isolated_exec_inputs(&self, output: &Path) {
        let cwd = self.cwd.as_path();
        let home = self.codex_home.as_path();
        if output.parent() != cwd.parent()
            || self.sqlite_home != home.join("sqlite")
            || self.effective_workspace_roots() != [self.cwd.clone()]
            || !codex_sandboxing::is_isolated_exec_layout(cwd, home).unwrap_or(false)
            || dunce::canonicalize(cwd).as_deref().ok() != Some(cwd)
            || dunce::canonicalize(home).as_deref().ok() != Some(home)
        {
            return;
        }
        let _ = ISOLATED_EXEC_PATHS.set((self.cwd.clone(), self.codex_home.clone()));
    }

    /// Recheck the effective scope on every config snapshot. A different
    /// worktree, home, SQLite override or additional root keeps its native paths.
    pub fn isolated_exec_inputs(&self) -> bool {
        ISOLATED_EXEC_PATHS.get().is_some_and(|(cwd, home)| {
            &self.cwd == cwd
                && &self.codex_home == home
                && self.sqlite_home == home.as_path().join("sqlite")
                && self.workspace_roots.as_slice() == std::slice::from_ref(cwd)
                && self.permissions.profile_workspace_roots().iter().all(|root| root == cwd)
        })
    }
}
