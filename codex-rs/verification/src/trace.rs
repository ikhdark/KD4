//! Trigger-to-consumer pairing on the complete recorded trace, not its display page.
use crate::FeatureStatus;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    pub source: String,
    pub trace: String,
    pub feature: String,
    pub trigger: String,
    pub consumer: String,
    pub expected: Value,
}

fn scalar(v: &Value) -> bool {
    v.is_boolean() || v.is_string() || v.is_number()
}

impl Trace {
    pub fn observe(
        &self,
        source: &Value,
        path: &std::path::Path,
        cancelled: impl Fn() -> bool,
    ) -> Result<Value, String> {
        if [
            &self.source,
            &self.trace,
            &self.feature,
            &self.trigger,
            &self.consumer,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
            || self.trigger == self.consumer
            || !scalar(&self.expected)
            || source["sha256"].as_str().is_none_or(|h| h.len() != 64)
        {
            return Err("invalid trigger and consumer binding".into());
        }
        let mut pending = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut outcomes = Vec::new();
        let (mut malformed, mut invalid) = (0_u64, false);
        let pin = crate::recorded::lines(path, None, &cancelled, |line, raw| {
            let Ok(row) = serde_json::from_str::<Value>(raw) else {
                malformed += 1;
                return Ok(());
            };
            if row["feature"] != self.feature
                || row["source_sha256"] != source["sha256"]
                || (row["stage"] != self.trigger && row["stage"] != self.consumer)
            {
                return Ok(());
            }
            let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) else {
                invalid = true;
                return Ok(());
            };
            let locator = json!({"source":0,"line":line});
            if row["stage"] == self.trigger {
                if !seen.insert(id.to_owned()) {
                    invalid = true;
                }
                pending.insert(id.to_owned(), locator);
            } else if let Some(trigger) = pending.remove(id)
                && scalar(&row["value"])
            {
                outcomes.push(json!({"id":id,"trigger":trigger,"consumer":locator,"value":row["value"],"matched":row["value"]==self.expected}));
            } else {
                invalid = true;
            }
            Ok(())
        })?;
        let incomplete =
            invalid || malformed != 0 || pin["complete"] != true || !pending.is_empty();
        let status = if seen.is_empty() {
            if incomplete {
                FeatureStatus::Indeterminate
            } else {
                FeatureStatus::NotExercised
            }
        } else if !invalid && outcomes.iter().any(|r| r["matched"] == false) {
            FeatureStatus::Regressed
        } else if incomplete {
            FeatureStatus::ExercisedButUnverified
        } else {
            FeatureStatus::Verified
        };
        Ok(
            json!({"feature":self.feature,"source":source,"trace":{(self.trace.as_str()):pin},"expected":self.expected,"status":status,
            "gaps":{"invalid":invalid,"changed":false,"malformed":malformed,"tail_bytes":pin["tail_bytes"],"omitted":0,
                "missing_consumers":pending.keys().collect::<Vec<_>>()},"outcomes":outcomes,
            "basis":"ordered source-bound trace; establish producer and run provenance separately"}),
        )
    }
}
