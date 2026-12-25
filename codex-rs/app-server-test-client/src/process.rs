//! Launching codex app-server in the background.

mod bounded_helper;
mod port_listeners;

use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
use std::process::Stdio;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
#[cfg(windows)]
use codex_app_server_transport::AppServerTransport;
#[cfg(windows)]
use codex_utils_cli::CliConfigOverrides;
#[cfg(windows)]
pub(super) use port_listeners::kill_listeners_on_same_port;
#[cfg(windows)]
use bounded_helper::run_helper_until;

const RESTART_LISTENER_INVALID: &str =
    "invalid restart listener; existing listeners were not changed";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

#[cfg(windows)]
const APP_SERVER_RESTART_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(windows))]
pub(super) fn serve(_codex_bin: &Path, _config_overrides: &[String], _listen: &str, _kill: bool) -> Result<()> {
    bail!("serve is only supported on Windows; connect to an existing server with --url")
}

#[cfg(windows)]
pub(super) fn serve(codex_bin: &Path, config_overrides: &[String], listen: &str, kill: bool) -> Result<()> {
    let restart_port = if kill {
        let transport = AppServerTransport::from_listen_url(listen)
            .context(RESTART_LISTENER_INVALID)?;
        let AppServerTransport::WebSocket { bind_address } = transport else {
            bail!("serve --kill requires a WebSocket listener (ws://IP:PORT)");
        };
        // This launcher does not provide WebSocket authentication options.
        // Refuse the same invalid bind that the selected server would reject.
        codex_app_server_transport::validate_websocket_listener(
            bind_address,
            &codex_app_server_transport::auth::WebsocketAuthPolicy::default(),
        )
        .context(RESTART_LISTENER_INVALID)?;
        CliConfigOverrides {
            raw_overrides: config_overrides.to_vec(),
        }
        .parse_overrides()
        .map_err(|error| anyhow::anyhow!("invalid restart config override; existing listeners were not changed: {error}"))?;
        Some(bind_address.port())
    } else {
        None
    };

    let runtime_path = runtime_dir();
    fs::create_dir_all(&runtime_path)
        .with_context(|| format!("failed to create runtime dir {}", runtime_path.display()))?;
    let log_path = runtime_path.join("app-server.log");
    let mut command = build_serve_command(codex_bin, config_overrides, listen)?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    let log_file_stderr = log_file
        .try_clone()
        .with_context(|| format!("failed to clone log file handle {}", log_path.display()))?;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_stderr));

    let restart_deadline = Instant::now() + APP_SERVER_RESTART_TIMEOUT;
    let child = start_prepared_serve(
        kill,
        || preflight_serve_restart(codex_bin, config_overrides, listen, restart_deadline),
        || match restart_port {
            Some(port) => kill_listeners_on_same_port(port, restart_deadline),
            None => Ok(()),
        },
        || {
            if kill && Instant::now() >= restart_deadline {
                bail!("restart operation deadline expired before spawn");
            }
            command
                .spawn()
                .with_context(|| format!("failed to start `{}` app-server", codex_bin.display()))
        },
    )?;

    let pid = child.id();

    println!("spawned codex app-server (readiness not checked)");
    println!("listen: {listen}");
    println!("pid: {pid} (app-server process)");
    println!("log: {}", log_path.display());

    Ok(())
}

#[cfg(windows)]
pub(super) fn runtime_dir() -> PathBuf {
    env::temp_dir().join("codex-app-server-test-client")
}

pub(super) fn add_codex_parent_to_path(cmd: &mut Command, codex_bin: &Path) -> Result<()> {
    let Some(codex_bin_parent) = codex_bin
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };

    let mut paths = vec![codex_bin_parent.to_path_buf()];
    if let Some(existing_path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing_path));
    }
    let path = env::join_paths(paths).context("failed to build PATH for app-server child")?;
    cmd.env("PATH", path);
    Ok(())
}

#[cfg(windows)]
pub(super) fn build_serve_command(
    codex_bin: &Path,
    config_overrides: &[String],
    listen: &str,
) -> Result<Command> {
    {
        use std::os::windows::process::CommandExt;

        let mut command = build_direct_codex_command(codex_bin, config_overrides)?;
        command.arg("--listen").arg(listen);
        command.creation_flags(0x0000_0200 | 0x0800_0000); // CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        Ok(command)
    }
}

#[cfg(windows)]
fn build_direct_codex_command(codex_bin: &Path, config_overrides: &[String]) -> Result<Command> {
    let mut command = Command::new(codex_bin);
    add_codex_parent_to_path(&mut command, codex_bin)?;
    command.env("RUST_BACKTRACE", "full");
    if env::var_os("RUST_LOG").is_none() {
        command.env("RUST_LOG", "warn");
    }
    for override_kv in config_overrides {
        command.arg("--config").arg(override_kv);
    }
    command.arg("app-server");
    Ok(command)
}

#[cfg(windows)]
fn build_windows_serve_preflight_command(
    codex_bin: &Path,
    config_overrides: &[String],
    listen: &str,
) -> Result<Command> {
    let mut command = build_direct_codex_command(codex_bin, config_overrides)?;
    // An attached value is parsed immediately by the selected executable,
    // before Clap processes --help and exits without starting the server.
    command
        .arg(format!("--listen={listen}"))
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

#[cfg(windows)]
pub(super) fn preflight_serve_restart(
    codex_bin: &Path,
    config_overrides: &[String],
    listen: &str,
    deadline: Instant,
) -> Result<()> {
    let command = build_windows_serve_preflight_command(codex_bin, config_overrides, listen)?;
    let status = run_helper_until(command, deadline, false)
        .map(|output| output.status)
        .with_context(|| {
            format!(
                "failed to launch `{}` for app-server restart preflight; existing listeners were not changed",
                codex_bin.display()
            )
        })?;
    if !status.success() {
        bail!(
            "`{} app-server --listen={listen} --help` failed with {status}; existing listeners were not changed",
            codex_bin.display()
        );
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn start_prepared_serve<T>(
    kill: bool,
    preflight: impl FnOnce() -> Result<()>,
    kill_existing: impl FnOnce() -> Result<()>,
    spawn: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if kill {
        preflight()?;
        kill_existing()?;
    }
    spawn()
}
