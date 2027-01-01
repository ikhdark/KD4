//! Owns turning an MCP stdio server configuration into a running transport.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use anyhow::Result;
use codex_config::types::McpServerEnvVar;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::ApiPathString;
use tokio::time::Instant;

use crate::program_resolver;
use crate::server_environment::create_env_for_mcp_server;
use crate::stdio_process_transport::StdioProcessTransport;

mod batch_command;
mod native_launch;

use native_launch::ServerCommand;

/// The only MCP process launcher.
pub(super) struct StdioServerLauncher {
    pub fallback_cwd: PathBuf,
}

impl StdioServerLauncher {
    pub(super) async fn launch(
        self,
        program: String,
        args: Vec<String>,
        env: Option<HashMap<String, String>>,
        env_vars: &[McpServerEnvVar],
        cwd: Option<ApiPathString>,
        deadline: Instant,
    ) -> Result<StdioProcessTransport> {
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
        let cwd = AbsolutePathBuf::from_absolute_path_checked(&cwd)?;
        let program = unicode(resolved_program, "resolved command")?;
        let env = envs
            .into_iter()
            .map(|(key, value)| {
                Ok((
                    unicode(key, "environment variable name")?,
                    unicode(value, "environment variable value")?,
                ))
            })
            .collect::<io::Result<_>>()?;
        let spawned = ServerCommand { program, args, cwd, env }.start_before(deadline).await?;
        Ok(StdioProcessTransport::new(spawned, program_name))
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
