//! Owns what a print shows of command output that the script holds whole.

use codex_code_mode_protocol::PRINTED_OUTPUT_FIELD;
use codex_protocol::ToolName;
use serde_json::Value;

/// The output that a script holds, and the shorter text that stands for it in a print.
#[derive(Default)]
pub(super) struct PrintedOutputs(Vec<(String, String)>);

fn is_command(tool: &ToolName) -> bool {
    tool.namespace.is_none() && codex_code_mode_protocol::is_command_name(&tool.name)
}

impl PrintedOutputs {
    /// Takes the host's short text out of a command result before the script sees the result.
    pub(super) fn receive(&mut self, tool: &ToolName, result: &mut Value) {
        if !is_command(tool) {
            return;
        }
        let Some(Value::String(shown)) =
            result.as_object_mut().and_then(|fields| fields.remove(PRINTED_OUTPUT_FIELD))
        else {
            return;
        };
        if let Some(whole) = result["output"].as_str() {
            self.0.push((whole.to_string(), shown));
        }
    }

    /// Puts the short text back into a result that is about to be printed.
    pub(super) fn shorten_result(&self, tool: &ToolName, result: &mut Value) {
        if !is_command(tool) {
            return;
        }
        let Some(whole) = result["output"].as_str() else { return };
        if let Some((_, shown)) = self.0.iter().find(|(held, _)| held == whole) {
            result["output"] = shown.clone().into();
            result["output_reduced"] = true.into();
            result["current_chunk_display_complete"] = false.into();
            result["output_complete"] = false.into();
        }
    }

    /// Replaces whole outputs inside printed text, also where the text is JSON.
    pub(super) fn shorten_text(&self, mut text: String) -> String {
        for (whole, shown) in &self.0 {
            let whole = whole.trim();
            if whole.len() <= shown.len() || whole.len() > text.len() {
                continue;
            }
            if text.contains(whole) {
                text = text.replace(whole, shown);
                continue;
            }
            let quoted = Value::from(whole).to_string();
            let escaped = &quoted[1..quoted.len() - 1];
            if escaped.len() != whole.len() && text.contains(escaped) {
                let shown = Value::from(shown.as_str()).to_string();
                text = text.replace(escaped, &shown[1..shown.len() - 1]);
            }
        }
        text
    }
}