//! Owns the turn_context_contribution tag format.

pub fn turn_contribution_text(index: usize, text: &str) -> String {
    format!(
        "<turn_context_contribution index=\"{index}\">\nCurrent contribution for this source; replaces earlier values with the same index.\n{text}\n</turn_context_contribution>"
    )
}

pub fn turn_contribution_removal(index: usize) -> String {
    format!("<turn_context_contribution index=\"{index}\" state=\"removed\" />")
}
