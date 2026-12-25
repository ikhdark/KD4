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
mod write_stdin;

pub use exec_command::ExecCommandHandler;
pub(crate) use exec_command::ExecCommandHandlerOptions;
pub use write_stdin::WriteStdinHandler;

use failure_output::bounded_failure_read;
use failure_output::nested_failure_return_bound;
use failure_output::preserve_durability_failure_output;
use failure_output::retain_nested_failure_output;
pub(crate) use arguments::ExecCommandArgs;
pub(crate) use arguments::validate_exec_command_arguments;
pub(crate) use resolved_command::get_command;
pub(super) use observation_window::DEFAULT_WRITE_STDIN_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_EXEC_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS;
pub(super) use observation_window::NESTED_SEARCH_EXEC_YIELD_TIME_MS;
pub(super) use observation_window::default_exec_yield_time_ms;
use arguments::ExecCommandEnvironmentArgs;
use post_hook::post_unified_exec_tool_use_payload;
use post_hook::unified_exec_hook_name;
use repair_notice::append_notice;
