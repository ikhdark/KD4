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

impl Session {
    pub fn finish(mut self, error: Option<String>) -> Value {
        let mut repeated = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut mismatch = false;
        for row in &self.rows {
            let id = &row["id"];
            let run = &row["run"];
            mismatch |= row["matched"] != true;
            for miss in row["missed"].as_array().into_iter().flatten() {
                let mut miss = miss.clone();
                miss["id"] = id.clone();
                miss["run"] = run.clone();
                self.gaps.push(miss);
            }
            if row["unstable"] == true {
                self.gaps
                    .push(json!({"id":id,"run":run,"reason":"output_changed_between_rounds"}));
            }
            let old = row.get("baseline").map(|old| &old["exit_code"]);
            if row["exit_code"] != row["expected_exit"]
                || row.get(CHANGED_FROM_BASELINE).is_none()
                    && old.is_some_and(|code| *code != row["expected_exit"])
            {
                self.gaps.push(json!({"id":id,"run":run,"reason":"unexpected_exit","actual":row["exit_code"],"baseline":old,"expected":row["expected_exit"]}));
            }
            if row["empty"] == true && row.get("expected").is_none() {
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
                self.gaps.push(json!({"reason":"shared_unexpected_diagnostic","cases":ids,"sha256":diagnostic}));
            }
        }
        if self.rows.is_empty() {
            self.gaps.push(json!({"reason":"no_cases"}));
        }
        for (name, pointer) in &self.binding.coverage {
            let covered = self.covered.get(name).map_or(0, BTreeSet::len);
            if covered < self.runs {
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
        json!({"basis":"native terminal process observations; no launch or check alone establishes verification","feature":self.binding.feature,"target":self.binding.target,"baseline":self.binding.baseline,
            "workdir":self.binding.workdir,"runs":self.runs,"coverage":self.binding.coverage,
            "files":self.pins,"recording":self.population,"outcomes":self.rows,"partial_pair":self.pending,
            "gaps":self.gaps,"status":status,"measurements":timing})
    }
}
