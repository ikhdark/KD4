//! Elapsed time is direct-child time, never model time. Stage attribution is
//! allowed only on intervals from a single execution's own elapsed clock.
mod comparison;

use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
pub use comparison::compare;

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
