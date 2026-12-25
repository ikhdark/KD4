//! Owns the developer notice about AGENTS.md freshness.

use sha2::Digest;
use sha2::Sha256;

use crate::instruction_snapshot::AgentsMdFreshness;
use super::AgentsMdSnapshot;
use super::AgentsMdState;
use super::instruction_body;

pub(super) const GLOBAL_SUPERSESSION_NOTICE: &str = "The current host/global snapshot supersedes any global instructions in the retained aggregate, including when the current snapshot supplies no global instructions. Retained project restrictions keep their original scope.";

pub(super) fn observation_text(snapshot: &AgentsMdSnapshot) -> String {
    let (open, close) = AgentsMdState::OBSERVATION_MARKERS;
    const NO_RETRY: &str = "No automatic retry is requested.";
    if snapshot.text.is_none() && snapshot.freshness == AgentsMdFreshness::Refreshed {
        const EMPTY_SNAPSHOT: &str = concat!(
            "The current harness AGENTS.md snapshot supplies no instructions. ",
            "This is an observed empty snapshot, not a missing discovery result. ",
            "It does not cover nested directories.",
        );
        return format!("{open}\n{EMPTY_SNAPSHOT}\n{close}");
    }
    if snapshot.text.is_none() && snapshot.freshness != AgentsMdFreshness::Refreshed {
        return format!(
            "{open}\nAGENTS.md observation unavailable: {} This is not an instruction removal. Previously accepted instructions retain their original scope; applicability to a new scope is unverified. {NO_RETRY}\n{close}",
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
        "{open}\nAGENTS.md observation: {} Body/scope sha256: {}. This is not an instruction removal. Previously accepted instructions retain their stated scope.{global_supersession} {NO_RETRY}\n{close}",
        snapshot.freshness.model_visible_description(),
        hex::encode(Sha256::digest(identity)),
    )
}
