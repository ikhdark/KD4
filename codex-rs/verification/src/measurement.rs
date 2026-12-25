//! Elapsed time is direct-child time, never model time. Stage attribution is
//! allowed only on intervals from a single execution's own elapsed clock.
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Interval {
    stage: String,
    start_ms: f64,
    end_ms: f64,
}

// Strictly separate measured stage timings from the complete observable.
// A raw stream comparison never drops fields based on names or heuristics.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profiled {
    stdout: String,
    stages: Vec<Interval>,
}

pub(crate) fn consumer(bytes: Option<&[u8]>, elapsed: f64) -> Result<(String, Value), String> {
    // Reject other fields in this explicit envelope; existing stage pointers
    // can still project intervals from broader instrumented reports.
    let raw = bytes.ok_or("missing profile body")?;
    let fields: Value = serde_json::from_slice(raw).map_err(|_| "invalid profile body")?;
    if fields["stages"].as_array().is_none_or(|stages| {
        stages
            .iter()
            .any(|s| s.as_object().is_none_or(|o| o.len() != 3))
    }) {
        return Err("unexpected profile stage fields".into());
    }
    let envelope: Profiled = serde_json::from_slice(raw)
        .map_err(|_| "expected exactly stdout and complete stage intervals")?;
    Ok((envelope.stdout, measured(envelope.stages, elapsed)?))
}

pub fn isolate(input: Option<&Value>, elapsed: f64) -> Result<Value, String> {
    let Some(input) = input else {
        return Ok(json!({"unattributed_ms":elapsed, "next":"profile_operation"}));
    };
    let intervals = serde_json::from_value::<Vec<Interval>>(input.clone())
        .map_err(|_| "invalid stage intervals")?;
    measured(intervals, elapsed)
}
fn measured(mut intervals: Vec<Interval>, elapsed: f64) -> Result<Value, String> {
    if intervals.is_empty()
        || intervals.iter().any(|i| {
            i.stage.trim().is_empty()
                || i.start_ms < 0.0
                || i.end_ms < i.start_ms
                || i.end_ms > elapsed
        })
    {
        return Err("missing or out-of-window stage interval".into());
    }
    intervals.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
    let mut events = Vec::new();
    let mut sum = 0.0;
    for i in &intervals {
        events.push((i.start_ms, i.stage.as_str(), true));
        events.push((i.end_ms, i.stage.as_str(), false));
        sum += i.end_ms - i.start_ms;
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active = BTreeMap::<&str, usize>::new();
    let mut exposed = BTreeMap::<&str, f64>::new();
    let (mut prev, mut covered, mut overlap) = (0.0, 0.0, 0.0);
    for (at, name, begin) in events {
        let width = at - prev;
        if !active.is_empty() {
            covered += width;
        }
        if active.len() > 1 {
            overlap += width;
        } else if let Some(stage) = active.keys().next() {
            *exposed.entry(stage).or_default() += width;
        }
        if begin {
            *active.entry(name).or_default() += 1;
        } else if let Some(count) = active.get_mut(name) {
            *count -= 1;
            if *count == 0 {
                active.remove(name);
            }
        }
        prev = at;
    }
    let residual = (elapsed - covered).max(0.0);
    let bottleneck = exposed.iter().max_by(|a, b| a.1.total_cmp(b.1));
    let next = match bottleneck {
        Some((name, time)) if *time > residual && *time > overlap => format!("stage:{name}"),
        _ if overlap > residual => "separate_overlap".into(),
        _ => "profile_residual".into(),
    };
    Ok(
        json!({"stage_sum_ms":sum,"covered_ms":covered,"shared_ms":overlap,
        "exposed_ms":exposed,"unattributed_ms":residual,"next":next}),
    )
}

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
