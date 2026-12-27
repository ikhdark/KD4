//! Required native failures and current source proof, keyed by the recipe rather than the label.

use super::*;
use crate::workload::CaseFailure;
use crate::workload::identity::Identity;
use crate::workload::identity::Recipe;
use crate::workload::identity::contains_path;
use std::path::Path;

#[derive(Default)]
pub(super) struct Native {
    pub(super) revision: u64,
    cases: BTreeMap<Identity, (u64, Option<FailedCase>)>,
    recipe_gaps: BTreeMap<Identity, (u64, Option<RecipeGap>)>,
    incomplete: BTreeMap<Identity, (u64, Option<IncompleteRun>)>,
    proofs: BTreeMap<Identity, (u64, Option<VerifiedBinding>)>,
    /// What earlier turns of the same work proved, newest first.
    pub(super) inherited: Vec<VerifiedBinding>,
}

pub(super) struct Run {
    pub(super) recipe: Recipe,
    pub(super) last_observed_call_id: Option<String>,
    started: u64,
}

pub(super) struct FailedCase {
    pub(super) feature: String,
    pub(super) failure: CaseFailure,
    dependencies: Arc<BTreeSet<String>>,
}

pub(super) struct RecipeGap {
    pub(super) feature: String,
    pub(super) original_call_id: Option<String>,
    dependencies: Arc<BTreeSet<String>>,
}

pub(super) struct IncompleteRun {
    pub(super) feature: String,
    pub(super) original_call_id: Option<String>,
    pub(super) last_observed_call_id: Option<String>,
    pub(super) kind: IncompleteKind,
}

impl Native {
    pub(super) fn start(&mut self, recipe: Recipe) -> Run {
        self.revision += 1;
        Run {
            recipe,
            last_observed_call_id: None,
            started: self.revision,
        }
    }

    pub(super) fn fail(&mut self, run: &Run, failure: CaseFailure, observed_call_id: Option<&str>) {
        // The first half of the next pair must not re-attribute the prior row.
        let Some(&key) = run.recipe.required.get(&failure.id)
            .filter(|_| observed_call_id.is_some_and(|call_id| failure.includes(call_id)))
        else {
            return;
        };
        self.revision += 1;
        settle(
            &mut self.cases,
            key,
            run.started,
            Some(FailedCase {
                feature: run.recipe.feature.clone(),
                failure,
                dependencies: run.recipe.dependencies.clone(),
            }),
        );
    }

    pub(super) fn finish(
        &mut self,
        run: Run,
        settlement: WorkloadSettlement,
        original_call_id: Option<&str>,
    ) {
        self.revision += 1;
        let key = run.recipe.key;
        let started = run.started;
        let incomplete = match settlement {
            WorkloadSettlement::Incomplete(kind) => Some(IncompleteRun {
                feature: run.recipe.feature.clone(),
                original_call_id: original_call_id.map(str::to_owned),
                last_observed_call_id: run.last_observed_call_id,
                kind,
            }),
            WorkloadSettlement::Verified(_) | WorkloadSettlement::CoverageGap | WorkloadSettlement::Completed => None,
        };
        settle(&mut self.incomplete, key, started, incomplete);
        let binding = match settlement {
            WorkloadSettlement::Verified(binding) => {
                settle(&mut self.recipe_gaps, key, started, None);
                // Verified means every primary case ran in every required round.
                for key in run.recipe.required.into_values() {
                    settle(&mut self.cases, key, started, None);
                }
                binding
            }
            WorkloadSettlement::CoverageGap => {
                if !run.recipe.required.is_empty() {
                    let gap = RecipeGap {
                        feature: run.recipe.feature,
                        original_call_id: original_call_id.map(str::to_owned),
                        dependencies: run.recipe.dependencies,
                    };
                    settle(&mut self.recipe_gaps, key, started, Some(gap));
                }
                None
            }
            WorkloadSettlement::Incomplete(_) | WorkloadSettlement::Completed => None,
        };
        settle(&mut self.proofs, key, started, binding);
    }

    pub(super) fn failures(&self) -> impl Iterator<Item = &FailedCase> {
        self.cases
            .values()
            .filter_map(|(_, failure)| failure.as_ref())
    }

    pub(super) fn incomplete(&self) -> impl Iterator<Item = &IncompleteRun> {
        self.incomplete.values().filter_map(|(_, run)| run.as_ref())
    }

    pub(super) fn recipe_gaps(&self) -> impl Iterator<Item = &RecipeGap> {
        self.recipe_gaps.values().filter_map(|(_, gap)| gap.as_ref())
    }

    /// Every proof, newest first. A newer run of a program replaces what an older one proved.
    pub(super) fn proofs(&self) -> impl Iterator<Item = &VerifiedBinding> {
        let mut proofs = self.proofs.values().filter_map(|(started, proof)| Some((started, proof.as_ref()?))).collect::<Vec<_>>();
        proofs.sort_unstable_by_key(|(started, _)| std::cmp::Reverse(**started));
        proofs.into_iter().map(|(_, proof)| proof).chain(&self.inherited)
    }

    /// Proofs whose files no failed, incomplete or running workload puts in doubt.
    pub(super) fn verified_bindings<'a>(
        &'a self,
        active: impl Iterator<Item = &'a Run>,
    ) -> Vec<VerifiedBinding> {
        let blocked = active
            .map(|run| run.recipe.dependencies.as_ref())
            .chain(self.failures().map(|case| case.dependencies.as_ref()))
            .chain(self.recipe_gaps.values().filter_map(|(_, gap)| gap.as_ref())
                .map(|gap| gap.dependencies.as_ref()))
            .collect::<Vec<_>>();
        let available = |path: &Path| !blocked.iter().any(|paths| contains_path(paths, path));
        self.proofs()
            .filter_map(|proof| {
                let mut proof = proof.clone();
                proof.sources.retain(|path, _| available(path));
                proof.removed.retain(|path| available(path));
                (!proof.sources.is_empty() || !proof.removed.is_empty()).then_some(proof)
            })
            .collect()
    }
}

/// Admission order is stable when different cells finish out of order. Only
/// evidence for the same exact case or recipe can supersede a settlement.
fn settle<T>(
    entries: &mut BTreeMap<Identity, (u64, Option<T>)>,
    key: Identity,
    started: u64,
    value: Option<T>,
) {
    let entry = entries.entry(key).or_insert((0, None));
    if entry.0 <= started {
        *entry = (started, value);
    }
}
