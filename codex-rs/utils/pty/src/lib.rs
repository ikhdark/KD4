//! Declaring the crate's modules and exporting their items.

#[cfg(not(windows))]
compile_error!("KD4 process execution requires Windows");

#[cfg(windows)]
pub mod captured_command;
mod launch;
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
mod windows_command_line;
#[cfg(windows)]
pub use windows_command_line::configure_windows_command_args;
#[cfg(windows)]
pub use windows_command_line::windows_cmd_payload_index;

pub const DEFAULT_OUTPUT_BYTES_CAP: usize = 1024 * 1024;
pub use stdin::MAX_STDIN_CHUNK_BYTES;
pub use stdin::StdinPayload;
pub use stdin::StdinSendError;
pub use stdin::StdinSender;
pub use stdin::stdin_channel;
pub use stdin::stdin_chunk_too_large;

pub use launch::NativeLaunch;
#[cfg(windows)]
pub use launch::creation_error_kind;
pub use managed_process::ManagedRootAdmissionReclaimerGuard;
pub use managed_process::ManagedRootProcess;
pub use managed_process::ManagedRootReclaimFuture;
pub use managed_process::ManagedRootReclaimHook;
#[cfg(windows)]
pub use managed_process::WINDOWS_CREATE_SUSPENDED;
#[cfg(windows)]
pub use managed_process::WINDOWS_PROCESS_OPERATION_TIMEOUT;
pub use managed_process::install_managed_root_admission_reclaimer;
pub use process::OutputCapture;
pub use process::TREE_SHUTDOWN_UNCONFIRMED;
pub use process::ProcessResources;
pub use process::only_printed;
/// Handle for interacting with a spawned process (PTY or pipe).
pub use process::ProcessHandle;
/// Process signal supported by spawned-process handles.
pub use process::ProcessSignal;
/// Bundle of process handles plus split output and exit receivers returned by spawn helpers.
pub use process::SpawnedProcess;
pub use process::StdinCloseReceipt;
pub use process::StdinCloseResult;
pub use process::TERMINAL_HALF_CLOSE_REFUSED;
/// Terminal size in character cells used for PTY spawn and resize operations.
pub use process::TerminalSize;
#[cfg(windows)]
pub use win::JobCustodyDiagnostic;
#[cfg(windows)]
pub use win::JobCustodyPhase;
#[cfg(windows)]
pub use win::JobObject;
#[cfg(windows)]
pub use win::set_job_custody_sink;

#[cfg(windows)]
pub use windows_input::WindowsTtyInputNormalizer;
