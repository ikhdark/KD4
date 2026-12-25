//! Turn-level tool timing. `closure` pairs accepted executions with delivery and
//! persistence, `dispatch` records lifecycle snapshots from `tool_dispatch_trace`,
//! and `output` buffers projection costs for generation and snapshot boundaries.

pub(super) mod closure;
pub(super) mod dispatch;
mod first_action;
mod generation_concurrency;
pub(super) mod model_resumption;
mod model_visibility;
pub(super) mod output;
mod process_exit;
pub use first_action::tool_counts_as_useful_first_action;
pub(super) use first_action::ToolActionClass;
pub(super) use first_action::tool_action_class;

pub(super) const MAX_TOOL_CALL_TIMINGS: usize = 1_024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolCallTimingLineage<'a> {
    pub parent_call_id: Option<&'a str>,
    pub parent_cell_id: Option<&'a str>,
    pub runtime_tool_call_id: Option<&'a str>,
}
