//! `command/exec` and `process/spawn` share session limits and native I/O helpers.
//! Their control paths detach on disconnect; the run tasks retain the reservations.

#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod admission;
mod command_exec;
mod command_exec_processor;
mod controls;
mod environment;
mod native_process;
mod output;
mod process_exec_processor;
mod publication;
mod sessions;
mod stdin;

pub use admission::COMMAND_EMPTY;
pub use command_exec_processor::CommandExecRequestProcessor;
pub use process_exec_processor::ProcessExecRequestProcessor;
