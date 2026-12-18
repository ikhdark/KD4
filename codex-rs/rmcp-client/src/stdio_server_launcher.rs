//! Start MCP stdio through the host-local execution backend.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use anyhow::Result;
use codex_config::types::McpServerEnvVar;
use codex_exec_server::Environment;
use codex_exec_server::ExecParams;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use tokio::time::Instant;

use crate::executor_process_transport::ExecutorProcessTransport;
use crate::program_resolver;
use crate::server_environment::create_env_for_mcp_server;

/// The only MCP process launcher. The local executor owns the child from
/// process creation through termination; MCP owns only protocol and diagnostics.
pub(super) struct ExecutorStdioServerLauncher<'a> {
    pub environment: &'a Environment,
    pub fallback_cwd: PathBuf,
}

impl ExecutorStdioServerLauncher<'_> {
    pub(super) async fn launch(
        self,
        program: String,
        args: Vec<String>,
        env: Option<HashMap<String, String>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<LegacyAppPathString>,
        deadline: Instant,
    ) -> Result<ExecutorProcessTransport> {
        let program_name = program.clone();
        let env = env.map(|vars| {
            vars.into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect()
        });
        let envs = create_env_for_mcp_server(env, env_vars)?;
        let cwd = cwd.map_or(self.fallback_cwd, |cwd| PathBuf::from(cwd.into_string()));
        let (resolved_program, envs, cwd) =
            program_resolver::resolve_for_startup(program.into(), envs, cwd, deadline).await?;
        let cwd = PathUri::from_host_native_path(&cwd)?;
        let program = unicode(resolved_program, "resolved command")?;

        let argv = std::iter::once(program).chain(args).collect();
        let env = envs
            .into_iter()
            .map(|(key, value)| {
                Ok((
                    unicode(key, "environment variable name")?,
                    unicode(value, "environment variable value")?,
                ))
            })
            .collect::<io::Result<_>>()?;
        let started = self
            .environment
            .get_exec_backend()
            .start_before(
                ExecParams {
                    process_id: ExecutorProcessTransport::next_process_id(),
                    argv,
                    cwd,
                    env,
                    tty: false,
                    pipe_stdin: true,
                    arg0: None,
                    sandbox: None,
                    enforce_managed_network: false,
                    managed_network: None,
                },
                deadline,
            )
            .await?;
        Ok(ExecutorProcessTransport::new(started.process, program_name))
    }
}

fn invalid_input(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

fn unicode(value: OsString, label: &str) -> io::Result<String> {
    value.into_string().map_err(|_| {
        invalid_input(format!("{label} must be valid Unicode for MCP stdio execution"))
    })
}
