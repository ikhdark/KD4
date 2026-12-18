use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
#[cfg(windows)]
use std::process::Output;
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
const APP_SERVER_RESTART_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(not(windows))]
pub(super) fn serve(_codex_bin: &Path, _config_overrides: &[String], _listen: &str, _kill: bool) -> Result<()> {
    bail!("serve is only supported on Windows; connect to an existing server with --url")
}

#[cfg(windows)]
pub(super) fn serve(codex_bin: &Path, config_overrides: &[String], listen: &str, kill: bool) -> Result<()> {
    let restart_port = if kill {
        let transport = AppServerTransport::from_listen_url(listen)
            .context("invalid restart listener; existing listeners were not changed")?;
        let AppServerTransport::WebSocket { bind_address } = transport else {
            bail!("serve --kill requires a WebSocket listener (ws://IP:PORT)");
        };
        // This launcher does not provide WebSocket authentication options.
        // Refuse the same invalid bind that the selected server would reject.
        codex_app_server_transport::validate_websocket_listener(
            bind_address,
            &codex_app_server_transport::auth::WebsocketAuthPolicy::default(),
        )
        .context("invalid restart listener; existing listeners were not changed")?;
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

#[cfg(windows)]
pub(super) fn kill_listeners_on_same_port(port: u16, deadline: Instant) -> Result<()> {
    let pids = listener_pids_on_port(port, deadline)?;
    if pids.is_empty() {
        return Ok(());
    }

    let grace_deadline = Instant::now() + Duration::from_millis(300);
    for pid in pids {
        println!("killing listener pid {pid} on port {port}");
        let _ = terminate_process(pid, false, deadline)?;
    }

    let remaining = listeners_after_grace(
        || listener_pids_on_port(port, deadline),
        grace_deadline,
        deadline,
        std::thread::sleep,
    )?;
    if remaining.is_empty() {
        return Ok(());
    }
    for pid in remaining {
        println!("force killing remaining listener pid {pid} on port {port}");
        let status = terminate_process(pid, true, deadline)?;
        if !status.success() {
            bail!("failed to force terminate listener pid {pid}: {status}");
        }
    }
    if !listener_pids_on_port(port, deadline)?.is_empty() {
        bail!("port {port} still has listeners after restart cleanup");
    }
    Ok(())
}

#[cfg(windows)]
fn listener_pids_on_port(port: u16, deadline: Instant) -> Result<Vec<u32>> {
    // With no protocol filter, Windows includes both IPv4 and IPv6 rows.
    let mut command = Command::new("netstat");
    command.arg("-ano");
    let output = run_helper_until(command, deadline, true)
    .with_context(|| format!("failed to run netstat for port {port}"))?;
    if !output.status.success() {
        bail!(
            "netstat failed for port {port}: {}; {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(parse_windows_listener_pids(
        &String::from_utf8_lossy(&output.stdout),
        port,
    ))
}

#[cfg(windows)]
fn parse_windows_listener_pids(output: &str, port: u16) -> Vec<u32> {
    sorted_unique_pids(output.lines().filter_map(|line| {
        let columns = line.split_whitespace().collect::<Vec<_>>();
        let [protocol, local_address, _foreign_address, state, pid] = columns.as_slice() else {
            return None;
        };
        if !(protocol.eq_ignore_ascii_case("TCP") || protocol.eq_ignore_ascii_case("TCPv6"))
            || !state.eq_ignore_ascii_case("LISTENING")
            || !address_has_port(local_address, port)
        {
            return None;
        }
        pid.parse::<u32>().ok()
    }))
}

#[cfg(windows)]
fn address_has_port(address: &str, port: u16) -> bool {
    address
        .rsplit_once(':')
        .and_then(|(_, value)| value.parse::<u16>().ok())
        == Some(port)
}

#[cfg(windows)]
fn sorted_unique_pids(pids: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let mut pids = pids.into_iter().collect::<Vec<_>>();
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(windows)]
fn terminate_process(
    pid: u32,
    force: bool,
    deadline: Instant,
) -> Result<std::process::ExitStatus> {
    let mut command = Command::new("taskkill");
    command.arg("/PID").arg(pid.to_string()).arg("/T");
    if force {
        command.arg("/F");
    }
    run_helper_until(command, deadline, false)
        .map(|output| output.status)
        .with_context(|| {
            format!(
                "failed to {} pid {pid}",
                if force {
                    "force terminate"
                } else {
                    "terminate"
                }
            )
        })
}

#[cfg(windows)]
fn run_helper_until(mut command: Command, deadline: Instant, capture: bool) -> Result<Output> {
    use std::os::windows::process::CommandExt;
    use std::process::Child;

    // Establish the reaper before spawning, so a timed-out or unreadable
    // helper always has a cleanup owner even if thread creation fails.
    let (reap, pending) = std::sync::mpsc::sync_channel::<Child>(1);
    std::thread::Builder::new()
        .name("app-server-restart-helper-reaper".to_string())
        .spawn(move || {
            if let Ok(mut child) = pending.recv() {
                // On Windows, OS termination continues even if the CLI exits.
                if let Err(error) = child.wait() {
                    tracing::warn!(pid = child.id(), %error, "restart helper reaping failed");
                }
            }
        })
        .context("start restart helper reaper")?;
    anyhow::ensure!(
        Instant::now() < deadline,
        "restart operation deadline expired before launching helper"
    );
    let mut child = command
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .creation_flags(0x0800_0000)
        .spawn()
        .context("launch restart helper")?;
    let read_output = |reader: Box<dyn std::io::Read + Send>| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut bytes = Vec::new();
            let result = reader
                .take(8 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .and_then(|_| {
                    if bytes.len() > 8 * 1024 * 1024 {
                        Err(std::io::Error::other("restart helper output exceeds 8 MiB"))
                    } else {
                        Ok(bytes)
                    }
                });
            let _ = sender.send(result);
        });
        receiver
    };
    // Drain while the helper runs, not after waiting for it to exit. Detached
    // readers cannot extend the budget if a descendant retains an output pipe.
    let readers = if capture {
        child.stdout.take().zip(child.stderr.take()).map(|(stdout, stderr)| {
            (read_output(Box::new(stdout)), read_output(Box::new(stderr)))
        })
    } else {
        None
    };
    let status = if capture && readers.is_none() {
        Err(anyhow::anyhow!("restart helper output pipe unavailable"))
    } else {
        wait_helper_until(&mut child, deadline)
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            let pid = child.id();
            // TerminateProcess requests asynchronous termination. Issue it
            // before returning so immediate CLI exit cannot preempt the request.
            let termination = child.kill();
            reap.send(child).context("hand restart helper to reaper")?;
            let state = match termination {
                Ok(()) => format!("termination requested for restart helper pid {pid}; exit not confirmed"),
                Err(error) => format!("termination of restart helper pid {pid} not confirmed: {error}"),
            };
            return Err(error).context(state);
        }
    };
    let Some((stdout, stderr)) = readers else {
        return Ok(Output { status, stdout: Vec::new(), stderr: Vec::new() });
    };
    let read = |receiver: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>| -> Result<Vec<u8>> {
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("restart operation deadline expired draining helper output")?
            .context("read restart helper output")
    };
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

#[cfg(windows)]
fn wait_helper_until(
    child: &mut std::process::Child,
    deadline: Instant,
) -> Result<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            ),
            Ok(None) => bail!("restart operation deadline expired"),
            Err(error) => return Err(error).context("inspect restart helper"),
        }
    }
}

#[cfg(windows)]
fn listeners_after_grace(
    mut inspect: impl FnMut() -> Result<Vec<u32>>,
    grace_deadline: Instant,
    operation_deadline: Instant,
    mut wait: impl FnMut(Duration),
) -> Result<Vec<u32>> {
    let remaining = inspect()?;
    if remaining.is_empty() {
        return Ok(remaining);
    }
    let until = grace_deadline.min(operation_deadline);
    wait(until.saturating_duration_since(Instant::now()));
    if Instant::now() >= operation_deadline {
        bail!("restart operation deadline expired waiting for listeners");
    }
    inspect()
}


