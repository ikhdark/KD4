//! Validation of a binding plus the verdict for one case.

use super::*;
use crate::workload::gap_discovery::discover;
pub(crate) use crate::workload::gap_discovery::has_population_gap;
use sha2::Digest;
use sha2::Sha256;

pub(super) fn pointer(s: &str) -> bool {
    (s.is_empty() || s.starts_with('/'))
        && s.split('~')
            .skip(1)
            .all(|part| part.starts_with(['0', '1']))
}

pub(super) fn scalar(v: &Value) -> bool {
    v.is_string()
        || v.is_boolean()
        || v.as_i64()
            .is_some_and(|n| n.unsigned_abs() <= 9_007_199_254_740_991)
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
        if let Some(id) = &self.obligation_id
            && (!witness::label(id) || !self.cases.iter().any(|case| case.witness.is_some()))
        {
            return Err(witness::INVALID_OBLIGATION.into());
        }
        if self
            .coverage
            .iter()
            .any(|(key, v)| key.trim().is_empty() || !pointer(v))
        {
            return Err("invalid coverage pointer".into());
        }
        for c in &self.cases {
            if c.id.trim().is_empty()
                || !ids.insert(&c.id)
                || c.args.iter().any(|arg| arg.contains('\0'))
                || c.observe.iter().any(|(p, v)| {
                    !pointer(p)
                        || !(scalar(v) || v.as_array().is_some_and(|a| a.iter().all(scalar)))
                })
            {
                return Err("invalid workload case or observable".into());
            }
            if let Some(witness) = &c.witness {
                witness.validate(self, c)?;
            }
            if !c.states_result() {
                return Err("state the full expected output or exact observe values".into());
            }
        }
        Ok(())
    }

    /// Return the stability digest only when a case declares variable observations.
    pub(super) fn evaluate(&self, c: &Case, o: &Observation, row: &mut Value) -> Option<String> {
        let bytes = match &c.witness {
            Some(_) => o.complete_stdout(),
            None => o.stdout.as_deref(),
        };
        let text = bytes.and_then(|b| std::str::from_utf8(b).ok());
        let mut misses = Vec::new();
        let mut matches = o.exit_code == c.exit_code;
        if let Some(expected) = &c.expected {
            row["expected"] = json!(expected);
            matches &= o.stdout_sha256 == hex::encode(Sha256::digest(&expected.stdout));
        }
        if let Some(expected) = &c.expected_stderr {
            row["expected_stderr"] = json!(expected);
            matches &= o.stderr_sha256 == hex::encode(Sha256::digest(expected.as_bytes()));
        } else if o.stderr_bytes != 0 {
            misses.push(json!({"reason":"unexamined_stderr","bytes":o.stderr_bytes}));
        }
        if c.control && o.exit_code != 0 {
            misses.push(json!({"reason":"unproven_positive_control"}));
        }
        if bytes.is_none() && c.expected.is_none() {
            misses.push(json!({"reason":"unexamined_consumer_bytes"}));
        }
        let mut diagnostics = BTreeSet::new();
        let report = if c.witness.as_ref().is_some_and(|w| w.json_lines) {
            text.and_then(witness::lines)
        } else {
            bytes.and_then(|b| serde_json::from_slice::<Value>(b).ok())
        };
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
        if !c.observe.is_empty() {
            row["observe"] = json!(c.observe);
        }
        for (path, expected) in &c.observe {
            let actual = report.as_ref().and_then(|v| v.pointer(path));
            if actual != Some(expected) {
                // A missing observation is a gap; a contrary value is a mismatch.
                if actual.is_some() { matches = false; }
                misses.push(json!({"pointer":path,"expected":expected,
                    "actual":actual.map(|v|v.to_string().chars().take(256).collect::<String>()),
                    "reason":if actual.is_some(){"unexpected_observation"}else{"unobserved"}}));
            }
        }
        if let Some(value) = &report {
            discover(value, "", &mut diagnostics, &mut misses, Some(c));
        } else if !self.coverage.is_empty() {
            misses.push(json!({"reason":"missing_consumer_report"}));
        }
        if !diagnostics.is_empty() {
            row["diagnostics"] = json!(diagnostics);
            if c.control {
                misses.push(json!({"reason":"dirty_control"}));
            } else if c.witness.is_some() {
                misses.push(json!({"reason":"unexpected_witness_diagnostic"}));
            }
        }
        if let Some(witness) = &c.witness {
            matches &= witness.observe(report.as_ref(), row, &mut misses);
        }
        if !misses.is_empty() {
            row["missed"] = Value::Array(misses);
        } else if matches
            && (c.witness.is_some() || self.has_consumer(c, report.as_ref(), text) && o.complete_stdout().is_some())
        {
            row["consumer_observed"] = true.into();
        }
        row["matched"] = matches.into();
        c.witness.as_ref()?.stable_digest(c, report?)
    }
}
