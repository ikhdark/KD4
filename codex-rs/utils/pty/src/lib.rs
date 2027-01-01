//! Declaring the crate's modules and exporting their items.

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

mod win;

mod windows_environment;

mod windows_input;
mod windows_command_line;
pub use windows_command_line::configure_windows_command_args;
pub use windows_command_line::windows_cmd_payload_index;

pub const DEFAULT_OUTPUT_BYTES_CAP: usize = 1024 * 1024;
pub use stdin::MAX_STDIN_CHUNK_BYTES;
pub use stdin::StdinPayload;
pub use stdin::StdinSendError;
pub use stdin::StdinSender;
pub use stdin::stdin_channel;
pub use stdin::stdin_chunk_too_large;

pub use launch::NativeLaunch;
pub use launch::creation_error_kind;
pub use managed_process::ManagedRootAdmissionReclaimerGuard;
pub use managed_process::ManagedRootProcess;
pub use managed_process::ManagedRootReclaimFuture;
pub use managed_process::ManagedRootReclaimHook;
pub use managed_process::WINDOWS_CREATE_SUSPENDED;
pub use managed_process::WINDOWS_PROCESS_OPERATION_TIMEOUT;
pub use managed_process::install_managed_root_admission_reclaimer;
pub use process::OutputCapture;
pub use process::TREE_SHUTDOWN_UNCONFIRMED;
pub use process::ProcessResources;
pub use process::TreeActivity;
pub use process::only_printed;
/// Handle for interacting with a spawned process (PTY or pipe).
pub use process::ProcessHandle;
/// Bundle of process handles plus split output and exit receivers returned by spawn helpers.
pub use process::SpawnedProcess;
pub use process::StdinCloseReceipt;
pub use process::StdinCloseResult;
pub use process::SystemMemory;
pub use process::TERMINAL_HALF_CLOSE_REFUSED;
/// Terminal size in character cells used for PTY spawn and resize operations.
pub use process::TerminalSize;
pub use win::JobCustodyDiagnostic;
pub use win::JobCustodyPhase;
pub use win::JobObject;
pub use win::JobPrograms;
pub use win::ProcessDetails;
pub use win::StartedProgram;
pub use win::set_job_custody_sink;

pub use windows_input::WindowsTtyInputNormalizer;
