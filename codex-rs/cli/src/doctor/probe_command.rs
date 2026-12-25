//! Owns running a diagnostic command under a deadline.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use tokio::time::timeout;
use std::ffi::OsStr;
use std::process::Command;
use std::process::Output;
use std::time::Instant;

pub(in crate::doctor) async fn command_output_with_timeout(
    mut command: tokio::process::Command,
    duration: Duration,
) -> Result<std::process::Output, String> {
    command.kill_on_drop(true);
    match timeout(duration, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err(format!(
            "{:?} {:?} timed out after {} ms",
            command.as_std().get_program(),
            command.as_std().get_args().collect::<Vec<_>>(),
            duration.as_millis()
        )),
    }
}

pub(super) async fn command_version_lines(path: &Path) -> Result<Vec<String>, String> {
    let mut command = tokio::process::Command::new(path);
    command.arg("--version");
    let output = command_output_with_timeout(command, Duration::from_secs(5)).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(5)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if !output.status.success() {
        let detail = lines.first().map(String::as_str).unwrap_or("no output");
        return Err(format!("exit {}: {detail}", output.status));
    }
    if lines.is_empty() {
        return Err("command produced no version output".to_string());
    }
    Ok(lines)
}

pub(super) fn run_command<I, S>(program: &str, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    successful_command_stdout(run_command_with_timeout(
        program,
        args,
        Duration::from_secs(5),
    )?)
}

pub(super) fn successful_command_stdout(output: Output) -> Result<String, String> {
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("exited with status {}", output.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn run_command_with_timeout<I, S>(
    program: &str,
    args: I,
    timeout: Duration,
) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Seek;
    use std::io::SeekFrom;
    const MAX_OUTPUT: u64 = 64 * 1024;
    let run = || -> std::io::Result<Result<Output, String>> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .spawn()?;
        let start = Instant::now();
        let status = (|| -> std::io::Result<Result<std::process::ExitStatus, String>> {
            loop {
                let too_large =
                    stdout.metadata()?.len() > MAX_OUTPUT || stderr.metadata()?.len() > MAX_OUTPUT;
                if start.elapsed() >= timeout || too_large {
                    return Ok(Err(if too_large {
                        "diagnostic command output limit exceeded".to_string()
                    } else {
                        format!(
                            "diagnostic command {program:?} timed out after {} ms",
                            timeout.as_millis()
                        )
                    }));
                }
                if let Some(status) = child.try_wait()? {
                    return Ok(Ok(status));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        let status = match status {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                let _ = child.kill();
                child.wait()?;
                return Ok(Err(err));
            }
            Err(err) => {
                let _ = child.kill();
                child.wait()?;
                return Err(err);
            }
        };
        stdout.seek(SeekFrom::Start(0))?;
        stderr.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.take(MAX_OUTPUT + 1).read_to_end(&mut out)?;
        stderr.take(MAX_OUTPUT + 1).read_to_end(&mut err)?;
        if out.len() as u64 > MAX_OUTPUT || err.len() as u64 > MAX_OUTPUT {
            return Ok(Err("diagnostic command output limit exceeded".to_string()));
        }
        Ok(Ok(Output {
            status,
            stdout: out,
            stderr: err,
        }))
    };
    run().map_err(|err| err.to_string())?
}
