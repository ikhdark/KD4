//! The events a patch and a command publish about themselves.

mod command;
mod command_effects;
mod patch;
mod turn_diff;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

pub(crate) use command::CommandEvents;
pub(crate) use command::CommandResult;
pub(crate) use command::parse_command_for_path_uri;
pub(crate) use patch::PatchEvents;

pub(crate) fn execution_error(error: &impl std::fmt::Display) -> String {
    format!("execution error: {error}")
}

#[derive(Clone, Copy)]
pub(crate) struct ToolEventCtx<'a> {
    pub session: &'a Session,
    pub turn: &'a TurnContext,
    pub call_id: &'a str,
    pub turn_diff_tracker: Option<&'a SharedTurnDiffTracker>,
}
