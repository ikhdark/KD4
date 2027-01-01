//! Holds the later effects of a script that does not check a command that failed.

use super::super::RuntimeState;

/// Longer sources keep the older behavior: their failed commands reject.
const MAX_SOURCE_BYTES: usize = 128 * 1024;

const HELD_CALL: &str = concat!(
    "and this script does not check that, so the call was not started. ",
    "If it does not depend on the command, run both with Promise.all; otherwise test done.ok before it.",
);

pub(in crate::runtime) struct CommandExits {
    source: Option<String>,
    /// The first command that failed unchecked.
    failed: Option<String>,
}

impl CommandExits {
    pub(in crate::runtime) fn new(source: &str) -> Self {
        Self { source: (source.len() <= MAX_SOURCE_BYTES).then(|| source.to_owned()), failed: None }
    }

    /// Why this native call does not start. Reads, and polls of commands that run, always do.
    pub(super) fn held(&self, tool: &str) -> Option<String> {
        let failed = self.failed.as_ref().filter(|_| matches!(tool, "exec_command" | "apply_patch"))?;
        Some(format!("{failed}, {HELD_CALL}"))
    }
}

/// The text of the running cell, or undefined if it is too long to look at.
pub(in crate::runtime) fn cell_source_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let source = scope.get_slot::<RuntimeState>().and_then(|state| state.command_exits.source.clone());
    if let Some(source) = source.and_then(|source| v8::String::new(scope, &source)) {
        retval.set(source.into());
    }
}

/// Called by the command helpers with the command and its exit code.
pub(in crate::runtime) fn hold_effects_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let command = args.get(0).to_rust_string_lossy(scope);
    let code = args.get(1).to_rust_string_lossy(scope);
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.command_exits.failed.get_or_insert(format!("`{command}` ended with exit code {code}"));
    }
}
