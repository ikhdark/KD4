use std::time::Duration;

use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::UserShellCommand;

pub fn user_shell_command_record_item_from_formatted_output(
    command: &str,
    exit_code: i32,
    duration: Duration,
    output: String,
) -> ResponseItem {
    ContextualUserFragment::into(UserShellCommand::new(command, exit_code, duration, output))
}
