//! Owns saving accepted instruction sources for a resumed thread.

use codex_extension_api::UserInstructions;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use crate::config::Config;
use crate::context::UserInstructions as ContextUserInstructions;
use super::InstructionEntry;
use super::InstructionProvenance;
use super::LoadedAgentsMd;
use super::PROJECT_DOC_OMISSION_PREFIX;
use super::RetainedProjectDoc;

pub(super) const PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES: usize = 1024;

#[derive(Serialize, Deserialize)]
struct AcceptedProjectSources {
    version: u8,
    active_cwd: PathUri,
    entries: Vec<InstructionEntry>,
    sources: Vec<RetainedProjectDoc>,
    environment_labels_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    aggregate_omission_notice: Option<String>,
}

impl LoadedAgentsMd {
    pub(crate) fn accepted_project_sources(
        &self,
        active_cwd: &PathUri,
        sources: &[RetainedProjectDoc],
    ) -> serde_json::Value {
        serde_json::to_value(AcceptedProjectSources {
            version: 1,
            active_cwd: active_cwd.clone(),
            entries: self
                .entries
                .iter()
                .filter(|entry| matches!(entry.provenance, InstructionProvenance::Project { .. }))
                .cloned()
                .collect(),
            sources: sources.to_vec(),
            environment_labels_required: self.environment_labels_required,
            aggregate_omission_notice: self.omission_notice().map(|entry| entry.contents.clone()),
        })
        .unwrap_or(serde_json::Value::Null)
    }

    pub(crate) fn restore_project_sources(
        value: &serde_json::Value,
        config: &Config,
        user_instructions: Option<UserInstructions>,
    ) -> Option<(Self, Vec<RetainedProjectDoc>)> {
        let saved: AcceptedProjectSources = serde_json::from_value(value.clone()).ok()?;
        if saved.version != 1
            || saved.active_cwd != PathUri::from_abs_path(&config.cwd)
            || saved
                .sources
                .iter()
                .map(|source| source.read.retained_data.len())
                .sum::<usize>()
                > config.project_doc_max_bytes
            || saved
                .entries
                .iter()
                .any(|entry| !matches!(entry.provenance, InstructionProvenance::Project { .. }))
        {
            return None;
        }
        let mut entries = saved.entries;
        if let Some(contents) = saved.aggregate_omission_notice
            && contents.starts_with(PROJECT_DOC_OMISSION_PREFIX)
            && ContextUserInstructions::escaped_text_len(&contents) <= PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES
        {
            entries.push(InstructionEntry {
                contents,
                provenance: InstructionProvenance::Internal,
            });
        }
        // The saved notice describes omitted instructions, but it does not
        // independently prove its artifact locator still works after restart.
        let loaded = Self {
            user_instructions,
            entries,
            environment_labels_required: saved.environment_labels_required,
        }.without_unverified_omission_receipts();
        Some((loaded, saved.sources))
    }
}
