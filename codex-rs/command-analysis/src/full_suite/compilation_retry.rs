//! Owns whether a compilation retry has the same inputs.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Default)]
pub(super) struct CompilationChanges {
    pub(super) revision: u64,
    pub(super) paths: HashMap<String, HashMap<PathBuf, u64>>,
}

impl CompilationChanges {
    pub(super) fn latest_reuse_edit(&self, inputs: &CompilationInputs) -> Option<u64> {
        let environment = inputs.reuse_environment.as_ref()?;
        let Some(edits) = self.paths.get(environment) else { return Some(0); };
        Some(if edits.len() <= inputs.fingerprints.len() {
            edits.iter().filter(|(path, _)| inputs.fingerprints.contains_key(*path))
                .map(|(_, revision)| *revision).max().unwrap_or(0)
        } else {
            inputs.fingerprints.keys().filter_map(|path| edits.get(path).copied())
                .max().unwrap_or(0)
        })
    }
}

/// Positive input evidence, deliberately independent of observation epochs.
/// Kept inside the existing opaque checkpoint revision string.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct CompilationInputs {
    pub(super) compilation_inputs_v1: String,
    pub(super) edit_revision: u64,
    /// An open graph may later name paths edited before this observation.
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    pub(super) observed_through: u64,
    /// Latest exact edit to an input whose path cannot be a JSON string.
    #[serde(default)]
    pub(super) non_unicode_edit_revision: u64,
    /// Latest exact edit of a named input omitted by the fingerprint read budget or an I/O error.
    #[serde(default, skip_serializing_if = "is_zero_revision")]
    pub(super) unfingerprinted_edit_revision: u64,
    pub(super) fingerprints: Arc<BTreeMap<PathBuf, String>>,
    #[serde(default)]
    pub(super) closed_inputs: bool,
    /// Set only by the validation owner after proving dependency closure and
    /// binding the exact command, toolchain, configuration and environment.
    #[serde(default)]
    pub(super) reuse_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reuse_environment: Option<String>,
    #[serde(default)]
    pub(super) command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) retry_checkpoint: Option<CompilationRetryCheckpoint>,
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CompilationRetryCheckpoint {
    ConfirmedInterruption {
        command: Vec<String>,
        #[serde(default)]
        tracks_typescript: bool,
    },
    RetryAdmitted,
}

pub(super) fn revision_with_retry_checkpoint(
    revision: &str,
    checkpoint: &CompilationRetryCheckpoint,
) -> Option<String> {
    // Keep the existing opaque checkpoint tuple and leave fingerprint bytes
    // intact, rather than serializing the parsed input map again.
    let inputs = revision.strip_suffix('}')?;
    let retry = serde_json::to_string(checkpoint).ok()?;
    Some(format!(r#"{inputs},"retry_checkpoint":{retry}}}"#))
}

#[derive(Debug)]
pub(super) enum CompilationRetry {
    Ineligible,
    Original(Vec<String>),
    ConfirmedInterruption { command: Vec<String>, tracks_typescript: bool },
}

fn is_zero_revision(revision: &impl PartialEq<u64>) -> bool { *revision == 0 }

// The current selection contains the normalized policy leaves. With observed
// named inputs the owner already matched the singleton to the literal launch.
// Do not reparse checkpointed shell text, especially during session restore.
fn selected_typescript_launch(selection: &str) -> bool {
    let Ok((_, leaves)) = serde_json::from_str::<(serde::de::IgnoredAny, String)>(selection)
        else { return false; };
    let Ok([leaf]) = serde_json::from_str::<[Vec<String>; 1]>(&leaves) else { return false; };
    crate::validation::is_typescript_launch(&leaf)
}

pub(super) fn same_compilation_retry_inputs(
    previous: &CompilationInputs, current: &CompilationInputs, tracks_typescript: bool, selection: &str,
) -> bool {
    // The path edit map is session-local; its checkpoint clock can reset per
    // path on resume. Require the same observed fingerprints and no newer
    // exact edit, rather than treating the missing in-memory clock as a change.
    current.edit_revision <= previous.edit_revision
        && current.compilation_inputs_v1 == previous.compilation_inputs_v1
        // Older TypeScript checkpoints had no named operands. New observations
        // alone prove neither a repair nor success. Preserve only the original
        // owner's single interruption retry, never relax an observed fingerprint.
        && ((current.fingerprints == previous.fingerprints && current.closed_inputs == previous.closed_inputs)
            || (!tracks_typescript && !previous.closed_inputs && previous.fingerprints.is_empty()
                && !current.fingerprints.is_empty() && selected_typescript_launch(selection)))
        && current.reuse_context == previous.reuse_context
        && current.reuse_environment == previous.reuse_environment
        && current.command == previous.command
}

pub(super) fn compilation_inputs_changed(previous: Option<&CompilationInputs>, current: Option<&CompilationInputs>) -> bool {
    let Some(current) = current else { return false; };
    let Some(previous) = previous else {
        // A legacy epoch-only checkpoint has no source baseline. Only a new
        // exact edit observed by this budget can establish repair inputs.
        return current.edit_revision > 0;
    };
    if current.compilation_inputs_v1 == previous.compilation_inputs_v1
        && current.closed_inputs && previous.closed_inputs {
        return current.fingerprints != previous.fingerprints
            || current.edit_revision > previous.edit_revision;
    }
    // Matching serializable fingerprints cannot disprove a fresh exact edit
    // to an input whose path was omitted from the checkpoint.
    let baseline = previous.edit_revision.max(previous.observed_through);
    if current.non_unicode_edit_revision.max(current.unfingerprinted_edit_revision) > baseline {
        return true;
    }
    if current.compilation_inputs_v1 == previous.compilation_inputs_v1
        && !current.fingerprints.is_empty() && current.fingerprints == previous.fingerprints {
        return false;
    }
    current.compilation_inputs_v1 != previous.compilation_inputs_v1
        || current.edit_revision > baseline
        || current.fingerprints.iter().any(|(path, fingerprint)|
            previous.fingerprints.get(path).is_some_and(|before| before != fingerprint))
}
