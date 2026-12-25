//! Owns the repair of literal local read operands.

use std::path::Path;

use crate::command_shape::CommandInvocation;
use crate::command_syntax::matches_ignore_ascii_case;
use super::CommandPreflightOutcome;
use super::issue::CommandPreflightIssueCode;
use super::issue::json_string;
use super::lints::preflight_command_issue;
use super::sqlite;

/// Only normalize literal operands. The rewritten invocation still goes through
/// validation, permission checks and executable resolution at the launch owner.
pub(super) fn repair_local_read(
    invocation: &CommandInvocation,
    command: &[String],
    cwd: &Path,
    rg_configured: bool,
) -> Option<CommandPreflightOutcome> {
    let CommandInvocation::Argv { program, args } = invocation else {
        return None;
    };
    let (image, operands) = command.split_first()?;
    if image != program || operands != args {
        return None;
    }
    let (code, index, value, detail) = if matches_ignore_ascii_case(program, &["rg", "rg.exe"]) {
        let (index, path) = crate::command_search::rg_module_operand(command, cwd, rg_configured)?;
        let change = format!("{} -> {}", json_string(&command[index]), json_string(&path));
        (
            CommandPreflightIssueCode::RgRustModulePath,
            index - 1,
            path,
            change,
        )
    } else if matches_ignore_ascii_case(program, &["sqlite3", "sqlite3.exe"]) {
        let [mode, database, query] = args.as_slice() else {
            return None;
        };
        if mode != "-readonly" || database.is_empty() || database.starts_with('-') {
            return None;
        }
        let (query, change) = sqlite::qualify_order_by(query)?;
        (CommandPreflightIssueCode::SqliteOrderBy, 2, query, change)
    } else {
        return None;
    };
    let mut args = args.clone();
    args[index] = value;
    let repaired = CommandInvocation::Argv {
        program: program.clone(),
        args,
    };
    preflight_command_issue(&repaired.to_direct_argv()?).ok()?;
    Some(CommandPreflightOutcome {
        validation_invocations: vec![repaired.clone()],
        invocation: repaired,
        repair_notice: Some(format!(
            "Command preflight repaired a read operand ({}): {detail}",
            code.tool_error_kind()
        )),
        advisory: None,
    })
}
