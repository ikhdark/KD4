//! Validation of a binding plus the verdict for one case.

use super::*;
use crate::workload::gap_discovery::discover;
pub(crate) use crate::workload::gap_discovery::has_population_gap;
use sha2::Digest;
use sha2::Sha256;

fn pointer(s: &str) -> bool {
    (s.is_empty() || s.starts_with('/'))
        && s.split('~')
            .skip(1)
            .all(|part| part.starts_with(['0', '1']))
}

fn scalar(v: &Value) -> bool {
    v.is_string()
        || v.is_boolean()
        || v.as_i64()
            .is_some_and(|n| n.unsigned_abs() <= 9_007_199_254_740_991)
}

fn snapshot(text: &str) -> Option<&str> {
    let mut snapshots = text
        .lines()
        .filter_map(|line| line.strip_prefix("Snapshot:"));
    let value = snapshots.next()?;
    if snapshots.next().is_some() {
        return None;
    }
    let mut parts = value.split_whitespace();
    parts.find(|s| *s == "evidence")?;
    let digest = parts.next()?;
    (valid_digest(digest) && parts.next()? == "/threads").then_some(digest)
}

pub(super) fn count(value: &Value) -> Option<u64> {
    match value {
        Value::Array(a) => Some(a.len() as u64),
        Value::Bool(v) => Some(u64::from(*v)),
        _ => value.as_u64(),
    }
}

impl Binding {
    pub(super) fn validate(&self) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        if self
            .coverage
            .iter()
            .any(|(key, v)| key.trim().is_empty() || !pointer(v))
            || self
                .minimum
                .iter()
                .any(|(key, n)| *n == 0 || !self.coverage.contains_key(key))
        {
            return Err("invalid coverage pointer or minimum".into());
        }
        if !self.cases.is_empty()
            && self
                .cases
                .iter()
                .all(|c| !c.follow_up.is_empty() || !c.isolates.is_empty())
        {
            return Err("no primary execution".into());
        }
        for c in &self.cases {
            if c.id.trim().is_empty()
                || !ids.insert(&c.id)
                || c.args.iter().any(|arg| arg.contains('\0'))
                || c.follow_up
                    .iter()
                    .any(|key| !self.coverage.contains_key(key))
                || c.isolates.iter().any(|key| {
                    !matches!(
                        key.as_str(),
                        "profile_residual" | "profile_operation" | "separate_overlap"
                    ) && !key.starts_with("stage:")
                })
                || c.observe.iter().any(|(p, v)| {
                    !pointer(p)
                        || !(scalar(v) || v.as_array().is_some_and(|a| a.iter().all(scalar)))
                })
                || c.stages.as_deref().is_some_and(|s| !pointer(s))
            {
                return Err(
                    "invalid workload case, coverage dependency, stage or observable".into(),
                );
            }
            match &c.expected {
                Some(Expected::SnapshotSha256(s) | Expected::StdoutSha256(s))
                    if !valid_digest(s) =>
                {
                    return Err("expected one complete lowercase digest".into());
                }
                Some(Expected::ProfiledStdout(_)) if c.stages.is_some() => {
                    return Err("profiled_stdout requires the fixed stage envelope".into());
                }
                None if self.recording.is_none() && !self.states_result(c) => {
                    return Err(
                        "state the full expected output, exact observe values or a baseline".into(),
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub(super) fn evaluate(
        &self,
        c: &Case,
        o: &Observation,
        row: &mut Value,
        consumer: Option<&str>,
    ) {
        let bytes = consumer.map(str::as_bytes).or(o.stdout.as_deref());
        let text = bytes.and_then(|b| std::str::from_utf8(b).ok());
        let mut misses = Vec::new();
        let mut matches = o.exit_code == c.exit_code;
        // Without a stated result, only the exact recorded streams can decide.
        let recorded = self.baseline.is_none()
            && c.expected.is_none()
            && (self.recording.is_some() || c.observe.is_empty());
        if let Some(expected) = &c.expected {
            row["expected"] = json!(expected);
            matches &= match expected {
                Expected::Stdout(s) => o.stdout_sha256 == hex::encode(Sha256::digest(s.as_bytes())),
                Expected::ProfiledStdout(expected) => consumer == Some(expected.as_str()),
                Expected::StdoutSha256(digest) => o.stdout_sha256 == *digest,
                Expected::SnapshotSha256(digest) => {
                    let actual = text.and_then(snapshot);
                    row["snapshot_sha256"] = json!(actual);
                    actual == Some(digest.as_str())
                }
            };
        }
        if let Some(expected) = &c.expected_stderr {
            row["expected_stderr"] = json!(expected);
            matches &= o.stderr_sha256 == hex::encode(Sha256::digest(expected.as_bytes()));
        } else if o.stderr_bytes != 0 && self.baseline.is_none() && !recorded {
            // An old program or a recorded run covers this stream. Stated output does not.
            misses.push(json!({"reason":"unexamined_stderr","bytes":o.stderr_bytes}));
        }
        if recorded {
            matches &= !c.origin.is_empty()
                && c.origin.iter().all(|r| {
                    r["recorded_stdout_sha256"] == o.stdout_sha256
                        && r["recorded_stderr_sha256"] == o.stderr_sha256
                });
        }
        if c.control && (o.exit_code != 0 || (c.observe.is_empty() && c.expected.is_none())) {
            misses.push(json!({"reason":"unproven_positive_control"}));
        }
        if o.exit_code != 0 && c.observe.is_empty() && c.expected.is_none() {
            misses.push(json!({"reason":"shared_rejection_without_expected_signal"}));
        }
        if bytes.is_none() && c.expected.is_none() {
            misses.push(json!({"reason":"unexamined_consumer_bytes"}));
        }
        let mut diagnostics = BTreeSet::new();
        let report = bytes.and_then(|b| serde_json::from_slice::<Value>(b).ok());
        let mut observed = BTreeMap::new();
        for (key, path) in &self.coverage {
            if let Some(n) = report
                .as_ref()
                .and_then(|v| v.pointer(path))
                .and_then(count)
            {
                observed.insert(key, n);
            }
        }
        row["observed"] = json!(observed);
        if matches
            && self.states_result(c)
            && self.has_consumer(c, report.as_ref(), text)
            && o.complete_stdout().is_some()
        {
            row["consumer_observed"] = true.into();
        }
        if !c.observe.is_empty() {
            row["observe"] = json!(c.observe);
        }
        for (path, expected) in &c.observe {
            let actual = report.as_ref().and_then(|v| v.pointer(path));
            if actual != Some(expected) {
                misses.push(json!({"pointer":path,"expected":expected,
                    "actual":actual.map(|v|v.to_string().chars().take(256).collect::<String>()),
                    "reason":if actual.is_some(){"unexpected_observation"}else{"unobserved"}}));
            }
        }
        if let Some(value) = &report {
            if value.is_null()
                || value.as_array().is_some_and(Vec::is_empty)
                || value.as_object().is_some_and(serde_json::Map::is_empty)
            {
                if c.expected.is_none() && c.observe.is_empty() {
                    misses.push(json!({"reason":"empty_consumer"}));
                }
            }
            discover(value, "", &mut diagnostics, &mut misses, Some(c));
        } else if !self.coverage.is_empty() {
            misses.push(json!({"reason":"missing_consumer_report"}));
        }
        if !diagnostics.is_empty() {
            row["diagnostics"] = json!(diagnostics);
            if c.control {
                misses.push(json!({"reason":"dirty_control"}));
            }
        }
        let implicit = report.as_ref().is_some_and(|r| {
            r["stages"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|v| v.get("start_ms").is_some() && v.get("end_ms").is_some())
            })
        });
        if consumer.is_some() {
            // Telemetry belongs to the envelope, not the downstream body.
        } else if let Some(path) = c
            .stages
            .as_deref()
            .or_else(|| implicit.then_some("/stages"))
        {
            if let Some(v) = report.as_ref().and_then(|v| v.pointer(path)) {
                match crate::measurement::isolate(Some(v), o.elapsed_ms) {
                    Ok(profile) => row["profile"] = profile,
                    Err(e) => misses.push(json!({"reason":"invalid_stage_evidence","message":e})),
                }
            } else {
                misses.push(json!({"reason":"missing_stage_evidence","pointer":path}));
            }
        } else if let Ok(profile) = crate::measurement::isolate(None, o.elapsed_ms) {
            row["profile"] = profile;
        }
        if !misses.is_empty() {
            row["missed"] = Value::Array(misses);
        }
        row["matched"] = matches.into();
    }
}
