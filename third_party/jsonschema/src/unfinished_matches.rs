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
