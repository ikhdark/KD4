//! Bind a requirement to a distinct observed trigger and downstream result in one native case.
use super::coverage::pointer;
use super::coverage::scalar;
use super::sources::status_field;
use super::sources::unescape;
use super::*;

const MAX_RECORDS: usize = 4096;
const MAX_FIELDS: usize = 16;
const MAX_BYTES: usize = 256;
pub(super) const INVALID_OBLIGATION: &str =
    "obligation_id needs a short, nonempty ID and at least one witnessed case";
const INVALID_WITNESS: &str = concat!(
    "State a bounded witness requirement, distinct trigger and consumer pointers, ",
    "exact trigger and consumer observations (or a consumer range for an ordinary zero exit), ",
    "and at most 16 integer ranges and ID joins. Status, booleans and argument echoes are not results.",
);

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Witness {
    requirement: String,
    trigger: String,
    consumer: String,
    #[serde(default)]
    pub(super) json_lines: bool,
    #[serde(default)]
    same: BTreeMap<String, String>,
    #[serde(default)]
    ranges: BTreeMap<String, [i64; 2]>,
}

pub(super) fn label(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_BYTES
}

/// One malformed event invalidates the stream; never filter out records before indexing it.
pub(super) fn lines(text: &str) -> Option<Value> {
    let events = text.lines().take(MAX_RECORDS + 1).map(|line| {
        serde_json::from_str::<Value>(line).ok().filter(Value::is_object)
    }).collect::<Option<Vec<_>>>()?;
    (!events.is_empty() && events.len() <= MAX_RECORDS).then_some(Value::Array(events))
}

fn signal(value: &Value) -> bool {
    match value {
        Value::String(s) => label(s) && !["true", "false"].iter().any(|v| s.trim().eq_ignore_ascii_case(v)),
        Value::Number(_) => scalar(value),
        _ => false,
    }
}

impl Witness {
    fn ordered_records(&self) -> bool {
        let index = |path: &str| path.split('/').nth(1)?.parse::<usize>().ok();
        let (Some(trigger), Some(consumer)) = (index(&self.trigger), index(&self.consumer)) else {
            return false;
        };
        trigger == consumer || (trigger < consumer && self.same.iter().any(|(a, b)| {
            matches!((index(a), index(b)), (Some(i), Some(j)) if i.min(j) == trigger && i.max(j) == consumer)
        }))
    }

    fn variable(&self) -> impl Iterator<Item = &String> {
        self.ranges.keys().chain(self.same.keys()).chain(self.same.values())
    }

    pub(super) fn validate(&self, binding: &Binding, case: &Case) -> Result<(), String> {
        let named = |path: &String| {
            label(path) && pointer(path) && !path.split('/').skip(1).any(|key| status_field(&unescape(key)))
        };
        let exact = |path| case.observe.get(path).filter(|v| signal(v));
        let result = exact(&self.consumer).is_some_and(|value| {
            value.as_str().is_none_or(|text| case.useful(text))
        }) || (!case.control && case.exit_code == 0 && self.ranges.contains_key(&self.consumer));
        if !label(&self.requirement)
            || !label(&case.id)
            || !named(&self.trigger)
            || !named(&self.consumer)
            || self.trigger == self.consumer
            || (self.json_lines && !self.ordered_records())
            || exact(&self.trigger).is_none()
            || !result
            || binding.coverage.values().any(|p| p == &self.consumer)
            || self.same.len() + self.ranges.len() > MAX_FIELDS
            || self.same.iter().any(|(left, right)| left == right)
            || self.variable().any(|path| !named(path) || case.observe.contains_key(path))
            || self.ranges.values().any(|[lo, hi]| lo > hi || !scalar(&json!(lo)) || !scalar(&json!(hi)))
        {
            return Err(INVALID_WITNESS.into());
        }
        Ok(())
    }

    /// The exact fields are checked by the ordinary observe loop. Retain what actually
    /// arrived, including contrary values, without copying arbitrary output into the receipt.
    pub(super) fn observe(&self, report: Option<&Value>, row: &mut Value, misses: &mut Vec<Value>) -> bool {
        let read = |path: &String| report.and_then(|value| value.pointer(path));
        let selected = [&self.trigger, &self.consumer].into_iter().chain(self.variable());
        let mut actual = BTreeMap::new();
        let mut matched = true;
        for path in selected {
            match read(path) {
                Some(value) if signal(value) => { actual.insert(path, value); }
                Some(_) => {
                    matched = false;
                    misses.push(json!({"reason":"invalid_witness_value","pointer":path}));
                }
                None => {
                    matched = false;
                    misses.push(json!({"reason":"missing_witness_value","pointer":path}));
                }
            }
        }
        row["witness"] = json!(self);
        row["witness"]["actual"] = json!(actual);
        for (path, [lo, hi]) in &self.ranges {
            if let Some(value) = read(path)
                && !value.as_i64().is_some_and(|n| *lo <= n && n <= *hi)
            {
                matched = false;
                misses.push(json!({"reason":"outside_witness_range","pointer":path}));
            }
        }
        for (left, right) in &self.same {
            if let Some((a, b)) = read(left).zip(read(right))
                && a != b
            {
                matched = false;
                misses.push(json!({"reason":"witness_join_mismatch","pointer":left,"other":right}));
            }
        }
        matched
    }

    /// Only explicitly constrained scalars may vary. Leave the receipt's actual stream
    /// hashes alone, and retain byte stability for exact cases and positive controls.
    pub(super) fn stable_digest(&self, case: &Case, mut report: Value) -> Option<String> {
        if case.control || case.expected.is_some() || (self.same.is_empty() && self.ranges.is_empty()) {
            return None;
        }
        for path in self.variable() {
            let value = report.pointer_mut(path)?;
            *value = if value.is_string() { Value::String(String::new()) } else { Value::from(0) };
        }
        Some(hex::encode(super::identity::identity(report)))
    }
}
