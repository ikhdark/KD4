//! Owns which retained results only repeat what the cell output already shows.

use std::collections::BTreeMap;

use codex_protocol::models::FunctionCallOutputContentItem;

use crate::tools::code_mode::nested_results::nested_result_already_emitted;
use crate::tools::code_mode::nested_results::nested_result_content_items;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;

use super::code_mode_text_content;

pub(super) struct RepeatedResults {
    emitted: String,
    printed_read_duplicates: Vec<(usize, String, String)>,
    /// Positions of items that may be left out of a packet shown whole.
    covered_indices: Vec<usize>,
}

pub(super) fn append_nested_results(
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_presentations: &BTreeMap<usize, (String, bool)>,
    reported_failure: Option<usize>,
    script_error: Option<&str>,
    covered_commands: &[usize],
) -> RepeatedResults {
    // An uncaught nested rejection is rethrown as the script error, which
    // already carries its complete message; the retained copy only repeats it.
    // So does a copy of a result the script printed before it failed.
    let emitted = if nested_results.is_empty() {
        String::new()
    } else {
        code_mode_text_content(content_items)
    };
    let nested_results = nested_results
        .into_iter()
        .filter(|result| !result.failed || reported_failure != Some(result.ordinal))
        // Structured outlines require the complete delivered projection below;
        // their bounded diagnostic prefix cannot establish result identity.
        .filter(|result| result.printed_read_projection.is_some()
            || (result.failed && result.output_truncated && result.output_fingerprints.is_empty())
            || !nested_result_already_emitted(result, &emitted))
        // A script can throw the output of a failed command as its own error.
        .filter(|result| !result.failed || result.output_fingerprints.is_empty()
            || !script_error.is_some_and(|error| nested_result_already_emitted(result, error)))
        .collect::<Vec<_>>();
    // Only the host's diagnostic is redundant. A script can print the same
    // JSON itself, so keep its item and remember the host position separately.
    let printed_read_duplicates = nested_results.iter().enumerate().filter_map(|(offset, result)| {
        let projection = result.printed_read_projection.as_ref()?;
        if !content_items.iter().any(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text } if text == projection))
        {
            return None;
        }
        let item = nested_result_content_items(vec![result.clone()], nested_presentations)
            .into_iter().next()?;
        match item {
            FunctionCallOutputContentItem::InputText { text } => {
                Some((content_items.len() + offset, projection.clone(), text))
            }
            _ => None,
        }
    }).collect::<Vec<_>>();
    let covered_indices = nested_results.iter().enumerate()
        .filter(|(_, result)| covered_commands.contains(&result.ordinal))
        .map(|(index, _)| content_items.len() + index)
        .chain(printed_read_duplicates.iter().map(|(index, _, _)| *index))
        .collect::<Vec<_>>();
    content_items.extend(nested_result_content_items(nested_results, nested_presentations));
    RepeatedResults { emitted, printed_read_duplicates, covered_indices }
}

impl RepeatedResults {
    pub(super) fn covers_any(&self) -> bool {
        !self.covered_indices.is_empty()
    }

    /// The diagnostic was inserted after the positions were recorded.
    pub(super) fn shift_past_diagnostic(&mut self, diagnostic_index: Option<usize>) {
        let covered_indices = &mut self.covered_indices;
        if !covered_indices.is_empty() {
            for index in covered_indices.iter_mut() {
                *index += usize::from(diagnostic_index.is_some_and(|d| d <= *index));
            }
            covered_indices.sort_unstable();
            covered_indices.dedup();
        }
    }

    pub(super) fn remove_covered(
        &self,
        body: &mut Vec<FunctionCallOutputContentItem>,
        canonical_content_items: &[FunctionCallOutputContentItem],
    ) {
        for &index in self.covered_indices.iter().rev() {
            if body.get(index).is_some_and(|item| canonical_content_items.get(index) == Some(item)) {
                body.remove(index);
            }
        }
    }

    pub(super) fn remove_printed_reads(&self, content_items: &mut Vec<FunctionCallOutputContentItem>) {
        for (_, projection, diagnostic) in &self.printed_read_duplicates {
            if projection != diagnostic
                && content_items.iter().any(|item| matches!(item,
                    FunctionCallOutputContentItem::InputText { text } if text == projection))
                && let Some(index) = content_items.iter().rposition(|item| matches!(item,
                    FunctionCallOutputContentItem::InputText { text } if text == diagnostic))
                && !self.emitted.contains(diagnostic)
            {
                content_items.remove(index);
            }
        }
    }
}
