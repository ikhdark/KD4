//! Owns the developer notice about AGENTS.md freshness.

use sha2::Digest;
use std::borrow::Cow;
use sha2::Sha256;

use crate::instruction_snapshot::AgentsMdFreshness;
use crate::instruction_snapshot::instruction_recovery;
use super::AgentsMdSnapshot;
use super::AgentsMdState;
use super::instruction_body;

const NOT_A_REMOVAL: &str =
    "This is not an instruction removal. Previously accepted instructions retain";

const NO_RETRY: &str = "No automatic retry is requested.";
const TARGETED_RECOVERY: &str = concat!(
    "Before working in an unverified scope, read known missing files or ranges; ",
    "if paths are unknown, check only the affected scope for applicable instruction files.",
);

pub(super) const GLOBAL_SUPERSESSION_NOTICE: &str = "The current host/global snapshot supersedes any global instructions in the retained aggregate, including when the current snapshot supplies no global instructions. Retained project restrictions keep their original scope.";

pub(super) fn observation_text(snapshot: &AgentsMdSnapshot) -> String {
    let (open, close) = AgentsMdState::OBSERVATION_MARKERS;
    if snapshot.text.is_none() && snapshot.freshness == AgentsMdFreshness::Refreshed {
        const EMPTY_SNAPSHOT: &str = concat!(
            "The current harness AGENTS.md snapshot supplies no instructions. ",
            "This is an observed empty snapshot, not a missing discovery result. ",
            "It does not cover nested directories.",
        );
        return format!("{open}\n{EMPTY_SNAPSHOT}\n{close}");
    }
    let recovery_guidance = match snapshot.freshness {
        AgentsMdFreshness::Refreshed => Cow::Borrowed(NO_RETRY),
        AgentsMdFreshness::IncompleteRead | AgentsMdFreshness::CachedFallback => snapshot
            .unread_sources_notice
            .as_deref()
            .map(Cow::Borrowed)
            .unwrap_or_else(|| Cow::Owned(instruction_recovery(TARGETED_RECOVERY))),
    };
    if snapshot.text.is_none() && snapshot.freshness != AgentsMdFreshness::Refreshed {
        return format!(
            "{open}\nAGENTS.md observation unavailable: {} {NOT_A_REMOVAL} their original scope; applicability to a new scope is unverified. {recovery_guidance}\n{close}",
            snapshot.freshness.model_visible_description(),
        );
    }
    // A tuple of optional strings always serializes.
    let identity =
        serde_json::to_vec(&(&snapshot.directory, instruction_body(snapshot))).unwrap_or_default();
    let global_supersession = if snapshot.has_retained_contributions() {
        format!(" {GLOBAL_SUPERSESSION_NOTICE}")
    } else {
        String::new()
    };
    format!(
        "{open}\nAGENTS.md observation: {} Body/scope sha256: {}. {NOT_A_REMOVAL} their stated scope.{global_supersession} {recovery_guidance}\n{close}",
        snapshot.freshness.model_visible_description(),
        hex::encode(Sha256::digest(identity)),
    )
}
