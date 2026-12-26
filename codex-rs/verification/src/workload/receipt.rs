use super::*;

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
        let old = row.get("baseline").map(|old| &old["exit_code"]);
        Self {
            mismatch: row["matched"] != true,
            unstable: row["unstable"] == true,
            unexpected_exit: row["exit_code"] != row["expected_exit"]
                || row.get(CHANGED_FROM_BASELINE).is_none()
                    && old.is_some_and(|code| *code != row["expected_exit"]),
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
    pub(crate) target_call_id: String,
    pub(crate) baseline_call_id: Option<String>,
}

impl CaseFailure {
    pub(crate) fn includes(&self, call_id: &str) -> bool {
        self.target_call_id == call_id || self.baseline_call_id.as_deref() == Some(call_id)
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum IncompleteKind {
    Interrupted,
    Indeterminate,
    NotExercised,
}

impl IncompleteKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Indeterminate => FeatureStatus::Indeterminate.as_str(),
            Self::NotExercised => FeatureStatus::NotExercised.as_str(),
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
            target_call_id: row["call_id"].as_str()?.to_owned(),
            baseline_call_id: row["baseline"]["call_id"].as_str().map(str::to_owned),
        })
    }

    pub fn finish(self, error: Option<String>) -> Value {
        self.finish_for_ledger(error).0
    }

    /// Mark gaps owned by the whole recipe, separate from failed primary case rows.
    pub(crate) fn finish_for_ledger(mut self, error: Option<String>) -> (Value, WorkloadSettlement) {
        let mut recipe_gap = !self.gaps.is_empty();
        let mut repeated = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut mismatch = false;
        for row in &self.rows {
            let id = &row["id"];
            let run = &row["run"];
            let verdict = RowVerdict::new(row);
            mismatch |= verdict.mismatch;
            if verdict.failed(row)
                && id.as_str().is_some_and(|id| self.binding.cases.iter().any(|case| {
                    case.id == id && (!case.follow_up.is_empty() || !case.isolates.is_empty())
                }))
            {
                recipe_gap = true;
            }
            for miss in row["missed"].as_array().into_iter().flatten() {
                let mut miss = miss.clone();
                miss["id"] = id.clone();
                miss["run"] = run.clone();
                self.gaps.push(miss);
            }
            if verdict.unstable {
                self.gaps
                    .push(json!({"id":id,"run":run,"reason":"output_changed_between_rounds"}));
            }
            let old = row.get("baseline").map(|old| &old["exit_code"]);
            if verdict.unexpected_exit {
                self.gaps.push(json!({"id":id,"run":run,"reason":"unexpected_exit","actual":row["exit_code"],"baseline":old,"expected":row["expected_exit"]}));
            }
            if verdict.empty {
                self.gaps
                    .push(json!({"id":id,"run":run,"reason":"empty_output"}));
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
        for (diagnostic, ids) in repeated {
            if ids.len() > 1 {
                recipe_gap = true;
                self.gaps.push(json!({"reason":"shared_unexpected_diagnostic","cases":ids,"sha256":diagnostic}));
            }
        }
        if self.rows.is_empty() {
            self.gaps.push(json!({"reason":"no_cases"}));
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
                self.gaps.push(
                    json!({"id":name,"pointer":pointer,"reason":reason,"observed_cases":seen,
                    "covered_runs":covered,"required_runs":self.runs}),
                );
            }
        }
        let incomplete = error.is_some() || !self.queue.is_empty() || self.pending.is_some();
        let outstanding = self.outstanding();
        if incomplete {
            self.gaps.push(json!({"reason":"incomplete_execution","cause":error,"outstanding_current_round":outstanding,"remaining_rounds":self.runs-self.round}));
        }
        let status = if incomplete {
            FeatureStatus::Indeterminate
        } else if self.rows.is_empty() {
            FeatureStatus::NotExercised
        } else if mismatch {
            FeatureStatus::Regressed
        } else if !self.gaps.is_empty() {
            FeatureStatus::ExercisedButUnverified
        } else {
            FeatureStatus::Verified
        };
        let timing = crate::measurement::compare(
            &self.rows,
            self.runs,
            self.binding.baseline.is_some() && status == FeatureStatus::Verified,
        );
        let settlement = match status {
            FeatureStatus::Verified => WorkloadSettlement::Verified(self.source_binding()),
            FeatureStatus::Indeterminate => WorkloadSettlement::Incomplete(IncompleteKind::Indeterminate),
            FeatureStatus::NotExercised => WorkloadSettlement::Incomplete(IncompleteKind::NotExercised),
            FeatureStatus::Regressed | FeatureStatus::ExercisedButUnverified if recipe_gap => {
                WorkloadSettlement::CoverageGap
            }
            FeatureStatus::Regressed | FeatureStatus::ExercisedButUnverified => WorkloadSettlement::Completed,
        };
        let partial_pair = self.pending.map(|pending| {
            let mut observed = pending.observation;
            observed["arm"] = json!(pending.launch.arm);
            observed["id"] = json!(self.binding.cases[pending.launch.case].id);
            observed["run"] = pending.launch.run.into();
            observed
        });
        let mut receipt = json!({"basis":"native terminal process observations; no launch or check alone establishes verification","feature":self.binding.feature,"target":self.binding.target,"baseline":self.binding.baseline,
            "workdir":self.binding.workdir,"runs":self.runs,"coverage":self.binding.coverage,
            "files":self.pins,"recording":self.population,"outcomes":self.rows,"partial_pair":partial_pair,
            "gaps":self.gaps,"status":status,"measurements":timing});
        if let Some(build_binding) = self.build_binding {
            receipt["build_binding"] = json!(build_binding);
        }
        (receipt, settlement)
    }
}
