use codex_shell_command::shell_detect::PWSH_NAME;
use codex_shell_command::shell_detect::resolve_pwsh;
use serde::Deserialize;
use serde::Serialize;
use std::path::PathBuf;
use tokio_util::task::TaskTracker;

const LOGIN_SHELL_DISABLED: &str =
    "login shell is disabled by config; omit `login` or set it to false.";

type LocalShellResolution = futures::future::Shared<
    futures::future::BoxFuture<'static, Result<std::sync::Arc<Shell>, std::sync::Arc<String>>>,
>;

/// Session-owned, demand-driven PowerShell discovery shared by local consumers.
#[derive(Clone, Default)]
pub(crate) struct LocalShell {
    resolution: std::sync::Arc<std::sync::OnceLock<LocalShellResolution>>,
}

impl LocalShell {
    pub(crate) async fn resolve(&self, tasks: &TaskTracker) -> anyhow::Result<std::sync::Arc<Shell>> {
        use futures::FutureExt;
        self.resolution
            .get_or_init(|| {
                // Keep the initializing future, not just its result: abandoning one
                // waiter must not restart a still-running blocking discovery job.
                // Track blocking work separately so cancelling the async
                // resolution cannot let it outlive the owner's shutdown drain.
                let tasks = tasks.clone();
                async move {
                    let shell_path = tasks.spawn_blocking(resolve_pwsh)
                        .await
                        .map_err(|error| {
                            std::sync::Arc::new(format!("PowerShell 7 discovery task failed: {error}"))
                        })?
                        .map_err(|error| std::sync::Arc::new(error.to_string()))?;
                    let executable = shell_path.to_string_lossy().into_owned();
                    drop(tasks.spawn_blocking(move || {
                        codex_shell_command::prewarm_powershell_parser(&executable);
                    }));
                    let shell = Shell { shell_path };
                    Ok(std::sync::Arc::new(shell))
                }
                .boxed()
                .shared()
            })
            .clone()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))
    }

}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Shell {
    pub(crate) shell_path: PathBuf,
}

/// Shared command-tool policy: an explicit request cannot enable disabled profiles.
pub(crate) fn resolve_use_login_shell(
    login: Option<bool>,
    allow_login_shell: bool,
) -> Result<bool, String> {
    if !allow_login_shell && login == Some(true) {
        return Err(
            LOGIN_SHELL_DISABLED.to_string(),
        );
    }
    Ok(login.unwrap_or(allow_login_shell))
}

impl codex_command_analysis::command_shape::CommandShell for Shell {
    fn shell_path(&self) -> &std::path::Path {
        &self.shell_path
    }

    fn derive_exec_args(
        &self,
        command: &str,
        use_login_shell: bool,
    ) -> anyhow::Result<Vec<String>> {
        Shell::derive_exec_args(self, command, use_login_shell)
    }
}

impl Shell {
    pub fn name(&self) -> &'static str {
        PWSH_NAME
    }

    /// Takes a string of shell and returns the full list of command args to
    /// use with `exec()` to run the shell command.
    pub fn derive_exec_args(
        &self,
        command: &str,
        use_login_shell: bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut args = vec![self.shell_path.to_string_lossy().into_owned()];
        if !use_login_shell {
            args.push("-NoProfile".to_string());
        }
        args.push("-NonInteractive".to_string());
        args.push("-Command".to_string());
        args.push(command.to_string());
        Ok(args)
    }

}
