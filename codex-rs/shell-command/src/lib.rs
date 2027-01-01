//! Command parsing and safety utilities shared across Codex crates.

pub mod shell_detect;

pub mod bash;
pub mod cmd_lexer;
pub(crate) mod command_safety;
pub mod git;
pub mod launch;
pub mod parse_command;
pub mod powershell;
mod quoting;
mod script_commands;

pub use command_safety::is_dangerous_command;
pub use command_safety::is_safe_command;
pub use command_safety::PowershellAnalysisScope;
pub use command_safety::powershell_brace_lists;
pub use command_safety::powershell_command_syntax_error;
pub use command_safety::prewarm_powershell_parser;
pub use quoting::escape_powershell_single_quoted;
pub use quoting::quote_windows_arg;
