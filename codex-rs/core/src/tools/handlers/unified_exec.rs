//! Shared command contract and handler registrations. Launch and interaction
//! keep separate process lifecycles but share failure recovery and search diagnostics.

pub(super) mod arguments;
mod exec_command;
mod failure_output;
mod observation_window;
mod post_hook;
mod repair_notice;
mod resolved_command;
mod search_diagnostics;
pub(in crate::tools::handlers) mod search_follow_up;
mod write_stdin;

pub use exec_command::ExecCommandHandler;
pub(crate) use exec_command::ExecCommandHandlerOptions;
pub use write_stdin::WriteStdinHandler;
pub(crate) use write_stdin::is_build_wait_acknowledgement;

use failure_output::nested_failure_return_bound;
pub(crate) use arguments::ExecCommandArgs;
pub(crate) use arguments::validate_exec_command_arguments;
pub(super) use observation_window::DEFAULT_WRITE_STDIN_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_EXEC_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_SEARCH_EXEC_YIELD_TIME_MS;
use arguments::ExecCommandEnvironmentArgs;
use post_hook::post_unified_exec_tool_use_payload;
use post_hook::unified_exec_hook_name;
use repair_notice::append_notice;
