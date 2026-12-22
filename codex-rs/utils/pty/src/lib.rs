#[cfg(not(windows))]
compile_error!("KD4 process execution requires Windows");

mod managed_process;
pub mod environment_receipt;
pub mod pipe;
mod process;
mod stdin;
pub mod process_group;
pub mod process_observation;
pub mod pty;

#[cfg(windows)]
mod win;

#[cfg(windows)]
mod windows_environment;

#[cfg(windows)]
mod windows_input;

pub const DEFAULT_OUTPUT_BYTES_CAP: usize = 1024 * 1024;
pub use stdin::MAX_STDIN_CHUNK_BYTES;
pub use stdin::StdinPayload;
pub use stdin::StdinSendError;
pub use stdin::StdinSender;
pub use stdin::stdin_channel;

pub use managed_process::ManagedRootAdmissionReclaimerGuard;
pub use managed_process::ManagedRootProcess;
pub use managed_process::ManagedRootReclaimFuture;
pub use managed_process::ManagedRootReclaimHook;
#[cfg(windows)]
pub use managed_process::WINDOWS_CREATE_SUSPENDED;
#[cfg(windows)]
pub use managed_process::WINDOWS_PROCESS_OPERATION_TIMEOUT;
pub use managed_process::install_managed_root_admission_reclaimer;
#[cfg(windows)]
pub use managed_process::run_windows_process_operation;
/// Spawn a non-interactive process using regular pipes for stdin/stdout/stderr.
pub use pipe::spawn_process as spawn_pipe_process;
/// Spawn a non-interactive process using regular pipes, but close stdin immediately.
pub use pipe::spawn_process_no_stdin as spawn_pipe_process_no_stdin;
pub use process::MAX_PROCESS_DRIVER_FRAME_BYTES;
pub use process::OutputCapture;
/// Driver-backed process adapter used by integrations with their own process transport.
pub use process::ProcessDriver;
/// Handle for interacting with a spawned process (PTY or pipe).
pub use process::ProcessHandle;
pub use process::ProcessOutputReceiver;
/// Process signal supported by spawned-process handles.
pub use process::ProcessSignal;
/// Bundle of process handles plus split output and exit receivers returned by spawn helpers.
pub use process::SpawnedProcess;
pub use process::StdinCloseReceipt;
pub use process::StdinCloseResult;
/// Terminal size in character cells used for PTY spawn and resize operations.
pub use process::TerminalSize;
/// Combine stdout/stderr into lossy broadcast output; use split receivers for exact delivery.
pub use process::combine_output_receivers;
/// Adapt an externally-driven process into the standard spawned-process handle.
pub use process::spawn_from_driver;
pub use process::spawn_from_driver_with_eof;
/// Backwards-compatible alias for ProcessHandle.
pub type ExecCommandSession = ProcessHandle;
/// Backwards-compatible alias for SpawnedProcess.
pub type SpawnedPty = SpawnedProcess;
/// Spawn a process attached to a PTY for interactive use.
pub use pty::spawn_process as spawn_pty_process;

#[cfg(windows)]
pub use win::JobCustodyDiagnostic;
#[cfg(windows)]
pub use win::JobCustodyPhase;
#[cfg(windows)]
pub use win::JobObject;
#[cfg(windows)]
pub use win::set_job_custody_sink;

#[cfg(windows)]
pub use win::PsuedoCon;

#[cfg(windows)]
pub use win::conpty::RawConPty;

#[cfg(windows)]
pub use windows_input::WindowsTtyInputNormalizer;

/// Adds Windows process arguments without applying MSVCRT escaping to a
/// `cmd.exe /c` or `cmd.exe /k` script. CMD uses its own quoting rules, so
/// a single final script argument is appended as one raw, outer-quoted tail.
#[cfg(windows)]
pub fn configure_windows_command_args<S>(
    command: &mut std::process::Command,
    program: &std::ffi::OsStr,
    args: &[S],
) where
    S: AsRef<std::ffi::OsStr>,
{
    use std::os::windows::process::CommandExt;

    let Some(payload_index) = windows_cmd_payload_index(program, args) else {
        command.args(args.iter().map(AsRef::as_ref));
        return;
    };

    command.args(args[..payload_index].iter().map(AsRef::as_ref));
    let mut payload = std::ffi::OsString::from("\"");
    payload.push(args[payload_index].as_ref());
    payload.push("\"");
    command.raw_arg(payload);
}

/// Returns the script index for a standalone CMD command switch followed by
/// exactly one final argument. Other shapes use normal argument handling; a
/// later switch-shaped script token cannot start another command boundary.
#[cfg(windows)]
pub fn windows_cmd_payload_index<S>(program: &std::ffi::OsStr, args: &[S]) -> Option<usize>
where
    S: AsRef<std::ffi::OsStr>,
{
    let executable = std::path::Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy();
    if !executable.eq_ignore_ascii_case("cmd") && !executable.eq_ignore_ascii_case("cmd.exe") {
        return None;
    }

    let command_switch = args.iter().position(|arg| {
        let arg = arg.as_ref();
        arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k")
    })?;
    let payload_index = command_switch + 1;
    (payload_index + 1 == args.len()).then_some(payload_index)
}
