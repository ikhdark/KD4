//! Owns the stored form of a command whose stdout equals its aggregated output.

use codex_protocol::ThreadId;
use codex_protocol::protocol::DiagnosticOrigin;

const STDOUT_ALIAS_KEY: &str = "stdout_from_aggregated_output";

pub(super) fn stdout_alias_saves_bytes(stdout: &str) -> bool {
    // Key quotes, colons and separators cost the same. Compare the compact JSON
    // field with the alias's literal true, counting escapes only near the cutoff.
    const ALIAS_OVERHEAD: usize =
        STDOUT_ALIAS_KEY.len() + "true".len() - "stdout".len() - "\"\"".len();
    stdout.len() > ALIAS_OVERHEAD
        || stdout
            .bytes()
            .map(|byte| match byte {
                b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 2,
                0..=0x1f => 6,
                _ => 1,
            })
            .sum::<usize>()
            > ALIAS_OVERHEAD
}

// Only the rollout writer substitutes the alias. Keep the aggregate and the
// canonical event unchanged for raw capture, typed readers and live consumers.
#[derive(serde::Serialize)]
pub(super) struct AliasedCommandLine<'a> {
    pub(super) timestamp: &'a str,
    pub(super) format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) diagnostic_origin: Option<&'a DiagnosticOrigin>,
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) payload: AliasedCommandCompletion<'a>,
}

#[derive(serde::Serialize)]
pub(super) struct AliasedCommandCompletion<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) thread_id: &'a ThreadId,
    pub(super) turn_id: &'a str,
    pub(super) item: CommandWithStdoutAlias<'a>,
    pub(super) completed_at_ms: i64,
}

pub(super) struct CommandWithStdoutAlias<'a> {
    pub(super) command: &'a codex_protocol::items::CommandExecutionItem,
}

impl serde::Serialize for CommandWithStdoutAlias<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use codex_protocol::items::CommandExecutionItem;
        use serde::ser::SerializeMap;

        // Match the canonical fields exhaustively so new metadata must be
        // accounted for here. Only stdout is replaced; other fields are borrowed.
        let CommandExecutionItem {
            id,
            environment,
            output_metadata,
            process_id,
            parent_call_id,
            parent_cell_id,
            runtime_tool_call_id,
            execution_id,
            command,
            cwd,
            parsed_cmd,
            source,
            interaction_input,
            status,
            stdout: _,
            stderr,
            aggregated_output,
            exit_code,
            duration,
            formatted_output,
        } = self.command;
        let mut item = serializer.serialize_map(None)?;
        item.serialize_entry("type", "CommandExecution")?;
        item.serialize_entry(STDOUT_ALIAS_KEY, &true)?;

        macro_rules! fields {
            ($($required:ident),*; $($optional:ident),* $(,)?) => {
                $(item.serialize_entry(stringify!($required), $required)?;)*
                $(if let Some(value) = $optional {
                    item.serialize_entry(stringify!($optional), value)?;
                })*
            };
        }
        fields!(
            id, command, cwd, parsed_cmd, source, status;
            environment, output_metadata, process_id, parent_call_id, parent_cell_id,
            runtime_tool_call_id, execution_id, interaction_input, stderr, aggregated_output,
            exit_code, duration, formatted_output,
        );
        item.end()
    }
}
