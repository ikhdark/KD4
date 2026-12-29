//! Required native failures, keyed by the recipe rather than the label.

use super::*;
use crate::workload::CaseFailure;
use crate::workload::identity::Identity;
use crate::workload::identity::Recipe;

#[derive(Default)]
pub(super) struct Native {
    revision: u64,
    cases: BTreeMap<Identity, (u64, Option<FailedCase>)>,
    recipe_gaps: BTreeMap<Identity, (u64, Option<RecipeGap>)>,
    incomplete: BTreeMap<Identity, (u64, Option<IncompleteRun>)>,
}

pub(super) struct Run {
    pub(super) recipe: Recipe,
    pub(super) last_observed_call_id: Option<String>,
    started: u64,
}

pub(super) struct FailedCase {
    pub(super) feature: String,
    pub(super) failure: CaseFailure,
}

pub(super) struct RecipeGap {
    pub(super) feature: String,
    pub(super) original_call_id: Option<String>,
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

    pub(super) fn fail(&mut self, run: &Run, failure: CaseFailure) {
        let Some(&key) = run.recipe.cases.get(&failure.id) else {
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
        match settlement {
            WorkloadSettlement::Verified(_) => {
                settle(&mut self.recipe_gaps, key, started, None);
                // Verified means every case ran in every required round.
                for key in run.recipe.cases.into_values() {
                    settle(&mut self.cases, key, started, None);
                }
            }
            WorkloadSettlement::CoverageGap => {
                let gap = RecipeGap {
                    feature: run.recipe.feature,
                    original_call_id: original_call_id.map(str::to_owned),
                };
                settle(&mut self.recipe_gaps, key, started, Some(gap));
            }
            WorkloadSettlement::Incomplete(_) | WorkloadSettlement::Completed => {}
        }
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
