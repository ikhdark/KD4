//! Owns the filter expression of a query.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::structured::Filter;
use super::MIB;
use super::Result;

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Predicate {
    All { all: Vec<Self> },
    Any { any: Vec<Self> },
    Not { not: Box<Self> },
    Regex { pointer: String, regex: String },
    In { pointer: String, r#in: Vec<Value> },
    Leaf(Filter),
    Equality {
        #[serde(deserialize_with = "equality_filter")]
        eq: Filter,
    },
}

fn equality_filter<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Filter, D::Error> {
    let (pointer, value) = <(String, Value)>::deserialize(deserializer)?;
    Ok(Filter {
        pointer,
        op: crate::structured::Operator::Eq,
        value: Some(value),
    })
}

pub(super) type Patterns = BTreeMap<String, regex::Regex>;

const MAX_REGEX_BYTES: usize = 1024;

const REGEX_FILTER_RECOVERY: &str =
    "Use a supported equivalent predicate. An exact in filter is equivalent only for membership in a complete set of whole string values. If no supported equivalent is available, evaluate the original predicate on the full fields of the original record population.";

fn invalid_query_regex(error: impl std::fmt::Display) -> String {
    format!("Invalid Rust regex (1 MiB compile limit, no lookaround or backreferences): {error}. {REGEX_FILTER_RECOVERY}")
}

fn regex_field_too_large() -> String {
    format!("Regex field exceeds {} bytes. {REGEX_FILTER_RECOVERY}", crate::ARTIFACT_REGEX_MAX_SEARCH_BYTES)
}

impl Predicate {
    pub(super) fn prepare(&self, paths: &mut BTreeSet<String>, patterns: &mut Patterns) -> Result<()> {
        match self {
            Self::All { all: items } | Self::Any { any: items } => {
                for p in items {
                    p.prepare(paths, patterns)?;
                }
            }
            Self::Not { not } => not.prepare(paths, patterns)?,
            Self::Regex { pointer, regex } => {
                if regex.len() > MAX_REGEX_BYTES || patterns.len() >= 8 {
                    return Err(format!("Use at most eight regex filters of at most {MAX_REGEX_BYTES} bytes each. {REGEX_FILTER_RECOVERY}"));
                }
                patterns.insert(
                    regex.clone(),
                    regex::RegexBuilder::new(regex)
                        .size_limit(MIB)
                        .dfa_size_limit(MIB)
                        .build()
                        .map_err(invalid_query_regex)?,
                );
                paths.insert(pointer.clone());
            }
            Self::In { pointer, .. } => {
                paths.insert(pointer.clone());
            }
            Self::Leaf(f) | Self::Equality { eq: f } => {
                if !f.has_valid_operand() {
                    return Err("invalid filter operand".into());
                }
                paths.insert(f.pointer.clone());
            }
        }
        Ok(())
    }
    /// The outcome if the `known` pointers of `row` settle it, whatever the other fields hold.
    pub(super) fn decided(&self, row: &Value, patterns: &Patterns, known: &[&str]) -> Option<bool> {
        // `stop` from any item settles the list; the opposite needs every item.
        let list = |items: &[Self], stop: bool| {
            let mut settled = true;
            for item in items {
                match item.decided(row, patterns, known) {
                    Some(outcome) if outcome == stop => return Some(stop),
                    Some(_) => {}
                    None => settled = false,
                }
            }
            settled.then_some(!stop)
        };
        match self {
            Self::All { all } => list(all, false),
            Self::Any { any } => list(any, true),
            Self::Not { not } => not.decided(row, patterns, known).map(|outcome| !outcome),
            Self::Regex { pointer, .. } | Self::In { pointer, .. }
            | Self::Leaf(Filter { pointer, .. }) | Self::Equality { eq: Filter { pointer, .. } } =>
                known.contains(&pointer.as_str()).then(|| self.accepts(row, patterns).ok()).flatten(),
        }
    }

    pub(super) fn accepts(&self, row: &Value, patterns: &Patterns) -> Result<bool> {
        match self {
            Self::All { all } => {
                for p in all {
                    if !p.accepts(row, patterns)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Any { any } => {
                for p in any {
                    if p.accepts(row, patterns)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Not { not } => Ok(!not.accepts(row, patterns)?),
            Self::Regex { pointer, regex } => {
                let Some(s) = row.pointer(pointer).and_then(Value::as_str) else {
                    return Ok(false);
                };
                if s.len() > crate::ARTIFACT_REGEX_MAX_SEARCH_BYTES {
                    return Err(regex_field_too_large());
                }
                Ok(patterns[regex].is_match(s))
            }
            Self::In { pointer, r#in } => {
                Ok(row.pointer(pointer).is_some_and(|v| r#in.contains(v)))
            }
            Self::Leaf(f) | Self::Equality { eq: f } => crate::structured::matches(row, f),
        }
    }
}
