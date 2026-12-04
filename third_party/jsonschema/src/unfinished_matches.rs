//! Regex matches the engine could not finish, such as on reaching the backtrack limit.
//!
//! The real outcome of such a match is either `true` or `false`, so validation runs again under
//! each combination of outcomes, and only what every combination agrees on is reported.
use std::{borrow::Cow, mem, ops::ControlFlow, sync::Arc};

use ahash::AHashMap;
use referencing::Uri;
use serde_json::Value;

use crate::{
    error::{TypeKind, ValidationErrorKind},
    paths::{LazyEvaluationPath, LazyLocation, Location, RefTracker},
    regex::{RegexError, RegexFailureReason},
    LazyInstance, ValidationError,
};

/// Runs past which the outcome of unfinished regex matches is reported as undecided.
const MAX_ASSUMED_RUNS: usize = 64;

/// Identifies a compiled pattern and subject within one recovery search.
type MatchId = usize;

struct AssumedMatch {
    id: MatchId,
    matches: bool,
}

#[cfg(feature = "macros")]
#[derive(Clone, Copy)]
pub(crate) struct GeneratedLocations {
    pub(crate) from: &'static str,
    pub(crate) to: &'static str,
    pub(crate) resource: Option<(&'static str, usize)>,
}

/// Where a regex match happens, for reporting it when the engine cannot finish it.
pub(crate) struct MatchSite {
    schema_path: Location,
    evaluation_path: LazyEvaluationPath,
    absolute_keyword_location: Option<Arc<Uri<String>>>,
    #[cfg(feature = "macros")]
    generated_locations: Box<[GeneratedLocations]>,
    /// `None` where validation does not track the instance location, as in `is_valid`.
    instance_path: Option<Location>,
    /// The `pattern` keyword's source pattern.
    pattern: Option<String>,
}

impl MatchSite {
    pub(crate) fn schema(schema_path: &Location) -> Self {
        MatchSite {
            schema_path: schema_path.clone(),
            evaluation_path: LazyEvaluationPath::SameAsSchemaPath,
            absolute_keyword_location: None,
            #[cfg(feature = "macros")]
            generated_locations: Box::default(),
            instance_path: None,
            pattern: None,
        }
    }

    pub(crate) fn located(
        schema_path: &Location,
        tracker: Option<&RefTracker>,
        instance_path: &LazyLocation,
    ) -> Self {
        MatchSite {
            schema_path: schema_path.clone(),
            evaluation_path: crate::paths::capture_evaluation_path(tracker, schema_path),
            absolute_keyword_location: None,
            #[cfg(feature = "macros")]
            generated_locations: Box::default(),
            instance_path: Some(instance_path.into()),
            pattern: None,
        }
    }

    pub(crate) fn schema_node<F: crate::Json>(node: &crate::node::SchemaNode<F>) -> Self {
        Self::schema(node.location()).with_absolute_location(node.absolute_path())
    }

    pub(crate) fn located_node<F: crate::Json>(
        node: &crate::node::SchemaNode<F>,
        tracker: Option<&RefTracker>,
        instance_path: &LazyLocation,
    ) -> Self {
        Self::located(node.location(), tracker, instance_path)
            .with_absolute_location(node.absolute_path())
    }

    /// A site in generated code, whose schema path arrives escaped.
    #[cfg(feature = "macros")]
    pub(crate) fn escaped(
        schema_path: &str,
        instance_path: Option<Location>,
        generated_locations: Box<[GeneratedLocations]>,
    ) -> Self {
        MatchSite {
            schema_path: Location::from_escaped(schema_path),
            evaluation_path: LazyEvaluationPath::SameAsSchemaPath,
            absolute_keyword_location: None,
            generated_locations,
            instance_path,
            pattern: None,
        }
    }

    pub(crate) fn with_absolute_location(mut self, location: Option<&Arc<Uri<String>>>) -> Self {
        self.absolute_keyword_location = location.cloned();
        self
    }

    pub(crate) fn pattern(mut self, pattern: &str) -> Self {
        self.pattern = Some(pattern.to_owned());
        self
    }
}

pub(crate) struct MatchFailure {
    reason: RegexFailureReason,
    site: MatchSite,
    /// The compiled pattern, named when the site has no `pattern` keyword source.
    compiled: Box<str>,
    /// The string instance of a `pattern` keyword, including synthetic property names.
    subject: Box<str>,
}

impl MatchFailure {
    fn prefer_located(&mut self, site: MatchSite) {
        if self.site.instance_path.is_none() && site.instance_path.is_some() {
            self.site = site;
        }
    }

    fn into_error<'i>(
        self,
        instance_at: impl FnOnce(&Location) -> LazyInstance<'i>,
    ) -> ValidationError<'i> {
        let MatchSite {
            schema_path,
            evaluation_path,
            absolute_keyword_location,
            #[cfg(feature = "macros")]
            generated_locations,
            instance_path,
            pattern,
        } = self.site;
        let instance_path = instance_path.unwrap_or_else(Location::new);
        let instance = if pattern.is_some() {
            LazyInstance::Ready(Cow::Owned(Value::String(self.subject.into())))
        } else {
            instance_at(&instance_path)
        };
        let error = match self.reason {
            RegexFailureReason::FancyRegex(
                error @ fancy_regex::Error::RuntimeError(
                    fancy_regex::RuntimeError::BacktrackLimitExceeded,
                ),
            ) => ValidationError::backtrack_limit(
                schema_path,
                evaluation_path,
                instance_path,
                instance,
                error,
            ),
            RegexFailureReason::FancyRegex(error) => ValidationError::regex_engine_failure(
                schema_path,
                evaluation_path,
                instance_path,
                instance,
                error.to_string(),
            ),
            RegexFailureReason::Panicked => ValidationError::regex_engine_failure(
                schema_path,
                evaluation_path,
                instance_path,
                instance,
                format!(
                    "Regex engine failed to evaluate pattern '{}'",
                    pattern.as_deref().unwrap_or(&self.compiled)
                ),
            ),
        };
        let error = error.with_absolute_keyword_location(absolute_keyword_location);
        #[cfg(feature = "macros")]
        let error = {
            let mut error = error;
            for locations in generated_locations.iter().rev() {
                ValidationError::update_generated_locations(
                    std::slice::from_mut(&mut error),
                    locations.from,
                    locations.to,
                    locations.resource,
                );
            }
            error
        };
        if pattern.is_some() {
            error
        } else {
            error.with_keyword_override("patternProperties")
        }
    }
}

/// Select the failure's actual native node before turning it into an error instance.
pub(crate) fn native_instance_at<'i, F: crate::Json>(
    root: &F::Node<'i>,
    path: &Location,
) -> LazyInstance<'i> {
    use crate::{Array, Node, Object};

    let mut node = root.clone();
    if !path.is_empty() {
        for segment in path.as_str().split('/').skip(1) {
            let next = if let Some(object) = node.as_object() {
                let key = if segment.contains('~') {
                    Cow::Owned(segment.replace("~1", "/").replace("~0", "~"))
                } else {
                    Cow::Borrowed(segment)
                };
                object.get(&F::prepare_key(&key))
            } else if let Some(array) = node.as_array() {
                segment
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| array.elements().nth(index))
            } else {
                None
            };
            let Some(next) = next else {
                return LazyInstance::Ready(Cow::Owned(Value::Null));
            };
            node = next;
        }
    }
    node.lazy_value()
}

/// Older generated callers pass a materialization thunk rather than native traversal.
pub(crate) fn materialized_instance_at<'i>(
    path: &Location,
    root: impl FnOnce() -> LazyInstance<'i>,
) -> LazyInstance<'i> {
    let instance = root();
    if path.is_empty() {
        return instance;
    }
    // A custom materializer may be lossy. Do not panic while reporting the original failure.
    let selected = match instance.into_cow() {
        Cow::Borrowed(root) => root.pointer(path.as_str()).map(Cow::Borrowed),
        Cow::Owned(root) => root.pointer(path.as_str()).cloned().map(Cow::Owned),
    };
    LazyInstance::Ready(selected.unwrap_or(Cow::Owned(Value::Null)))
}

/// Outcomes one run assumes for unfinished matches, and the first one it met without an outcome.
#[derive(Default)]
pub(crate) struct MatchAssumptions {
    assumed: Vec<AssumedMatch>,
    unassumed: Option<Unassumed>,
    /// The match the error reports, and where this run met it with its instance location.
    reported: Option<MatchId>,
    reported_site: Option<MatchSite>,
    /// Interned pairs, kept across runs so later runs skip the matching engine.
    known_unfinished: AHashMap<Box<str>, AHashMap<Box<str>, MatchId>>,
    next_id: MatchId,
}

struct Unassumed {
    id: MatchId,
    /// `None` when met without the engine, in a later run whose failure goes unreported.
    failure: Option<MatchFailure>,
}

impl MatchAssumptions {
    /// Whether a run could not finish matching `pattern` against `subject`.
    pub(crate) fn is_unfinished(&self, pattern: &str, subject: &str) -> bool {
        self.match_id(pattern, subject).is_some()
    }

    fn match_id(&self, pattern: &str, subject: &str) -> Option<MatchId> {
        self.known_unfinished.get(subject)?.get(pattern).copied()
    }

    /// The outcome this run assumes for a match the engine could not finish, or `false` while
    /// recording it for the next run to assume.
    #[cold]
    pub(crate) fn resolve(
        &mut self,
        subject: &str,
        error: impl RegexError,
        site: impl FnOnce() -> MatchSite,
    ) -> bool {
        let pattern = error.pattern();
        let id = if let Some(patterns) = self.known_unfinished.get_mut(subject) {
            *patterns.entry(pattern.into()).or_insert_with(|| {
                let id = self.next_id;
                self.next_id += 1;
                id
            })
        } else {
            let id = self.next_id;
            self.next_id += 1;
            self.known_unfinished.insert(
                subject.into(),
                std::iter::once((pattern.into(), id)).collect(),
            );
            id
        };
        if self.reported.is_none() && self.unassumed.is_none() {
            let site = site();
            let failure = MatchFailure {
                compiled: pattern.into(),
                subject: subject.into(),
                reason: error.into_failure_reason(),
                site,
            };
            self.unassumed = Some(Unassumed {
                id,
                failure: Some(failure),
            });
            return false;
        }
        self.outcome(id, site)
    }

    /// [`Self::resolve`] for a match an earlier run could not finish, without the engine.
    #[cold]
    pub(crate) fn resolve_unfinished(
        &mut self,
        pattern: &str,
        subject: &str,
        site: impl FnOnce() -> MatchSite,
    ) -> bool {
        let id = self
            .match_id(pattern, subject)
            .expect("a known unfinished match has an ID");
        self.outcome(id, site)
    }

    fn outcome(&mut self, id: MatchId, site: impl FnOnce() -> MatchSite) -> bool {
        if let Some(assumed) = self.assumed.iter().find(|assumed| assumed.id == id) {
            if self.reported_site.is_none() && self.reported == Some(id) {
                let site = site();
                if site.instance_path.is_some() {
                    self.reported_site = Some(site);
                }
            }
            return assumed.matches;
        }
        match &mut self.unassumed {
            None => self.unassumed = Some(Unassumed { id, failure: None }),
            // `is_valid` may meet the match before `validate` meets it again with its instance.
            Some(Unassumed {
                id: unfinished,
                failure: Some(failure),
            }) if failure.site.instance_path.is_none() && *unfinished == id => {
                failure.prefer_located(site());
            }
            Some(_) => {}
        }
        false
    }
}

pub(crate) enum RecoveryEnd {
    /// Every possible outcome was visited and the failure is available if no result is shared.
    Complete(MatchFailure),
    /// Too many combinations to try.
    Undecided(MatchFailure),
}

/// Visits only completed outcomes, keeping one path of interned match IDs. A partial run
/// discovering another unresolved match splits its path; its result is never observed.
#[cold]
pub(crate) fn visit_outcomes<T, B>(
    mut run: impl FnMut(&mut Option<Box<MatchAssumptions>>) -> T,
    first: MatchAssumptions,
    mut observe: impl FnMut(T) -> ControlFlow<B>,
) -> ControlFlow<B, RecoveryEnd> {
    let MatchAssumptions {
        unassumed,
        mut known_unfinished,
        mut next_id,
        ..
    } = first;
    let Unassumed {
        id: reported,
        failure,
    } = unassumed.expect("assumptions exist once a run meets an unfinished match");
    let mut failure =
        failure.expect("the first run meets its first unfinished match in the engine");
    let mut assumed = vec![AssumedMatch {
        id: reported,
        matches: false,
    }];
    for _ in 1..MAX_ASSUMED_RUNS {
        let mut slot = Some(Box::new(MatchAssumptions {
            assumed,
            reported: Some(reported),
            known_unfinished,
            next_id,
            ..MatchAssumptions::default()
        }));
        let result = run(&mut slot);
        let mut matches = slot.expect("a run keeps its assumptions");
        assumed = mem::take(&mut matches.assumed);
        known_unfinished = mem::take(&mut matches.known_unfinished);
        next_id = matches.next_id;
        if let Some(site) = matches.reported_site.take() {
            failure.prefer_located(site);
        }
        if let Some(next) = matches.unassumed.take() {
            assumed.push(AssumedMatch {
                id: next.id,
                matches: false,
            });
        } else {
            observe(result)?;
            // False is explored first (as in validation's first pass). After a complete leaf,
            // backtrack to the closest still-unexplored true branch.
            while assumed.last().is_some_and(|item| item.matches) {
                assumed.pop();
            }
            let Some(next) = assumed.last_mut() else {
                return ControlFlow::Continue(RecoveryEnd::Complete(failure));
            };
            next.matches = true;
        }
    }
    ControlFlow::Continue(RecoveryEnd::Undecided(failure))
}

/// Valid only when every completed outcome is valid and there are no unexplored outcomes.
#[cold]
pub(crate) fn validity_under_outcomes(
    run: impl FnMut(&mut Option<Box<MatchAssumptions>>) -> bool,
    first: MatchAssumptions,
) -> bool {
    matches!(
        visit_outcomes(run, first, |valid| {
            if valid {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        }),
        ControlFlow::Continue(RecoveryEnd::Complete(_))
    )
}

/// Intersect errors as each outcome completes, rather than retaining every result.
#[derive(Default)]
pub(crate) struct ErrorIntersection<'i> {
    shared: Option<Vec<ValidationError<'i>>>,
    no_consensus: bool,
}

impl<'i> ErrorIntersection<'i> {
    pub(crate) fn observe(&mut self, mut next: Vec<ValidationError<'i>>) {
        if self.no_consensus {
            return;
        }
        if let Some(shared) = &self.shared {
            if shared.is_empty() && next.is_empty() {
                return;
            }
            let mut by_site =
                AHashMap::<_, (&ValidationError<'_>, Vec<&ValidationError<'_>>)>::with_capacity(
                    shared.len(),
                );
            for error in shared {
                by_site
                    .entry(error_site(error))
                    .and_modify(|(_, duplicates)| duplicates.push(error))
                    .or_insert_with(|| (error, Vec::new()));
            }
            // Keep the most recent outcome's order (and duplicate occurrences).
            next.retain(|error| {
                by_site
                    .get(&error_site(error))
                    .is_some_and(|(first, duplicates)| {
                        same_error_payload(error, first)
                            || duplicates
                                .iter()
                                .any(|candidate| same_error_payload(error, candidate))
                    })
            });
            if next.is_empty() {
                self.no_consensus = true;
                self.shared = None;
                return;
            }
        }
        self.shared = Some(next);
    }

    pub(crate) fn finish(
        self,
        end: RecoveryEnd,
        instance: impl FnOnce(&Location) -> LazyInstance<'i>,
    ) -> Vec<ValidationError<'i>> {
        match end {
            RecoveryEnd::Complete(_) if !self.no_consensus => self.shared.unwrap_or_default(),
            RecoveryEnd::Complete(failure) | RecoveryEnd::Undecided(failure) => {
                vec![failure.into_error(instance)]
            }
        }
    }
}

#[cold]
pub(crate) fn errors_under_outcomes<'i>(
    run: impl FnMut(&mut Option<Box<MatchAssumptions>>) -> Vec<ValidationError<'i>>,
    first: MatchAssumptions,
    instance: impl FnOnce(&Location) -> LazyInstance<'i>,
) -> Vec<ValidationError<'i>> {
    let mut intersection = ErrorIntersection::default();
    let ControlFlow::Continue(end) = visit_outcomes(run, first, |errors| {
        intersection.observe(errors);
        ControlFlow::<std::convert::Infallible>::Continue(())
    });
    intersection.finish(end, instance)
}

fn error_site<'e>(
    error: &'e ValidationError<'_>,
) -> (
    &'e Location,
    &'e Location,
    &'e Location,
    Option<&'e str>,
    mem::Discriminant<ValidationErrorKind>,
) {
    (
        error.instance_path(),
        error.schema_path(),
        error.evaluation_path(),
        error.absolute_keyword_location().map(Uri::as_str),
        mem::discriminant(error.kind()),
    )
}

/// Nested schema errors have their own paths, payloads and sometimes synthetic instances.
fn same_nested_error(left: &ValidationError<'_>, right: &ValidationError<'_>) -> bool {
    error_site(left) == error_site(right) && same_error_payload(left, right)
}

fn same_context(
    left: &[Vec<ValidationError<'static>>],
    right: &[Vec<ValidationError<'static>>],
) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_nested_error(left, right))
        })
}

fn same_error_payload(left: &ValidationError<'_>, right: &ValidationError<'_>) -> bool {
    use ValidationErrorKind as K;

    match (left.kind(), right.kind()) {
        (K::AdditionalItems { limit: a }, K::AdditionalItems { limit: b }) => a == b,
        (K::AdditionalProperties { unexpected: a }, K::AdditionalProperties { unexpected: b })
        | (K::UnevaluatedItems { unexpected: a }, K::UnevaluatedItems { unexpected: b })
        | (
            K::UnevaluatedProperties { unexpected: a },
            K::UnevaluatedProperties { unexpected: b },
        ) => a == b,
        (K::AnyOf { context: a }, K::AnyOf { context: b })
        | (K::OneOfMultipleValid { context: a }, K::OneOfMultipleValid { context: b })
        | (K::OneOfNotValid { context: a }, K::OneOfNotValid { context: b }) => same_context(a, b),
        (K::BacktrackLimitExceeded { error: a }, K::BacktrackLimitExceeded { error: b }) => {
            a.to_string() == b.to_string()
        }
        (K::RegexEngineFailure { message: a }, K::RegexEngineFailure { message: b })
        | (
            K::ContentEncoding {
                content_encoding: a,
            },
            K::ContentEncoding {
                content_encoding: b,
            },
        )
        | (
            K::ContentMediaType {
                content_media_type: a,
            },
            K::ContentMediaType {
                content_media_type: b,
            },
        )
        | (K::Format { format: a }, K::Format { format: b })
        | (K::Pattern { pattern: a }, K::Pattern { pattern: b }) => a == b,
        (K::Constant { expected_value: a }, K::Constant { expected_value: b })
        | (K::Enum { options: a }, K::Enum { options: b }) => a == b,
        (K::Contains, K::Contains)
        | (K::FalseSchema, K::FalseSchema)
        | (K::UniqueItems, K::UniqueItems) => true,
        (
            K::Custom {
                keyword: a,
                message: ma,
            },
            K::Custom {
                keyword: b,
                message: mb,
            },
        ) => a == b && ma == mb && left.instance() == right.instance(),
        (K::ExclusiveMaximum { limit: a }, K::ExclusiveMaximum { limit: b })
        | (K::ExclusiveMinimum { limit: a }, K::ExclusiveMinimum { limit: b })
        | (K::Maximum { limit: a }, K::Maximum { limit: b })
        | (K::Minimum { limit: a }, K::Minimum { limit: b })
        | (K::Not { schema: a }, K::Not { schema: b })
        | (K::Required { property: a }, K::Required { property: b }) => a == b,
        (K::FromUtf8 { error: a }, K::FromUtf8 { error: b }) => a == b,
        (K::MaxItems { limit: a }, K::MaxItems { limit: b })
        | (K::MaxLength { limit: a }, K::MaxLength { limit: b })
        | (K::MaxProperties { limit: a }, K::MaxProperties { limit: b })
        | (K::MinItems { limit: a }, K::MinItems { limit: b })
        | (K::MinLength { limit: a }, K::MinLength { limit: b })
        | (K::MinProperties { limit: a }, K::MinProperties { limit: b }) => a == b,
        (K::MultipleOf { multiple_of: a }, K::MultipleOf { multiple_of: b }) => a == b,
        (K::PropertyNames { error: a }, K::PropertyNames { error: b }) => {
            a.instance() == b.instance() && same_nested_error(a, b)
        }
        (
            K::Type {
                kind: TypeKind::Single(a),
            },
            K::Type {
                kind: TypeKind::Single(b),
            },
        ) => a == b,
        (
            K::Type {
                kind: TypeKind::Multiple(a),
            },
            K::Type {
                kind: TypeKind::Multiple(b),
            },
        ) => a == b,
        (K::Referencing(a), K::Referencing(b)) => a.to_string() == b.to_string(),
        _ => false,
    }
}

// Compatibility for generated and runtime entrypoints until both are migrated to visitors.
pub(crate) enum Outcomes<T> {
    Assumed {
        results: Vec<T>,
        failure: MatchFailure,
    },
    Undecided(MatchFailure),
}

#[cold]
pub(crate) fn assume_each_outcome<T>(
    run: impl FnMut(&mut Option<Box<MatchAssumptions>>) -> T,
    first: MatchAssumptions,
) -> Outcomes<T> {
    let mut results = Vec::new();
    let ControlFlow::Continue(end) = visit_outcomes(run, first, |result| {
        results.push(result);
        ControlFlow::<std::convert::Infallible>::Continue(())
    });
    match end {
        RecoveryEnd::Complete(failure) => Outcomes::Assumed { results, failure },
        RecoveryEnd::Undecided(failure) => Outcomes::Undecided(failure),
    }
}

pub(crate) fn validity(outcomes: Outcomes<bool>) -> bool {
    match outcomes {
        Outcomes::Assumed { results, .. } => results.into_iter().all(|valid| valid),
        Outcomes::Undecided(_) => false,
    }
}

pub(crate) fn errors<'i>(
    outcomes: Outcomes<Vec<ValidationError<'i>>>,
    instance: impl FnOnce() -> LazyInstance<'i>,
) -> Vec<ValidationError<'i>> {
    let mut intersection = ErrorIntersection::default();
    let end = match outcomes {
        Outcomes::Assumed { results, failure } => {
            for errors in results {
                intersection.observe(errors);
            }
            RecoveryEnd::Complete(failure)
        }
        Outcomes::Undecided(failure) => RecoveryEnd::Undecided(failure),
    };
    intersection.finish(end, |path| materialized_instance_at(path, instance))
}

#[cfg(test)]
mod tests {
    use crate::PatternOptions;
    use serde_json::{json, Value};
    use test_case::test_case;

    // With `backtrack_limit(1)` the engine cannot finish matching these against "abc":
    // `(?<=ab)c` would match it and `(?<=x)c` would not.
    const MATCHES: &str = "(?<=ab)c";
    const MISSES: &str = "(?<=x)c";
    const UNDECIDED: &str = "Error executing regex: Max limit for backtracking count exceeded";

    type Outcomes = (bool, Result<(), String>, Vec<String>, (bool, Vec<String>));

    fn validator(schema: &Value) -> crate::Validator {
        crate::options()
            .with_pattern_options(PatternOptions::fancy_regex().backtrack_limit(1))
            .build(schema)
            .expect("schema compiles")
    }

    fn outcomes(schema: &Value, instance: &Value) -> Outcomes {
        let validator = validator(schema);
        let evaluation = validator.evaluate(instance);
        (
            validator.is_valid(instance),
            validator
                .validate(instance)
                .map_err(|error| error.to_string()),
            validator
                .iter_errors(instance)
                .map(|error| error.to_string())
                .collect(),
            (
                evaluation.is_valid(),
                evaluation
                    .iter_errors()
                    .map(|entry| entry.error.to_string())
                    .collect(),
            ),
        )
    }

    #[test]
    fn validity_stops_at_the_first_complete_invalid_leaf() {
        use super::{validity_under_outcomes, MatchAssumptions, MatchSite};
        use crate::{paths::Location, regex::FancyRegexError};

        const SUBJECTS: [&str; 5] = ["one", "two", "three", "four", "five"];
        let location = Location::new();
        let mut first = MatchAssumptions::default();
        for subject in SUBJECTS {
            first.resolve(
                subject,
                FancyRegexError::Engine {
                    error: fancy_regex::Error::RuntimeError(
                        fancy_regex::RuntimeError::BacktrackLimitExceeded,
                    ),
                    pattern: MATCHES.into(),
                },
                || MatchSite::schema(&location),
            );
        }
        let mut retries = 0;
        let valid = validity_under_outcomes(
            |slot| {
                retries += 1;
                let matches = slot.as_mut().expect("initialized");
                for subject in SUBJECTS {
                    matches.resolve_unfinished(MATCHES, subject, || MatchSite::schema(&location));
                }
                false
            },
            first,
        );
        assert!(!valid);
        // A false return before all five matches were assigned was not a complete leaf.
        assert_eq!(retries, SUBJECTS.len());
    }

    #[test]
    fn recovery_work_keeps_one_compact_path_and_one_subject_entry() {
        use super::{visit_outcomes, MatchAssumptions, MatchSite, RecoveryEnd};
        use crate::{paths::Location, regex::FancyRegexError};
        use std::ops::ControlFlow;

        let location = Location::new();
        let subject = "s".repeat(1024);
        let patterns: Vec<_> = (0..256).map(|number| format!("pattern {number}")).collect();
        let mut first = MatchAssumptions::default();
        for pattern in &patterns {
            first.resolve(
                &subject,
                FancyRegexError::Engine {
                    error: fancy_regex::Error::RuntimeError(
                        fancy_regex::RuntimeError::BacktrackLimitExceeded,
                    ),
                    pattern: pattern.as_str().into(),
                },
                || MatchSite::schema(&location),
            );
        }
        assert_eq!(first.known_unfinished.len(), 1);
        assert_eq!(
            first.known_unfinished[subject.as_str()].len(),
            patterns.len()
        );

        let mut retries = 0;
        let mut complete = 0;
        let mut max_path = 0;
        let end = visit_outcomes(
            |slot| {
                retries += 1;
                let matches = slot.as_mut().expect("initialized");
                max_path = max_path.max(matches.assumed.len());
                for pattern in &patterns[..5] {
                    matches.resolve_unfinished(pattern, &subject, || MatchSite::schema(&location));
                }
            },
            first,
            |()| {
                complete += 1;
                ControlFlow::<std::convert::Infallible>::Continue(())
            },
        );
        assert!(matches!(
            end,
            ControlFlow::Continue(RecoveryEnd::Complete(_))
        ));
        assert_eq!((retries, complete, max_path), (62, 32, 5));
    }

    #[test]
    fn keeps_only_consistent_nested_branch_errors() {
        // Both outcomes fail anyOf with the same message, but not the same inner error.
        let schema = json!({"anyOf": [{
            "if": {"pattern": MATCHES}, "then": {"const": "one"}, "else": {"const": "two"}
        }]});
        let instance = json!("abc");
        let validator = validator(&schema);
        assert!(matches!(
            validator.validate(&instance).expect_err("invalid").kind(),
            crate::error::ValidationErrorKind::BacktrackLimitExceeded { .. },
        ));
        assert_eq!(validator.iter_errors(&instance).count(), 1);

        // Identical nested errors are still kept with their structured context.
        let schema = json!({
            "pattern": MATCHES,
            "anyOf": [{"type": "integer"}, {"type": "array"}],
        });
        let stable = self::validator(&schema);
        let error = stable.validate(&instance).expect_err("invalid");
        let crate::error::ValidationErrorKind::AnyOf { context } = error.kind() else {
            panic!("expected the shared anyOf error");
        };
        assert_eq!(context.len(), 2);
        assert!(context.iter().all(|branch| branch.len() == 1));
    }

    #[test_case(json!({"propertyNames": {"pattern": MATCHES}}) ; "direct")]
    #[test_case(json!({"not": {"propertyNames": {"pattern": MATCHES}}}) ; "not")]
    #[test_case(json!({"anyOf": [{"propertyNames": {"pattern": MATCHES}}, false]}) ; "anyOf")]
    #[test_case(json!({
        "$defs": {"name": {"pattern": MATCHES}},
        "propertyNames": {"$ref": "#/$defs/name"}
    }) ; "reference")]
    fn unresolved_property_name_reports_the_synthetic_string(schema: Value) {
        let instance = json!({"abc/~": "not the property name"});
        let validator = validator(&schema);
        let error = validator.validate(&instance).expect_err("unresolved");
        assert_eq!(error.to_string(), UNDECIDED);
        assert_eq!(error.instance().as_ref(), &json!("abc/~"));
        assert_eq!(error.instance_path().as_str(), "");
    }

    #[test]
    fn recovery_keeps_root_and_shared_error_resource_locations() {
        let instance = json!("abc");
        let schema = json!({
            "$id": "https://example.test/root",
            "pattern": MATCHES,
            "maxLength": 1,
        });
        let evaluation = validator(&schema).evaluate(&instance);
        let output = serde_json::to_value(evaluation.list()).expect("serializes");
        assert!(output["details"][0]["schemaLocation"]
            .as_str()
            .expect("root location")
            .starts_with("https://example.test/root"));
        let entry = evaluation.iter_errors().next().expect("shared error");
        assert_eq!(
            entry.schema_location,
            "https://example.test/root#/maxLength"
        );
        assert_eq!(
            entry.absolute_keyword_location.expect("absolute").as_str(),
            "https://example.test/root#/maxLength"
        );
    }

    #[test]
    fn synthesized_error_has_the_external_resource_location() {
        let instance = json!({"x": "abc"});
        let schema = json!({"properties": {"x": {"$ref": "part"}}});
        let registry = crate::Registry::new()
            .add(
                "https://example.test/part",
                crate::Resource::from_contents(json!({"pattern": MATCHES})),
            )
            .expect("resource accepted")
            .prepare()
            .expect("registry builds");
        let validator = crate::options()
            .with_registry(&registry)
            .with_base_uri("https://example.test/root")
            .with_pattern_options(PatternOptions::fancy_regex().backtrack_limit(1))
            .build(&schema)
            .expect("schema builds");
        let error = validator.validate(&instance).expect_err("unresolved");
        assert_eq!(
            error.evaluation_path().as_str(),
            "/properties/x/$ref/pattern"
        );
        assert_eq!(
            error
                .absolute_keyword_location()
                .expect("absolute")
                .as_str(),
            "https://example.test/part#/pattern"
        );
        let evaluation = validator.evaluate(&instance);
        let entry = evaluation.iter_errors().next().expect("engine error");
        assert_eq!(entry.schema_location, "https://example.test/part#/pattern");
    }

    #[test]
    fn evaluation_keeps_invariant_annotations_without_speculative_ones() {
        let schema = json!({
            "title": "root",
            "allOf": [{"title": "independent"}],
            "anyOf": [
                {"title": "uncertain", "pattern": MATCHES},
                {"title": "stable branch", "type": "string"},
            ],
        });
        let evaluation = validator(&schema).evaluate(&json!("abc"));
        assert!(evaluation.is_valid());
        let mut titles: Vec<_> = evaluation
            .iter_annotations()
            .filter_map(|entry| entry.annotations.value().get("title")?.as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, ["independent", "root", "stable branch"]);
    }

    #[test]
    fn recovery_looks_up_the_selected_node_with_an_escaped_path() {
        let instance = json!({"a~/": [{"key": "value"}]});
        let path = crate::paths::Location::new()
            .join("a~/")
            .join(0)
            .join("key");
        let selected = super::native_instance_at::<crate::SerdeJson>(&&instance, &path);
        assert_eq!(selected.get().as_ref(), &json!("value"));
    }

    #[test]
    fn lossy_materialized_instance_does_not_panic_during_error_recovery() {
        let path = crate::paths::Location::new().join("missing");
        let selected =
            super::materialized_instance_at(&path, || crate::LazyInstance::from(&Value::Null));
        assert_eq!(selected.get().as_ref(), &Value::Null);
    }

    #[test]
    fn regex_runtime_errors_keep_their_actual_classification() {
        use super::{MatchFailure, MatchSite};
        use crate::{paths::Location, regex::RegexFailureReason};

        let failure = MatchFailure {
            reason: RegexFailureReason::FancyRegex(fancy_regex::Error::RuntimeError(
                fancy_regex::RuntimeError::StackOverflow,
            )),
            site: MatchSite::schema(&Location::new()).pattern(MATCHES),
            compiled: MATCHES.into(),
            subject: "abc".into(),
        };
        let error = failure.into_error(|_| panic!("a pattern already knows the instance"));
        assert!(matches!(
            error.kind(),
            crate::error::ValidationErrorKind::RegexEngineFailure { .. }
        ));
    }

    fn undecided() -> Outcomes {
        (
            false,
            Err(UNDECIDED.to_owned()),
            vec![UNDECIDED.to_owned()],
            (false, vec![UNDECIDED.to_owned()]),
        )
    }

    fn valid() -> Outcomes {
        (true, Ok(()), Vec::new(), (true, Vec::new()))
    }

    #[test_case(
        &json!({"not": {"pattern": MATCHES}}),
        &json!({"valid": false, "details": [
            {"valid": false, "evaluationPath": "", "schemaLocation": "", "instanceLocation": ""},
            {
                "valid": false,
                "evaluationPath": "/not/pattern",
                "schemaLocation": "/not/pattern",
                "instanceLocation": "",
                "errors": {"pattern": UNDECIDED}
            }
        ]}) ;
        "undecided"
    )]
    #[test_case(
        &json!({"pattern": MATCHES, "maxLength": 1}),
        &json!({"valid": false, "details": [
            {"valid": false, "evaluationPath": "", "schemaLocation": "", "instanceLocation": ""},
            {
                "valid": false,
                "evaluationPath": "/maxLength",
                "schemaLocation": "/maxLength",
                "instanceLocation": "",
                "errors": {"maxLength": "\"abc\" is longer than 1 character"}
            }
        ]}) ;
        "shared error"
    )]
    #[test_case(
        &json!({"anyOf": [{"pattern": MATCHES}, {"type": "string"}]}),
        &json!({"valid": true, "details": [
            {"valid": true, "evaluationPath": "", "schemaLocation": "", "instanceLocation": ""}
        ]}) ;
        "valid under every outcome"
    )]
    fn unfinished_match_evaluation_keeps_only_what_every_outcome_shares(
        schema: &Value,
        expected: &Value,
    ) {
        let evaluation = validator(schema).evaluate(&json!("abc"));
        assert_eq!(
            &serde_json::to_value(evaluation.list()).expect("serializes"),
            expected
        );
    }

    #[test_case(&json!({"not": {"pattern": MATCHES}}), &json!("abc") ; "not over a match")]
    #[test_case(&json!({"not": {"pattern": MISSES}}), &json!("abc") ; "not over a miss")]
    #[test_case(&json!({"if": {"pattern": MATCHES}, "then": {"maxLength": 1}}), &json!("abc") ; "if picks the branch")]
    #[test_case(&json!({"oneOf": [{"pattern": MATCHES}, {"type": "string"}]}), &json!("abc") ; "oneOf counts the branch")]
    #[test_case(&json!({"patternProperties": {MATCHES: {"type": "integer"}}}), &json!({"abc": "x"}) ; "patternProperties applies the subschema")]
    #[test_case(
        &json!({"patternProperties": {MATCHES: {"type": "integer"}, "^z": true}}),
        &json!({"abc": "x"}) ;
        "patternProperties with several patterns"
    )]
    #[test_case(
        &json!({"patternProperties": {MATCHES: true}, "additionalProperties": false}),
        &json!({"abc": 1}) ;
        "additionalProperties excludes the key"
    )]
    #[test_case(
        &json!({"patternProperties": {MATCHES: {"type": "integer"}}, "additionalProperties": {"type": "string"}}),
        &json!({"abc": 1}) ;
        "additionalProperties schema"
    )]
    #[test_case(
        &json!({"properties": {"abc": true}, "patternProperties": {MATCHES: {"type": "integer"}}, "additionalProperties": false}),
        &json!({"abc": "x"}) ;
        "patternProperties over a declared property with additionalProperties false"
    )]
    #[test_case(
        &json!({"properties": {"abc": true}, "patternProperties": {MATCHES: {"type": "integer"}}, "additionalProperties": {}}),
        &json!({"abc": "x"}) ;
        "patternProperties over a declared property with additionalProperties schema"
    )]
    #[test_case(
        &json!({"properties": {"q": true}, "patternProperties": {MATCHES: true}, "additionalProperties": false}),
        &json!({"abc": 1}) ;
        "undeclared property with additionalProperties false"
    )]
    #[test_case(
        &json!({
            "properties": {"q": true},
            "patternProperties": {MATCHES: {"type": "integer"}},
            "additionalProperties": {"type": "string"}
        }),
        &json!({"abc": 1}) ;
        "undeclared property with additionalProperties schema"
    )]
    #[test_case(
        &json!({"patternProperties": {MATCHES: true}, "unevaluatedProperties": false}),
        &json!({"abc": 1}) ;
        "unevaluatedProperties excludes the key"
    )]
    fn unfinished_match_that_decides_the_outcome_is_an_error(schema: &Value, instance: &Value) {
        assert_eq!(outcomes(schema, instance), undecided());
    }

    #[test_case(&json!({"anyOf": [{"pattern": MATCHES}, {"type": "string"}]}) ; "anyOf with an accepting branch")]
    #[test_case(&json!({"anyOf": [{"pattern": MATCHES}, {"not": {"pattern": MATCHES}}]}) ; "anyOf over a match and its negation")]
    #[test_case(
        &json!({"if": {"pattern": MATCHES}, "then": {"minLength": 1}, "else": {"minLength": 1}}) ;
        "if with equal branches"
    )]
    fn unfinished_match_that_does_not_decide_the_outcome_is_ignored(schema: &Value) {
        assert_eq!(outcomes(schema, &json!("abc")), valid());
    }

    #[test]
    fn unfinished_match_keeps_the_errors_every_outcome_shares() {
        let schema = json!({"pattern": MATCHES, "maxLength": 1});
        let error = r#""abc" is longer than 1 character"#.to_owned();
        assert_eq!(
            outcomes(&schema, &json!("abc")),
            (
                false,
                Err(error.clone()),
                vec![error.clone()],
                (false, vec![error])
            )
        );
    }

    #[test]
    fn too_many_unfinished_matches_is_an_error() {
        let branches: Vec<Value> = "defghijk"
            .chars()
            .map(|letter| json!({"anyOf": [{"pattern": format!("(?<={letter})c")}, {"type": "string"}]}))
            .collect();
        assert_eq!(
            outcomes(&json!({"allOf": branches}), &json!("abc")),
            undecided()
        );
    }

    #[test_case(
        &json!({"properties": {"x": {"pattern": MATCHES}}}),
        &json!({"x": "abc"}),
        ("/properties/x/pattern", "/properties/x/pattern", "/x", json!("abc")) ;
        "pattern"
    )]
    #[test_case(
        &json!({"$defs": {"s": {"pattern": MATCHES}}, "properties": {"x": {"$ref": "#/$defs/s"}}}),
        &json!({"x": "abc"}),
        ("/$defs/s/pattern", "/properties/x/$ref/pattern", "/x", json!("abc")) ;
        "pattern behind a reference"
    )]
    #[test_case(
        &json!({"properties": {"o": {"patternProperties": {MATCHES: {"type": "integer"}}}}}),
        &json!({"o": {"abc": "x"}}),
        (
            "/properties/o/patternProperties/(?<=ab)c",
            "/properties/o/patternProperties/(?<=ab)c",
            "/o",
            json!({"abc": "x"}),
        ) ;
        "patternProperties"
    )]
    #[test_case(
        &json!({"properties": {"o": {"patternProperties": {MATCHES: true}, "additionalProperties": false}}}),
        &json!({"o": {"abc": 1}}),
        (
            "/properties/o/patternProperties/(?<=ab)c",
            "/properties/o/patternProperties/(?<=ab)c",
            "/o",
            json!({"abc": 1}),
        ) ;
        "additionalProperties"
    )]
    #[test_case(
        &json!({"properties": {"o": {"patternProperties": {MATCHES: true}, "unevaluatedProperties": false}}}),
        &json!({"o": {"abc": 1}}),
        (
            "/properties/o/patternProperties/(?<=ab)c",
            "/properties/o/patternProperties/(?<=ab)c",
            "/o",
            json!({"abc": 1}),
        ) ;
        "unevaluatedProperties"
    )]
    #[test_case(
        &json!({"properties": {"a": {"not": {"not": {"pattern": MATCHES}}}, "b": {"pattern": MATCHES}}}),
        &json!({"a": "abc", "b": "abc"}),
        (
            "/properties/b/pattern",
            "/properties/b/pattern",
            "/b",
            json!("abc"),
        ) ;
        "pattern met with its instance only under an assumed outcome"
    )]
    fn unfinished_match_error_points_at_the_match(
        schema: &Value,
        instance: &Value,
        expected: (&str, &str, &str, Value),
    ) {
        let error = validator(schema).validate(instance).expect_err("undecided");
        assert_eq!(
            (
                error.schema_path().to_string(),
                error.evaluation_path().to_string(),
                error.instance_path().to_string(),
                error.instance().clone().into_owned(),
                error.to_string(),
            ),
            (
                expected.0.to_owned(),
                expected.1.to_owned(),
                expected.2.to_owned(),
                expected.3,
                UNDECIDED.to_owned(),
            )
        );
    }

    // 30 `a`s and a `!` need more than 5,000 backtracking steps for `^(a|a)*\1b`.
    fn costly(index: usize) -> Value {
        Value::String(format!("{}!", "a".repeat(30 + index)))
    }

    fn costly_items_validator() -> crate::Validator {
        crate::options()
            .with_pattern_options(PatternOptions::fancy_regex().backtrack_limit(5_000))
            .build(&json!({"items": {"pattern": "^(a|a)*\\1b"}}))
            .expect("schema compiles")
    }

    // Comparing every error of one run with every error of another takes minutes at this size.
    #[test]
    fn errors_beside_an_unfinished_match_are_matched_across_runs_in_linear_time() {
        const FAILING: usize = 100_000;
        let instance: Value = std::iter::once(costly(0))
            .chain((0..FAILING).map(|index| json!(format!("x{index}"))))
            .collect();
        assert_eq!(
            costly_items_validator().iter_errors(&instance).count(),
            FAILING
        );
    }

    // Matching each costly string again in every run hits the backtrack limit once per run.
    #[test]
    fn unfinished_matches_are_not_matched_again_in_later_runs() {
        let instance: Value = (0..300).map(costly).collect();
        let errors: Vec<String> = costly_items_validator()
            .iter_errors(&instance)
            .map(|error| error.to_string())
            .collect();
        assert_eq!(errors, vec![UNDECIDED.to_owned()]);
    }
}
