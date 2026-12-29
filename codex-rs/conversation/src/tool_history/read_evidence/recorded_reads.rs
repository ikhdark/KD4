//! Owns which file contents the recorded read_file calls of a session returned.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use codex_protocol::models::ResponseItem;

use super::super::SourceDependencyV1;
use super::super::ToolHistoryState;
use super::super::canonical_model_visible_output_text;
use super::super::source_dependency_overlaps;
use super::super::source_locator_key;
use super::super::textual_output_body;

/// One content that a read returned for a path.
pub struct RecordedRead {
    pub source_sha256: String,
    /// Hash of the retained text; differs from the source hash when that is a decoded form.
    pub canonical_sha256: String,
    /// Whether the record names its environment and file.
    pub attributed: bool,
    /// Place in the session's order of observations. Absent when it was not recorded.
    pub observed: Option<usize>,
}

impl ToolHistoryState {
    /// The recorded contents of `path`, newest first. This neither reads the file nor shows
    /// what the model still sees.
    pub fn recorded_reads(&self, path: &Path, items: &[ResponseItem]) -> Vec<RecordedRead> {
        let requested = SourceDependencyV1::new(path, false).path;
        let order = self
            .observation_order
            .iter()
            .enumerate()
            .map(|(index, call)| (call.as_str(), index))
            .collect::<BTreeMap<_, _>>();
        // A later source of the same call replaces the earlier one.
        let mut outputs = BTreeMap::new();
        for candidate in self
            .candidates
            .values()
            .filter(|candidate| candidate.tool_identity == "read_file")
        {
            outputs.insert(
                candidate.call_id.clone(),
                (
                    Cow::Borrowed(candidate.bounded_model_output.as_str()),
                    &candidate.source_dependencies,
                ),
            );
        }
        for item in items {
            if let Some((call, body)) = textual_output_body(item)
                && let Some(observation) = self.workspace_evidence.get(call)
                && observation.successful
                && let Some(output) = canonical_model_visible_output_text(body)
            {
                outputs.insert(call.to_string(), (output, &observation.source_dependencies));
            }
        }
        for (call, nested) in self
            .code_mode_nested_evidence
            .values()
            .flat_map(|calls| calls.iter())
        {
            if nested.observation.successful {
                outputs.insert(
                    call.clone(),
                    (
                        Cow::Borrowed(nested.output.as_str()),
                        &nested.observation.source_dependencies,
                    ),
                );
            }
        }
        let mut reads = outputs
            .iter()
            // An output without recorded sources can still name this path.
            .filter(|(_, (_, dependencies))| {
                dependencies.is_empty()
                    || dependencies
                        .iter()
                        .any(|dependency| source_dependency_overlaps(dependency, &requested))
            })
            .filter_map(|(call, (output, _))| {
                let value = serde_json::from_str::<serde_json::Value>(output).ok()?;
                let source = SourceDependencyV1::new(Path::new(value["path"].as_str()?), false).path;
                if source_locator_key(&source) != source_locator_key(&requested) {
                    return None;
                }
                let source_sha256 = value["source_sha256"].as_str()?;
                // Without the size of its retained text a record is not a snapshot of the file.
                value["canonical_bytes"].as_u64()?;
                Some(RecordedRead {
                    source_sha256: source_sha256.to_owned(),
                    canonical_sha256: value["canonical_sha256"]
                        .as_str()
                        .unwrap_or(source_sha256)
                        .to_owned(),
                    attributed: value["environment_id"].is_string() && value["canonical_uri"].is_string(),
                    observed: order.get(call.as_str()).copied(),
                })
            })
            .collect::<Vec<_>>();
        reads.sort_by_key(|read| std::cmp::Reverse(read.observed));
        reads
    }
}
