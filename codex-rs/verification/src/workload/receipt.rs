//! Turns the observed cases into one verdict and the receipt that the caller reads.
use super::*;

const WORKLOAD_BASIS: &str = concat!(
    "Native process observations for this workload only. ",
    "No launch, build or check alone verifies behavior, and a match does not verify unrelated changes.",
);

impl Observation {
    pub(super) fn evidence(&self) -> Value {
        json!({"call_id":self.call_id,"exit_code":self.exit_code,"elapsed_ms":self.elapsed_ms,
            "cpu_time_ms":self.cpu_time_ms,"peak_working_set_bytes":self.peak_working_set_bytes,
            "output_reference":self.artifact.as_ref().map(|id|json!({"artifact_id":id})),
            "stdout_bytes":self.stdout_bytes,"stderr_bytes":self.stderr_bytes,
            "empty":self.stdout_bytes==0 && self.stderr_bytes==0,
            "stdout_sha256":self.stdout_sha256,"stderr_sha256":self.stderr_sha256})
    }
}

// Reuse the receipt's checks when retaining a failed required case.
struct RowVerdict {
    mismatch: bool,
    unstable: bool,
    unexpected_exit: bool,
    empty: bool,
}

impl RowVerdict {
    fn new(row: &Value) -> Self {
        Self {
            mismatch: row["matched"] != true,
            unstable: row["unstable"] == true,
            unexpected_exit: row["exit_code"] != row["expected_exit"],
            empty: row["empty"] == true && row.get("expected").is_none(),
        }
    }

    fn failed(&self, row: &Value) -> bool {
        self.mismatch || self.unstable || self.unexpected_exit || self.empty
            || row.get("missed").is_some()
    }
}

pub(crate) struct CaseFailure {
    pub(crate) id: String,
    pub(crate) call_id: String,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum IncompleteKind {
    Interrupted,
    Indeterminate,
}

impl IncompleteKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Indeterminate => FeatureStatus::Indeterminate.as_str(),
        }
    }
}

pub(crate) enum WorkloadSettlement {
    Verified(Option<VerifiedBinding>),
    CoverageGap,
    Incomplete(IncompleteKind),
    Completed,
}

impl Session {
    pub(crate) fn last_failed_case(&self) -> Option<CaseFailure> {
        let row = self.rows.last().filter(|row| RowVerdict::new(row).failed(row))?;
        Some(CaseFailure {
            id: row["id"].as_str()?.to_owned(),
            call_id: row["call_id"].as_str()?.to_owned(),
        })
    }

    /// Mark gaps owned by the whole recipe, separate from failed case rows.
    pub(crate) fn finish(self, error: Option<String>) -> (Value, WorkloadSettlement) {
        let mut gaps = Vec::new();
        let mut recipe_gap = false;
        let mut repeated = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut mismatch = false;
        for row in &self.rows {
            let id = &row["id"];
            let run = &row["run"];
            let verdict = RowVerdict::new(row);
            mismatch |= verdict.mismatch;
            for miss in row["missed"].as_array().into_iter().flatten() {
                let mut miss = miss.clone();
                miss["id"] = id.clone();
                miss["run"] = run.clone();
                gaps.push(miss);
            }
            if verdict.unstable {
                gaps.push(json!({"id":id,"run":run,"reason":"output_changed_between_rounds"}));
            }
            if verdict.unexpected_exit {
                gaps.push(json!({"id":id,"run":run,"reason":"unexpected_exit","actual":row["exit_code"],"expected":row["expected_exit"]}));
            }
            if verdict.empty {
                gaps.push(json!({"id":id,"run":run,"reason":"empty_output"}));
            }
            for d in row["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                repeated
                    .entry(d)
                    .or_default()
                    .insert(id.as_str().unwrap_or_default());
            }
        }
        // One case can rightly print nothing. A program that never printed showed nothing.
        if !self.rows.is_empty() && self.rows.iter().all(|row| row["empty"] == true) {
            recipe_gap = true;
            gaps.push(json!({"reason":"no_case_printed_a_result"}));
        }
        for (diagnostic, ids) in repeated {
            if ids.len() > 1 {
                recipe_gap = true;
                gaps.push(json!({"reason":"shared_unexpected_diagnostic","cases":ids,"sha256":diagnostic}));
            }
        }
        for (name, pointer) in &self.binding.coverage {
            let covered = self.covered.get(name).map_or(0, BTreeSet::len);
            if covered < self.runs {
                recipe_gap = true;
                let seen = self
                    .rows
                    .iter()
                    .filter(|r| r["observed"].get(name).is_some())
                    .count();
                let reason = if seen == 0 {
                    "unobserved"
                } else if covered == 0 {
                    "not_exercised"
                } else {
                    "partial"
                };
                gaps.push(
                    json!({"id":name,"pointer":pointer,"reason":reason,"observed_cases":seen,
                    "covered_runs":covered,"required_runs":self.runs}),
                );
            }
        }
        let incomplete = error.is_some() || self.current.is_some();
        if incomplete {
            let (outstanding, rounds) = self.current.as_ref().map_or((0, 0), |next| {
                (self.binding.cases.len() - next.case, self.runs - next.run)
            });
            gaps.push(json!({"reason":"incomplete_execution","cause":error,"outstanding_current_round":outstanding,"remaining_rounds":rounds}));
        }
        let status = if incomplete {
            FeatureStatus::Indeterminate
        } else if mismatch {
            FeatureStatus::Regressed
        } else if !gaps.is_empty() {
            FeatureStatus::ExercisedButUnverified
        } else {
            FeatureStatus::Verified
        };
        let settlement = match status {
            FeatureStatus::Verified => WorkloadSettlement::Verified(self.source_binding()),
            FeatureStatus::Indeterminate => WorkloadSettlement::Incomplete(IncompleteKind::Indeterminate),
            FeatureStatus::Regressed | FeatureStatus::ExercisedButUnverified if recipe_gap => {
                WorkloadSettlement::CoverageGap
            }
            FeatureStatus::Regressed | FeatureStatus::ExercisedButUnverified => WorkloadSettlement::Completed,
        };
        let mut receipt = json!({"basis":WORKLOAD_BASIS,"feature":self.binding.feature,"target":self.binding.target,
            "workdir":self.binding.workdir,"runs":self.runs,"coverage":self.binding.coverage,
            "files":self.pins,"outcomes":self.rows,"gaps":gaps,"status":status});
        if let Some(id) = self.binding.obligation_id {
            receipt["obligation_id"] = id.into();
        }
        if let Some(build_binding) = self.build_binding {
            receipt["build_binding"] = json!(build_binding);
        }
        (receipt, settlement)
    }
}
