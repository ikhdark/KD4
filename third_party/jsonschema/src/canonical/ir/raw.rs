use std::{
    cmp::Ordering,
    hash::{Hash, Hasher},
    sync::Arc,
};

use serde_json::{Map, Number, Value};
use strum::{IntoStaticStr, VariantArray};

/// What stopped a run from modeling a document.
///
/// Exhaustive on purpose: a new reason must break every consumer that reads it, the bindings
/// included, rather than reaching a runtime fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, IntoStaticStr, VariantArray)]
#[strum(serialize_all = "snake_case")]
pub enum RawReason {
    /// The `$schema` names a dialect this build does not know.
    UnknownDialect,
    /// A subschema holds a construct the canonical form does not model.
    Unmodeled,
    /// The run took every intersection it was allowed.
    OutgrewIntersections,
    /// A conditional split asked for more cases than the run was allowed.
    OutgrewCases,
    /// An intersection the canonical form cannot write exactly.
    InexactIntersection,
}

/// Verbatim schema document with document-identity Eq/Ord/Hash: `1` and `1.0` are distinct, unlike
/// JSON value equality.
///
/// The reason and pointer ride along for a caller to read; a node is told apart by its document
/// alone, since two runs that gave up differently on the same document accept the same values.
#[derive(Debug, Clone)]
pub(crate) struct RawJson {
    value: Arc<Value>,
    reason: RawReason,
    pointer: Option<Arc<str>>,
}

impl RawJson {
    #[must_use]
    pub(crate) fn new(value: Value, reason: RawReason, pointer: Option<Arc<str>>) -> Self {
        Self {
            value: Arc::new(value),
            reason,
            pointer,
        }
    }

    #[must_use]
    pub(crate) fn get(&self) -> &Value {
        &self.value
    }

    #[must_use]
    pub(crate) fn reason(&self) -> RawReason {
        self.reason
    }

    #[must_use]
    pub(crate) fn pointer(&self) -> Option<&str> {
        self.pointer.as_deref()
    }
}

impl PartialEq for RawJson {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl Eq for RawJson {}

impl Hash for RawJson {
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_value(&self.value, state);
    }
}

impl PartialOrd for RawJson {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RawJson {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_values(&self.value, &other.value)
    }
}

pub(crate) fn hash_value<H: Hasher>(value: &Value, state: &mut H) {
    value.hash(state);
}

pub(crate) fn compare_values(left: &Value, right: &Value) -> Ordering {
    fn rank(value: &Value) -> u8 {
        match value {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Number(_) => 2,
            Value::String(_) => 3,
            Value::Array(_) => 4,
            Value::Object(_) => 5,
        }
    }
    match (left, right) {
        (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
        (Value::Number(left), Value::Number(right)) => compare_numbers(left, right),
        (Value::String(left), Value::String(right)) => left.cmp(right),
        (Value::Array(left), Value::Array(right)) => {
            for (left, right) in left.iter().zip(right) {
                let ordering = compare_values(left, right);
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            left.len().cmp(&right.len())
        }
        (Value::Object(left), Value::Object(right)) => compare_objects(left, right),
        (left, right) => rank(left).cmp(&rank(right)),
    }
}

fn compare_objects(left: &Map<String, Value>, right: &Map<String, Value>) -> Ordering {
    fn compare_entries<'a>(
        left: impl Iterator<Item = (&'a String, &'a Value)>,
        right: impl Iterator<Item = (&'a String, &'a Value)>,
    ) -> Ordering {
        let mut left = left;
        let mut right = right;
        loop {
            match (left.next(), right.next()) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some((lk, lv)), Some((rk, rv))) => {
                    let ordering = lk.cmp(rk).then_with(|| compare_values(lv, rv));
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                }
            }
        }
    }

    // The default serde_json backend is already sorted. With preserve_order, only
    // sort the side that needs it, without mutating the verbatim document.
    let mut left_sorted = None;
    let mut right_sorted = None;
    for (map, scratch) in [(left, &mut left_sorted), (right, &mut right_sorted)] {
        if !map.keys().is_sorted() {
            let mut entries = Vec::from_iter(map);
            entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
            *scratch = Some(entries);
        }
    }
    match (left_sorted, right_sorted) {
        (None, None) => compare_entries(left.iter(), right.iter()),
        (Some(l), None) => compare_entries(l.into_iter(), right.iter()),
        (None, Some(r)) => compare_entries(left.iter(), r.into_iter()),
        (Some(l), Some(r)) => compare_entries(l.into_iter(), r.into_iter()),
    }
}

/// Where a string sits among values ordered by [`compare_values`], without wrapping the string as a
/// [`Value`] first.
pub(crate) fn compare_value_to_str(value: &Value, text: &str) -> Ordering {
    match value {
        Value::String(member) => member.as_str().cmp(text),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ordering::Less,
        Value::Array(_) | Value::Object(_) => Ordering::Greater,
    }
}

fn number_tag(number: &Number) -> u8 {
    if number.as_u64().is_some() {
        0
    } else if number.as_i64().is_some() {
        1
    } else if number.as_f64().is_some() {
        2
    } else {
        // Under `arbitrary-precision`, numerals outside the f64 range.
        3
    }
}

fn compare_numbers(left: &Number, right: &Number) -> Ordering {
    fn ordered_bits(number: f64) -> u64 {
        // serde_json's float-backed Number equates the two signed zeros.
        if number == 0.0 {
            0
        } else {
            number.to_bits()
        }
    }

    match (number_tag(left), number_tag(right)) {
        (0, 0) => left.as_u64().cmp(&right.as_u64()),
        (1, 1) => left.as_i64().cmp(&right.as_i64()),
        (2, 2) => left
            .as_f64()
            .map(ordered_bits)
            .cmp(&right.as_f64().map(ordered_bits)),
        (3, 3) => Ordering::Equal,
        (left, right) => left.cmp(&right),
    }
    // Arbitrary-precision Number compares the original spelling, not the
    // approximation used to order floats. Do not break ties for equal Numbers.
    .then_with(|| {
        if left == right {
            Ordering::Equal
        } else {
            left.to_string().cmp(&right.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasher, RandomState};

    use super::{compare_values, Ordering, RawJson, RawReason, Value};

    fn assert_equal_identity(left: Value, right: Value) {
        let left = RawJson::new(left, RawReason::Unmodeled, None);
        let right = RawJson::new(right, RawReason::Unmodeled, None);
        let hasher = RandomState::new();
        assert_eq!(left, right);
        assert_eq!(hasher.hash_one(&left), hasher.hash_one(&right));
        assert_eq!(left.cmp(&right), Ordering::Equal);
    }

    #[test]
    fn raw_signed_zeros_follow_the_active_number_identity() {
        let left = serde_json::json!({"x":[0.0]});
        let right = serde_json::json!({"x":[-0.0]});
        // serde_json's arbitrary_precision can be enabled independently by a downstream crate.
        if left == right {
            let neighbor = serde_json::json!({"x":[-1.0]});
            assert_eq!(
                compare_values(&left, &neighbor),
                compare_values(&right, &neighbor)
            );
            assert_equal_identity(left, right);
        } else {
            assert_ne!(compare_values(&left, &right), Ordering::Equal);
        }
    }

    #[test]
    fn raw_object_order_is_not_identity() {
        let left = serde_json::from_str(r#"{"x":[{"a":1,"b":2}],"y":null}"#).unwrap();
        let right = serde_json::from_str(r#"{"y":null,"x":[{"b":2,"a":1}]}"#).unwrap();
        assert_equal_identity(left, right);
    }

    #[test]
    fn raw_retains_integer_and_decimal_number_identity() {
        let integer = serde_json::from_str("1").unwrap();
        let decimal = serde_json::from_str("1.0").unwrap();
        assert_ne!(compare_values(&integer, &decimal), Ordering::Equal);
    }
}
