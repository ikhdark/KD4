//! Owns the timing comparison of paired runs.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

fn distribution(mut data: Vec<f64>) -> Value {
    if data.is_empty() {
        return Value::Null;
    }
    data.sort_by(f64::total_cmp);
    let n = data.len();
    let median = (data[(n - 1) / 2] + data[n / 2]) / 2.0;
    json!({"count":n,"min":data[0],"median":median,"max":data[n-1]})
}

pub fn compare(rows: &[Value], rounds: usize, baseline: bool) -> Value {
    let mut cases = BTreeMap::<&str, Vec<&Value>>::new();
    for row in rows {
        if let Some(id) = row["id"].as_str() {
            cases.entry(id).or_default().push(row);
        }
    }
    let mut result = BTreeMap::new();
    for (id, group) in cases {
        let matched = group.iter().all(|row| {
            row["matched"] == true
                && row.get("missed").is_none()
                // Times are comparable only when both programs did the same work.
                && row.get(crate::workload::CHANGED_FROM_BASELINE).is_none()
                && !row["unstable"].as_bool().unwrap_or(false)
        }) && group.len() == rounds;
        let stats = |field: &str, old: bool| {
            distribution(
                group
                    .iter()
                    .filter_map(|row| {
                        if old {
                            row["baseline"][field].as_f64()
                        } else {
                            row[field].as_f64()
                        }
                    })
                    .collect(),
            )
        };
        let new = stats("elapsed_ms", false);
        let old = stats("elapsed_ms", true);
        let paired =
            baseline && matched && rounds >= 3 && old["count"] == rounds && new["count"] == rounds;
        let direction = if !paired {
            "insufficient_evidence"
        } else if new["max"].as_f64() < old["min"].as_f64() {
            "lower_in_observed_pairs"
        } else if old["max"].as_f64() < new["min"].as_f64() {
            "higher_in_observed_pairs"
        } else {
            "overlapping_ranges"
        };
        result.insert(id,json!({"elapsed_ms":new,"baseline_elapsed_ms":old,
            "cpu_time_ms":stats("cpu_time_ms",false),"baseline_cpu_time_ms":stats("cpu_time_ms",true),
            "peak_working_set_bytes":stats("peak_working_set_bytes",false),
            "baseline_peak_working_set_bytes":stats("peak_working_set_bytes",true),
            "comparison":direction}));
    }
    json!({"cases":result,"basis":"observed direct-child runs; not model time, a speedup claim or subscription cost"})
}
