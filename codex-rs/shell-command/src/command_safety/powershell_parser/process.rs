//! A cached parser child, its bounded request protocol, and process retirement.

use super::BLOCKING_PARSER_WORK;
use super::MAX_CACHED_SYNTAX_ENTRIES;
use super::MAX_FRAME_BYTES;
use super::MAX_SPARE_PARSERS;
use super::PossiblePowershellCommands;
use super::PowershellDirectArgvCandidate;
use super::PowershellParseAnalysis;
use super::PowershellParseOutcome;
use super::PowershellResolutionState;
use super::TrustedPowershellHost;
use super::encode_powershell_base64;
#[cfg(not(windows))]
use super::PARSER_SOURCE_ENV;
#[cfg(not(windows))]
use super::encoded_parser_bootstrap;
#[cfg(not(windows))]
use super::encoded_parser_source;
#[cfg(windows)]
use super::windows_process;
#[cfg(windows)]
use super::windows_process::Child;
use crate::shell_detect::resolve_pwsh;
use serde::Deserialize;
use serde::Serialize;
use std::collections::VecDeque;
#[cfg(windows)]
use std::fs::File as ChildStdin;
#[cfg(windows)]
use std::fs::File as ChildStdout;
use std::io::BufRead;
use std::io::BufReader;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Child;
#[cfg(not(windows))]
use std::process::ChildStdin;
#[cfg(not(windows))]
use std::process::ChildStdout;
#[cfg(not(windows))]
use std::process::Command;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::mpsc;
use std::time::Instant;

const MAX_CACHED_SYNTAX_BYTES: usize = 64 * 1024;

pub(super) fn with_cached_process<T>(
    parser_process: &mut Option<PowershellParserProcess>,
    host: &TrustedPowershellHost,
    deadline: Instant,
    mut operation: impl FnMut(&mut PowershellParserProcess, Instant) -> std::io::Result<T>,
) -> Option<T> {
    for attempt in 0..=1 {
        if Instant::now() >= deadline {
            return None;
        }
        if parser_process.as_ref().is_some_and(|process| process.host_path != host.path) {
            *parser_process = None;
        }
        if parser_process.is_none() {
            use codex_utils_pty::process_observation::ProcessObservationContext;

            let path = host.path.clone();
            let context = ProcessObservationContext::current();
            let process = BLOCKING_PARSER_WORK
                .run(deadline, move || {
                    ProcessObservationContext::scope_sync(context, || {
                        PowershellParserProcess::spawn(path)
                    })
                })?
                .ok()?;
            *parser_process = Some(process);
        }

        let process = parser_process.as_mut()?;
        process.observation.reference();
        match operation(process, deadline) {
            Ok(outcome) => return Some(outcome),
            Err(error) => {
                // An over-limit request never touched the child. Do not tear
                // down a healthy host or replay an input it cannot accept.
                if error.kind() == ErrorKind::InvalidInput {
                    return None;
                }
                *parser_process = None;
                // Retry a broken transport once; never retry a timeout or
                // the oversized frame the next process would likely repeat.
                if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::FileTooLarge)
                    || attempt == 1
                {
                    return None;
                }
            }
        }
    }

    None
}

pub(super) struct PowershellParserProcess {
    host_path: PathBuf,
    observation: codex_utils_pty::process_observation::ObservedProcess,
    child: Option<ManagedParserChild>,
    requests: mpsc::Sender<ParserIoRequest>,
    // Syntax is deterministic within this host. Keep just the latest bounded result so
    // consecutive safety consumers do not repeat the same AST parse and IPC round trip.
    syntax_cache: VecDeque<(String, PowershellParseOutcome, usize)>,
    // Request ids are monotonic within one child process so the caller can detect protocol
    // desynchronization if stdout is contaminated or the child is unexpectedly replaced.
    next_request_id: u64,
}

impl PowershellParserProcess {
    fn spawn(trusted_executable: PathBuf) -> std::io::Result<Self> {
        if resolve_pwsh()? != trusted_executable {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "PowerShell 7 installation changed before parser startup",
            ));
        }
        let trusted_working_directory = trusted_executable.parent().ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::InvalidData,
                "trusted PowerShell parser host has no parent directory",
            )
        })?;
        let slot = ParserChildSlot::try_acquire()?;
        #[cfg(windows)]
        let child = windows_process::spawn(&trusted_executable, trusted_working_directory)?;
        #[cfg(not(windows))]
        let child = Command::new(&trusted_executable)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                encoded_parser_bootstrap(),
            ])
            .env(PARSER_SOURCE_ENV, encoded_parser_source())
            .current_dir(trusted_working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        #[cfg(windows)]
        let observation = child.observation.clone();
        #[cfg(not(windows))]
        let observation = codex_utils_pty::process_observation::observe_process_start(
            "powershell_parser",
            codex_utils_pty::process_observation::ProcessRole::AuxiliaryRoot,
            Some(child.id()),
            None,
        );
        let mut child = Some(ManagedParserChild { child, _slot: slot });
        let unavailable = || {
            std::io::Error::new(ErrorKind::BrokenPipe, "PowerShell parser child was unavailable")
        };
        let stdin_result = child
            .as_mut()
            .ok_or_else(unavailable)
            .and_then(|process| take_child_stdin(&mut process.child));
        let stdin = match stdin_result {
            Ok(stdin) => stdin,
            Err(error) => {
                kill_child(&mut child);
                return Err(error);
            }
        };
        let stdout_result = child
            .as_mut()
            .ok_or_else(unavailable)
            .and_then(|process| take_child_stdout(&mut process.child));
        let stdout = match stdout_result {
            Ok(stdout) => stdout,
            Err(error) => {
                kill_child(&mut child);
                return Err(error);
            }
        };
        let requests = match spawn_parser_io_worker(stdin, stdout) {
            Ok(requests) => requests,
            Err(error) => {
                kill_child(&mut child);
                return Err(error);
            }
        };
        Ok(Self {
            host_path: trusted_executable,
            observation,
            child,
            requests,
            syntax_cache: VecDeque::new(),
            next_request_id: 0,
        })
    }



    pub(super) fn parse_syntax_before(
        &mut self,
        script: &str,
        deadline: Instant,
    ) -> std::io::Result<PowershellParseOutcome> {
        if let Some(index) = self.syntax_cache.iter().position(|(cached, _, _)| cached == script)
            && let Some(entry) = self.syntax_cache.remove(index)
        {
            let outcome = entry.1.clone();
            self.syntax_cache.push_back(entry);
            return Ok(outcome);
        }

        let response = self.send_request_before(
            ParserRequestBody::Syntax { payload: encode_powershell_base64(script) },
            deadline,
        )?;
        if response.status == ParserStatus::Resolved || response.resolved_application.is_some() {
            return Err(std::io::Error::new(ErrorKind::InvalidData, "unexpected parser resolution"));
        }
        let outcome = response.into_outcome();
        let size = script.len() + outcome.retained_bytes()
            + std::mem::size_of::<(String, PowershellParseOutcome, usize)>();
        if !matches!(outcome, PowershellParseOutcome::Failed) && size <= MAX_CACHED_SYNTAX_BYTES {
            while self.syntax_cache.len() >= MAX_CACHED_SYNTAX_ENTRIES
                || self.syntax_cache.iter().map(|(_, _, size)| size).sum::<usize>() + size
                    > MAX_CACHED_SYNTAX_BYTES
            {
                self.syntax_cache.pop_front();
            }
            self.syntax_cache.push_back((script.to_owned(), outcome.clone(), size));
        }
        Ok(outcome)
    }

    pub(super) fn resolve_before(
        &mut self,
        candidate: &PowershellDirectArgvCandidate,
        state: &PowershellResolutionState,
        deadline: Instant,
    ) -> std::io::Result<Option<String>> {
        let command_name = candidate.argv[0].as_str();
        let response = self.send_request_before(
            ParserRequestBody::Resolve {
                command_name,
                native_argument_mode: &candidate.native_argument_mode,
                powershell_version: &candidate.powershell_version,
                resolution: state,
            },
            deadline,
        )?;
        match response.status {
            ParserStatus::Resolved => Ok(response.resolved_application),
            ParserStatus::ParseFailed => Ok(None),
            ParserStatus::Ok | ParserStatus::Unsupported | ParserStatus::ParseErrors | ParserStatus::Unknown => {
                Err(std::io::Error::new(ErrorKind::InvalidData, "unexpected parser syntax result"))
            }
        }
    }

    fn send_request_before(
        &mut self,
        body: ParserRequestBody<'_>,
        deadline: Instant,
    ) -> std::io::Result<PowershellParserResponse> {
        let request = PowershellParserRequest { id: self.next_request_id, body };
        let request_bytes = serialize_request(&request)?;
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "PowerShell parser deadline expired",
            ));
        }
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let (response_tx, response_rx) = mpsc::sync_channel(1);
        self.requests.send(ParserIoRequest { request_bytes, response_tx })
            .map_err(|_| {
                std::io::Error::new(ErrorKind::BrokenPipe, "PowerShell parser worker exited")
            })?;
        let response_line =
            match response_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(result) => result?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    kill_child(&mut self.child);
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "PowerShell parser response timed out",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "PowerShell parser worker disconnected",
                    ));
                }
            };

        let response = deserialize_response(&response_line)?;
        // The id detects protocol desynchronization even though requests are
        // serial; never attach a stale response to a different candidate.
        if response.id != request.id {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "PowerShell parser returned response id {} for request {}",
                    response.id, request.id
                ),
            ));
        }
        Ok(response)
    }
}

struct ParserIoRequest {
    request_bytes: Vec<u8>,
    response_tx: mpsc::SyncSender<std::io::Result<Vec<u8>>>,
}

fn spawn_parser_io_worker(
    mut stdin: ChildStdin,
    mut stdout: BufReader<ChildStdout>,
) -> std::io::Result<mpsc::Sender<ParserIoRequest>> {
    let (request_tx, request_rx) = mpsc::channel::<ParserIoRequest>();
    std::thread::Builder::new()
        .name("powershell-parser-io".to_string())
        .spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let result = (|| {
                    stdin.write_all(&request.request_bytes)?;
                    stdin.flush()?;
                    let mut response_line = Vec::new();
                    // Read at most one complete bounded frame, including LF.
                    // An oversized or incomplete line poisons this stream.
                    stdout.by_ref().take((MAX_FRAME_BYTES + 1) as u64)
                        .read_until(b'\n', &mut response_line)?;
                    if response_line.last() != Some(&b'\n') {
                        let error = if response_line.len() > MAX_FRAME_BYTES {
                            std::io::Error::new(ErrorKind::FileTooLarge, "PowerShell parser response exceeded frame limit")
                        } else {
                            std::io::Error::new(ErrorKind::UnexpectedEof, "PowerShell parser closed stdout mid-frame")
                        };
                        return Err(error);
                    }
                    Ok(response_line)
                })();
                let failed = result.is_err();
                let _ = request.response_tx.send(result);
                if failed {
                    break;
                }
            }
        })?;
    Ok(request_tx)
}

impl Drop for PowershellParserProcess {
    fn drop(&mut self) {
        kill_child(&mut self.child);
    }
}

fn take_child_stdin(child: &mut Child) -> std::io::Result<ChildStdin> {
    child.stdin.take().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::BrokenPipe,
            "PowerShell parser child did not expose stdin",
        )
    })
}

fn take_child_stdout(child: &mut Child) -> std::io::Result<BufReader<ChildStdout>> {
    child.stdout.take().map(BufReader::new).ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::BrokenPipe,
            "PowerShell parser child did not expose stdout",
        )
    })
}

#[derive(Default)]
struct RequestFrame(Vec<u8>);

impl Write for RequestFrame {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_FRAME_BYTES - self.0.len() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "PowerShell parser request exceeded frame limit",
            ));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialize_request(request: &PowershellParserRequest<'_>) -> std::io::Result<Vec<u8>> {
    let mut frame = RequestFrame::default();
    serde_json::to_writer(&mut frame, request).map_err(|error| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("failed to serialize PowerShell parser request: {error}"),
        )
    })?;
    frame.0.push(b'\n');
    Ok(frame.0)
}

fn deserialize_response(response_line: &[u8]) -> std::io::Result<PowershellParserResponse> {
    serde_json::from_slice(response_line).map_err(|error| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("failed to parse PowerShell parser response: {error}"),
        )
    })
}

#[derive(Serialize)]
struct PowershellParserRequest<'a> {
    id: u64,
    #[serde(flatten)]
    body: ParserRequestBody<'a>,
}

#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum ParserRequestBody<'a> {
    Syntax { payload: String },
    Resolve {
        command_name: &'a str,
        native_argument_mode: &'a str,
        powershell_version: &'a str,
        resolution: &'a PowershellResolutionState,
    },
}

// Keep the wire field string-only. Unknown strings are failed syntax results,
// but an unexpected resolution response is a transport error.
#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(from = "String")]
enum ParserStatus {
    Ok,
    Unsupported,
    ParseErrors,
    ParseFailed,
    Resolved,
    Unknown,
}

impl From<String> for ParserStatus {
    fn from(status: String) -> Self {
        match status.as_str() {
            "ok" => Self::Ok,
            "unsupported" => Self::Unsupported,
            "parse_errors" => Self::ParseErrors,
            "parse_failed" => Self::ParseFailed,
            "resolved" => Self::Resolved,
            _ => Self::Unknown,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PowershellParserResponse {
    id: u64,
    status: ParserStatus,
    commands: Option<Vec<Vec<String>>>,
    #[serde(default)]
    standalone_command: bool,
    direct_argv: Option<Vec<String>>,
    #[serde(default)]
    inspection_argv: Option<Vec<String>>,
    validation_argv: Option<Vec<String>>,
    native_argument_mode: Option<String>,
    powershell_version: Option<String>,
    resolved_application: Option<String>,
    syntax_error: Option<String>,
}

impl PowershellParserResponse {
    fn into_outcome(self) -> PowershellParseOutcome {
        match self.status {
            ParserStatus::Ok => self
                .commands
                .filter(|commands| {
                    !commands.is_empty()
                        && commands
                            .iter()
                            .all(|cmd| !cmd.is_empty() && !cmd[0].is_empty())
                })
                .map(|commands| {
                    let modern_argv = self.native_argument_mode.zip(self.powershell_version)
                        .filter(|(mode, version)| {
                            matches!(mode.as_str(), "Standard" | "Windows")
                                && version.split('.').next() == Some("7")
                        });
                    let inspection_argv = self.inspection_argv.filter(|argv| {
                        self.standalone_command
                            && commands.len() == 1
                            && !argv.is_empty()
                            && !argv[0].is_empty()
                            && modern_argv.is_some()
                    });
                    let direct_argv = self
                        .direct_argv
                        .filter(|argv| !argv.is_empty() && !argv[0].is_empty())
                        .zip(modern_argv)
                        .map(|(argv, (native_argument_mode, powershell_version))| {
                            PowershellDirectArgvCandidate {
                                argv,
                                native_argument_mode,
                                powershell_version,
                            }
                        });
                    PowershellParseOutcome::Analysis(PowershellParseAnalysis {
                        commands,
                        direct_argv,
                        inspection_argv,
                        resolved_application: None,
                    })
                })
                .unwrap_or_else(|| {
                    PowershellParseOutcome::Unsupported(PossiblePowershellCommands::default())
                }),
            ParserStatus::Unsupported => PowershellParseOutcome::Unsupported(PossiblePowershellCommands {
                commands: self.commands.unwrap_or_default(),
                validation_argv: self.validation_argv,
            }),
            ParserStatus::ParseErrors => {
                PowershellParseOutcome::SyntaxError(self.syntax_error.unwrap_or_default())
            }
            ParserStatus::ParseFailed | ParserStatus::Unknown | ParserStatus::Resolved => {
                PowershellParseOutcome::Failed
            }
        }
    }
}

// Bound the sum of live, launching and retired children. A killed child
// keeps its slot until an exit observation, so repeated timeouts cannot create
// an unbounded number of process handles or blocked pipe workers.
const MAX_PARSER_CHILDREN: usize = 2 * (MAX_SPARE_PARSERS + 1) + 2;
static PARSER_CHILDREN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static RETIRED_PARSER_CHILDREN: Mutex<Vec<ManagedParserChild>> = Mutex::new(Vec::new());

struct ParserChildSlot;

impl ParserChildSlot {
    fn try_acquire() -> std::io::Result<Self> {
        let mut retired = RETIRED_PARSER_CHILDREN
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        retired.retain_mut(|process| !matches!(process.child.try_wait(), Ok(Some(_))));
        use std::sync::atomic::Ordering::Relaxed;
        PARSER_CHILDREN
            .try_update(Relaxed, Relaxed, |active| {
                (active < MAX_PARSER_CHILDREN).then_some(active + 1)
            })
            .map(|_| Self)
            .map_err(|_| {
                std::io::Error::new(
                    ErrorKind::WouldBlock,
                    "PowerShell parser child capacity is exhausted",
                )
            })
    }
}

impl Drop for ParserChildSlot {
    fn drop(&mut self) {
        PARSER_CHILDREN.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

struct ManagedParserChild {
    child: Child,
    // Dropped only when spawning fails or exit has been observed.
    _slot: ParserChildSlot,
}

fn kill_child(child: &mut Option<ManagedParserChild>) {
    let Some(mut process) = child.take() else {
        return;
    };
    if matches!(process.child.try_wait(), Ok(Some(_))) {
        return;
    }
    drop(process.child.stdin.take());
    drop(process.child.stdout.take());
    let _ = process.child.kill();
    if !matches!(process.child.try_wait(), Ok(Some(_))) {
        // Do not wait or create a reaper thread on the request path. New
        // admitted launches collect exited children with nonblocking waits.
        RETIRED_PARSER_CHILDREN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(process);
    }
}
