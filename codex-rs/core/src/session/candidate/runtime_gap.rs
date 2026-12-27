//! Keep exact runtime verification debt separate from its bounded presentation.

use codex_code_mode::VERIFY_FEATURE_GUIDANCE;
use std::collections::BTreeSet;
use std::path::PathBuf;

const UNKNOWN: &str =
    "Runtime verification incomplete: changed executable endpoints could not be established. Recover an authoritative edit inventory for the affected scope before claiming coverage.";
const PRIMARY_ENVIRONMENT_MISSING: &str =
    "Runtime verification incomplete: this turn has no primary execution environment. A supported local primary environment is required to recheck the final source inputs.";
const PRIMARY_ENVIRONMENT_NONLOCAL: &str =
    "Runtime verification incomplete: this turn's primary execution environment is not local. This verifier requires a local primary environment to recheck the final source inputs.";

const REQUIRED: &str = concat!(
    "KD4 harness changes require execution through the affected consumer on the final source revision. ",
    "Analyze recorded execution directly or with KDR; use KDB only for authorized binary benchmarks. ",
    "Prefer an existing workload that reaches the affected consumer; otherwise use a disposable non-test script or program in .local/scratch/. ",
    "Use verify_feature for the real case under the validation policy; a missing binding is not a request to rebuild KD4. ",
    "Set workdir to the scratch workload or KDB/KDR project directory and bind the final source inputs to the observed consumer output. ",
    "Use the listed inputs and absent paths in the authorized workload where relevant; existing paths need matching verified_sources entries and deletions need verified_removed entries. ",
    "Historical observations alone, compilation, reads, syntax checks and unrelated runs do not establish this binding. ",
    "Omitted paths also remain open; use fresh gap output after covering listed paths. ",
    "An endpoint without an exact UTF-8 path remains unaddressable by this tool. ",
    "Keep any uncovered requirement open; if no authorized route can cover it, report the concrete prerequisite."
);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RuntimeGap {
    MissingBaseline,
    CandidateChanged,
    UnknownEndpoints,
    MissingPrimaryEnvironment,
    NonLocalEnvironment,
    Uncovered {
        root: PathBuf,
        sources: BTreeSet<PathBuf>,
        removed: BTreeSet<PathBuf>,
        verified_sources: BTreeSet<PathBuf>,
        verified_removed: BTreeSet<PathBuf>,
    },
}

impl RuntimeGap {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::MissingBaseline => super::MISSING_BASELINE.into(),
            Self::CandidateChanged => super::CANDIDATE_CHANGED.into(),
            Self::UnknownEndpoints => UNKNOWN.into(),
            Self::MissingPrimaryEnvironment => PRIMARY_ENVIRONMENT_MISSING.into(),
            Self::NonLocalEnvironment => PRIMARY_ENVIRONMENT_NONLOCAL.into(),
            Self::Uncovered {
                root,
                sources,
                removed,
                ..
            } => {
                const INLINE_PATHS: usize = 12;
                let inputs = sources.iter().filter_map(|path| path.to_str())
                    .take(INLINE_PATHS).collect::<Vec<_>>();
                let absent = removed.iter().filter_map(|path| path.to_str())
                    .take(INLINE_PATHS - inputs.len()).collect::<Vec<_>>();
                let unaddressable_path_count = sources.iter().chain(removed)
                    .filter(|path| path.to_str().is_none()).count();
                let uncovered = serde_json::json!({
                    "repository_root": root.to_str(),
                    "inputs": inputs,
                    "absent": absent,
                    "omitted_inputs_count": sources.len() - inputs.len(),
                    "omitted_absent_count": removed.len() - absent.len(),
                    "unaddressable_path_count": unaddressable_path_count,
                });
                format!("{REQUIRED} {VERIFY_FEATURE_GUIDANCE}\n{uncovered}")
            }
        }
    }

    pub(crate) fn same_debt(&self, previous: &Self) -> bool {
        match (self, previous) {
            (
                Self::Uncovered { root, sources, removed, .. },
                Self::Uncovered {
                    root: previous_root, sources: previous_sources, removed: previous_removed, ..
                },
            ) => root == previous_root && sources == previous_sources && removed == previous_removed,
            _ => self == previous,
        }
    }

    pub(crate) fn progresses_from(&self, previous: &Self) -> bool {
        let Self::Uncovered { root, sources, removed, verified_sources, verified_removed } = self
        else {
            return false;
        };
        let Self::Uncovered {
            root: previous_root, sources: previous_sources, removed: previous_removed, ..
        } = previous
        else {
            // Recovering exact endpoints from an unknown state restores an actionable route.
            return true;
        };
        root == previous_root
            && ((sources.is_subset(previous_sources)
                && removed.is_subset(previous_removed)
                && !self.same_debt(previous))
                || !verified_sources.is_disjoint(previous_sources)
                || !verified_removed.is_disjoint(previous_removed))
    }
}
