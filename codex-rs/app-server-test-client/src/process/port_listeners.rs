//! Owns stopping the processes that listen on a port.

use std::process::Command;
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

#[cfg(windows)]
use super::bounded_helper::run_helper_until;

#[cfg(windows)]
pub(crate) fn kill_listeners_on_same_port(port: u16, deadline: Instant) -> Result<()> {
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
