use super::PreviousSectionState;
use super::RetainedSectionContext;
use super::WorldStateSection;
use crate::instruction_snapshot::AgentsMdFreshness;
use crate::context::ContextualUserFragment;
use crate::context::InternalContextSource;
use crate::context::InternalModelContextFragment;
use crate::context::UserInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::borrow::Cow;
use std::sync::Arc;

const REPLACEMENT_NOTICE: &str =
    "These AGENTS.md instructions replace all previously provided AGENTS.md instructions.";
const GLOBAL_SUPERSESSION_NOTICE: &str = "The current host/global snapshot supersedes any global instructions in the retained aggregate, including when the current snapshot supplies no global instructions. Retained project restrictions keep their original scope.";
/// A line diff is hidden context, not the repository slot: retiring superseded
/// slots must keep the complete body it applies to.
const UPDATE_SOURCE: &str = "agents_md_update";
const UPDATE_OPEN: &str = "<codex_internal_context source=\"agents_md_update\">";
const UPDATE_CLOSE: &str = "</codex_internal_context>";
const UPDATE_IDENTITY: &str = "(diff identity: base ";
/// A changed body is sent as a line diff only when the diff is at most this
/// large and at most half the size of the body.
const MAX_UPDATE_BYTES: usize = 4 * 1024;
/// Past this the diff is coarser but still exact.
const DIFF_DEADLINE: std::time::Duration = std::time::Duration::from_millis(100);

/// Why a changed body is delivered complete instead of as a line diff.
/// Attribution for diagnostics only; it never takes part in the choice.
#[derive(Clone, Copy)]
struct FullBodyFallback {
    reason: &'static str,
    /// How long the diff ran, when one was computed. The diff library does not
    /// report a coarsened result, so reaching `DIFF_DEADLINE` here is the only
    /// evidence that the deadline shaped a diff refused for its size.
    diff_elapsed: Option<std::time::Duration>,
}

impl FullBodyFallback {
    const fn before_diff(reason: &'static str) -> Self {
        Self {
            reason,
            diff_elapsed: None,
        }
    }
}

/// Why the compact prompt format could not carry a computed diff.
enum LineDiffRefusal {
    Size,
    /// A CR line ending, or a changed line without its terminator.
    LineTerminators,
    Empty,
}

/// The AGENTS.md instructions currently visible to the model.
#[derive(Clone, Debug)]
pub struct AgentsMdState {
    instructions: Option<UserInstructions>,
    freshness: AgentsMdFreshness,
    source_snapshot: Option<Arc<serde_json::Value>>,
    retained_contributions: Vec<LegacyAgentsMd>,
    recovered_current: Option<LegacyAgentsMd>,
    instructions_are_recovered_aggregate: bool,
}

impl Default for AgentsMdState {
    fn default() -> Self {
        Self::from_instructions(None, AgentsMdFreshness::Refreshed)
    }
}

/// Persisted model-visible AGENTS.md state and the freshness of its filesystem observation.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentsMdSnapshot {
    directory: Option<String>,
    text: Option<String>,
    #[serde(default)]
    freshness: AgentsMdFreshness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_snapshot: Option<Arc<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_retained: Option<LegacyAgentsMd>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retained_contributions: Vec<LegacyAgentsMd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    current_contribution: Option<LegacyAgentsMd>,
}

impl AgentsMdSnapshot {
    fn has_retained_contributions(&self) -> bool {
        self.legacy_retained.is_some() || !self.retained_contributions.is_empty()
    }

    fn observation_scope(&self) -> Option<&serde_json::Value> {
        self.source_snapshot.as_ref()?.get("observation_scope").filter(|scope| !scope.is_null())
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct LegacyAgentsMd {
    directory: Option<String>,
    text: String,
}

impl AgentsMdState {
    pub const REMOVAL_NOTICE: &str =
        "The previously provided AGENTS.md instructions no longer apply.";

    /// Whether `text` is an AGENTS.md line diff as delivered. Compaction drops
    /// these together with the complete body they apply to.
    pub fn is_update_text(text: &str) -> bool {
        text.starts_with(UPDATE_OPEN)
    }


    pub fn from_snapshot(
        instructions: Option<UserInstructions>,
        source_snapshot: Option<Arc<serde_json::Value>>,
        freshness: AgentsMdFreshness,
    ) -> Self {
        let mut state = Self::from_instructions(instructions, freshness);
        state.source_snapshot = source_snapshot;
        state
    }

    /// Recover an accepted body after resume when the manager has no in-memory
    /// fallback. Keep its original scope and persist it through full reinjection.
    /// The closure is never evaluated on the normal successful-read path.
    pub fn with_unavailable_fallback(
        mut self,
        previous: impl FnOnce() -> Option<serde_json::Value>,
    ) -> Self {
        if self.freshness != AgentsMdFreshness::Refreshed
            && let Some(previous) =
                previous().and_then(|value| serde_json::from_value::<AgentsMdSnapshot>(value).ok())
            && let Some(body) = instruction_body(&previous)
        {
            let opaque_body = || LegacyAgentsMd {
                directory: previous.directory.clone(),
                text: body.to_string(),
            };
            if self.instructions.is_none() {
                self.instructions = Some(UserInstructions {
                    directory: previous.directory.clone(),
                    text: body.to_string(),
                });
                self.source_snapshot = previous.source_snapshot.clone();
                self.retained_contributions = if previous.retained_contributions.is_empty() {
                    // Old rollouts cannot separate the accepted current body
                    // from its older legacy subset. Keep the whole body once.
                    vec![opaque_body()]
                } else {
                    previous.retained_contributions.clone()
                };
                self.recovered_current = previous.current_contribution.clone();
                self.instructions_are_recovered_aggregate = true;
            } else {
                let current_scope = self.source_snapshot.as_ref()
                    .and_then(|snapshot| snapshot.get("observation_scope"));
                let same_scope = previous.observation_scope()
                    .is_some_and(|scope| Some(scope) == current_scope);
                // The source manager merges unresolved sources within a verified
                // observation scope. Across scopes, retain the previous accepted
                // current bundle separately along with older unresolved bodies.
                self.retained_contributions = previous.retained_contributions.clone();
                let unresolved = if previous.legacy_retained.is_some()
                    || (!same_scope && self.retained_contributions.is_empty())
                {
                    Some(opaque_body())
                } else if !same_scope {
                    previous.current_contribution.clone()
                } else {
                    None
                };
                if let Some(unresolved) = unresolved
                    && !self.retained_contributions.contains(&unresolved)
                    && !self.instructions.as_ref().is_some_and(|current| {
                        current.directory == unresolved.directory && current.text == unresolved.text
                    })
                {
                    self.retained_contributions.push(unresolved);
                }
            }
            self.freshness = AgentsMdFreshness::CachedFallback;
        }
        self
    }

    fn from_instructions(
        instructions: Option<UserInstructions>,
        freshness: AgentsMdFreshness,
    ) -> Self {
        Self {
            instructions,
            freshness,
            source_snapshot: None,
            retained_contributions: Vec::new(),
            recovered_current: None,
            instructions_are_recovered_aggregate: false,
        }
    }

    fn effective_instructions(&self) -> Option<Cow<'_, UserInstructions>> {
        let current = self.instructions.as_ref()?;
        if self.instructions_are_recovered_aggregate {
            return Some(Cow::Borrowed(current));
        }
        if self.retained_contributions.is_empty() {
            return Some(Cow::Borrowed(current));
        }
        use std::fmt::Write as _;
        let mut text = format!(
            "Incomplete repository observation: retained contributions have unresolved source membership and retain only their original scopes, not the current cwd. {GLOBAL_SUPERSESSION_NOTICE} Known current contributions below supersede matching earlier sources, not other retained constraints."
        );
        for retained in &self.retained_contributions {
            let _ = write!(
                text, "\n\nRetained instructions (scope: {}):\n{}",
                retained.directory.as_deref().unwrap_or("source scopes stated in the body"),
                retained.text,
            );
        }
        let _ = write!(
            text, "\n\nKnown current contributions (scope: {}):\n{}",
            current.directory.as_deref().unwrap_or("source scopes stated in the body"),
            current.text,
        );
        Some(Cow::Owned(UserInstructions { directory: None, text }))
    }

    /// A body change within one verified scope as a bounded line diff from the
    /// accepted body, so a mid-turn edit does not append another complete copy.
    /// An error selects the complete replacement: unverified, recovered or legacy
    /// state, a changed scope, or a diff that is large or not much smaller than
    /// the body. It names which of those applied.
    fn render_update(
        &self,
        previous: &AgentsMdSnapshot,
        current: &AgentsMdSnapshot,
        remaining_diff_bytes: usize,
    ) -> Result<Box<dyn ContextualUserFragment>, FullBodyFallback> {
        if previous.freshness != AgentsMdFreshness::Refreshed
            || current.freshness != AgentsMdFreshness::Refreshed
        {
            return Err(FullBodyFallback::before_diff("freshness"));
        }
        if previous.has_retained_contributions()
            || current.has_retained_contributions()
            || self.instructions_are_recovered_aggregate
        {
            return Err(FullBodyFallback::before_diff("retained_contributions"));
        }
        if previous.directory != current.directory {
            return Err(FullBodyFallback::before_diff("scope_changed"));
        }
        let (Some(old), Some(new)) = (instruction_body(previous), instruction_body(current))
        else {
            return Err(FullBodyFallback::before_diff("body_added_or_removed"));
        };
        let half_body = UserInstructions::escaped_text_len(new) / 2;
        let limit = MAX_UPDATE_BYTES.min(half_body).min(remaining_diff_bytes);
        // The bound that produced `limit`, named for a size refusal below.
        let size = FullBodyFallback::before_diff(
            if remaining_diff_bytes < MAX_UPDATE_BYTES.min(half_body) {
                "cumulative_allowance"
            } else if half_body < MAX_UPDATE_BYTES {
                "half_body"
            } else {
                "max_update_bytes"
            },
        );
        if old.len().abs_diff(new.len()) > limit {
            return Err(size);
        }
        const INTRO: &str = "AGENTS.md changed. Apply this line diff to the most recent complete AGENTS.md instructions";
        const GUIDANCE: &str = " above, after any earlier diffs to them: \"-\" lines no longer apply, \"+\" lines now apply, and all other lines are unchanged.\n";
        const DIGEST_BYTES: usize = 16; // rendered_digest encodes eight bytes.
        let fixed = UPDATE_OPEN.len() + UPDATE_CLOSE.len() + 2 // wrapper newlines
            + INTRO.len() + GUIDANCE.len() + 1 // newline before the identity
            + UPDATE_IDENTITY.len() + 2 * DIGEST_BYTES + ", result ".len() + ")".len();
        let mut allowance = limit.checked_sub(fixed).ok_or(size)?;
        let scope = match current.directory.as_deref() {
            Some(directory) => {
                allowance = allowance.checked_sub(" for ".len()).ok_or(size)?;
                allowance = allowance
                    .checked_sub(escaped_update_len(directory, allowance).ok_or(size)?)
                    .ok_or(size)?;
                format!(" for {directory}")
            }
            None => String::new(),
        };
        let mut diff_elapsed = std::time::Duration::ZERO;
        let after_diff = |reason, diff_elapsed| FullBodyFallback {
            reason,
            diff_elapsed: Some(diff_elapsed),
        };
        let diff = line_diff(old, new, allowance, &mut diff_elapsed).map_err(|refusal| {
            after_diff(
                match refusal {
                    LineDiffRefusal::Size => size.reason,
                    LineDiffRefusal::LineTerminators => "line_terminators",
                    LineDiffRefusal::Empty => "empty_diff",
                },
                diff_elapsed,
            )
        })?;
        let update = InternalModelContextFragment::new(
            InternalContextSource::from_static(UPDATE_SOURCE),
            format!(
                "{INTRO}{scope}{GUIDANCE}{diff}\n{UPDATE_IDENTITY}{}, result {})",
                state_digest(previous.directory.as_deref(), old),
                state_digest(current.directory.as_deref(), new),
            ),
        );
        if update.render().len() <= limit {
            Ok(Box::new(update) as Box<dyn ContextualUserFragment>)
        } else {
            Err(after_diff(size.reason, diff_elapsed))
        }
    }
}

impl WorldStateSection for AgentsMdState {
    const ID: &'static str = "agents_md";
    type Snapshot = AgentsMdSnapshot;

    fn snapshot(&self) -> Self::Snapshot {
        match self.effective_instructions() {
            Some(instructions) => AgentsMdSnapshot {
                directory: instructions.directory.clone(),
                // Preserve the persisted format used by existing rollout baselines.
                text: Some(format!(
                    "{}\n\n{}",
                    self.freshness.model_visible_description(),
                    instructions.text
                )),
                freshness: self.freshness,
                source_snapshot: self.source_snapshot.clone(),
                legacy_retained: None,
                retained_contributions: self.retained_contributions.clone(),
                current_contribution: if self.instructions_are_recovered_aggregate {
                    self.recovered_current.clone()
                } else if !self.retained_contributions.is_empty() {
                    self.instructions.as_ref().map(|current| LegacyAgentsMd {
                        directory: current.directory.clone(),
                        text: current.text.clone(),
                    })
                } else {
                    None
                },
            },
            None => AgentsMdSnapshot {
                freshness: self.freshness,
                ..AgentsMdSnapshot::default()
            },
        }
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "user" && (UserInstructions::matches_text(text) || parse_update(text).is_some())
    }

    fn required() -> bool {
        true
    }

    fn needs_full_history_retraction(&self, items: &[ResponseItem]) -> bool {
        if self.freshness != AgentsMdFreshness::Refreshed || self.instructions.is_some() {
            return false;
        }
        retained_deliveries(items)
            .rfind(|(index, _)| crate::stable_context::is_trusted_stable_context_item(&items[*index]))
            .is_some_and(|(_, text)| {
                parse_update(text).is_some()
                    || text.split_once("<INSTRUCTIONS>\n").is_some_and(|(_, body)| {
                        body.trim_end()
                            .strip_suffix("</INSTRUCTIONS>")
                            .is_some_and(|body| body.trim() != Self::REMOVAL_NOTICE)
                    })
            })
    }

    fn retained_state_supported(
        previous: &Self::Snapshot,
        items: &[codex_protocol::models::ResponseItem],
    ) -> bool {
        Self::retained_state_context(previous, items).is_some()
    }

    fn retained_state_context(
        previous: &Self::Snapshot,
        items: &[ResponseItem],
    ) -> Option<RetainedSectionContext> {
        // Scan newest first, stopping the observation lookup at the newest
        // substantive body. A notice belonging to an older body cannot certify it.
        let mut parts = retained_parts(items).rev();
        let mut observation = None;
        let latest = parts.find_map(|(index, role, text)| {
            if is_substantive_delivery(role, text) {
                Some((index, text))
            } else {
                if observation.is_none()
                    && role == "developer"
                    && text.starts_with("<repository_observation>")
                {
                    observation = Some(text);
                }
                None
            }
        });
        let Some((last_index, text)) = latest else {
            return (previous.text.is_none()
                && observation.is_some_and(|text| text == observation_text(previous)))
                .then(RetainedSectionContext::default);
        };
        let remaining_diff_bytes = if parse_update(text).is_some() {
            retained_diff_allowance(
                previous,
                items,
                std::iter::once((last_index, text)).chain(
                    parts.filter_map(|(index, role, text)| {
                        is_substantive_delivery(role, text).then_some((index, text))
                    }),
                ),
            )?
        } else {
            if !retains_full_instructions(previous, text) {
                return None;
            }
            text.len() / 2
        };
        let supported = match observation {
            Some(text) => text == observation_text(previous),
            None => previous.freshness == AgentsMdFreshness::Refreshed,
        };
        supported.then_some(RetainedSectionContext {
            remaining_diff_bytes: Some(remaining_diff_bytes),
        })
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        self.render_diff_with_context(previous, &self.snapshot(), Some(usize::MAX))
    }

    fn render_fragments(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Vec<Box<dyn ContextualUserFragment>> {
        self.render_with_snapshot(previous, &RetainedSectionContext {
            remaining_diff_bytes: Some(usize::MAX),
        }).1
    }

    fn render_with_snapshot(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
        retained: &RetainedSectionContext,
    ) -> (Self::Snapshot, Vec<Box<dyn ContextualUserFragment>>) {
        let current = self.snapshot();
        let mut fragments = self
            .render_diff_with_context(previous, &current, retained.remaining_diff_bytes)
            .into_iter()
            .collect::<Vec<_>>();
        if (self.freshness != AgentsMdFreshness::Refreshed || self.instructions.is_none())
            && fragments.first().is_some_and(|fragment| fragment.role() == "user")
        {
            fragments.push(Box::new(
                codex_context_fragments::RenderedContextFragment::new(
                    "developer",
                    observation_text(&current),
                ),
            ));
        }
        (current, fragments)
    }
}

impl AgentsMdState {
    fn render_diff_with_context(
        &self,
        previous: PreviousSectionState<'_, AgentsMdSnapshot>,
        current: &AgentsMdSnapshot,
        remaining_diff_bytes: Option<usize>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        if matches!(previous, PreviousSectionState::Known(previous)
            if previous.directory == current.directory
                && previous.text.is_none() == current.text.is_none()
                && instruction_body(previous) == instruction_body(&current))
        {
            let PreviousSectionState::Known(previous) = previous else {
                unreachable!()
            };
            return (previous.freshness != current.freshness
                || previous.has_retained_contributions() != current.has_retained_contributions())
            .then(|| {
                Box::new(codex_context_fragments::RenderedContextFragment::new(
                    "developer",
                    observation_text(&current),
                )) as Box<dyn ContextualUserFragment>
            });
        }

        if self.instructions.is_none() && self.freshness != AgentsMdFreshness::Refreshed {
            return Some(Box::new(
                codex_context_fragments::RenderedContextFragment::new(
                    "developer",
                    observation_text(&current),
                ),
            ));
        }

        // Why the compact path was not taken; reported only if a complete body
        // then replaces earlier instructions.
        let full_body_fallback = match previous {
            PreviousSectionState::Known(previous) => match remaining_diff_bytes {
                Some(remaining_diff_bytes) => {
                    match self.render_update(previous, current, remaining_diff_bytes) {
                        Ok(update) => return Some(update),
                        Err(fallback) => Some(fallback),
                    }
                }
                None => Some(FullBodyFallback::before_diff("retained_context_unavailable")),
            },
            // No accepted snapshot, or retained history could not certify it.
            PreviousSectionState::Unknown => Some(FullBodyFallback::before_diff("previous_unknown")),
            PreviousSectionState::Absent => None,
        };

        let previous_may_contain_instructions = match previous {
            PreviousSectionState::Known(previous) => previous.text.is_some(),
            PreviousSectionState::Unknown => true,
            PreviousSectionState::Absent => false,
        };
        let instructions = match (instruction_body(current), previous_may_contain_instructions) {
            (Some(body), true) => {
                if let Some(fallback) = full_body_fallback {
                    tracing::debug!(target: "codex_core::context::world_state",
                        section_id = <Self as WorldStateSection>::ID,
                        reason = fallback.reason,
                        diff_computed = fallback.diff_elapsed.is_some(),
                        diff_elapsed_ms = fallback.diff_elapsed.map_or(0, |elapsed| {
                            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                        }),
                        // Elapsed time only: the diff does not report coarsening.
                        diff_reached_deadline =
                            fallback.diff_elapsed.is_some_and(|elapsed| elapsed >= DIFF_DEADLINE),
                        body_bytes = body.len() as u64,
                        "AGENTS.md delivered as a complete replacement instead of a line diff"
                    );
                }
                UserInstructions {
                    directory: current.directory.clone(),
                    text: format!("{REPLACEMENT_NOTICE}\n\n{body}"),
                }
            }
            (Some(body), false) => UserInstructions {
                directory: current.directory.clone(),
                text: body.to_owned(),
            },
            (None, true) => UserInstructions {
                directory: None,
                text: Self::REMOVAL_NOTICE.to_string(),
            },
            (None, false) => {
                return Some(Box::new(
                    codex_context_fragments::RenderedContextFragment::new(
                        "developer",
                        observation_text(&current),
                    ),
                ));
            }
        };
        Some(Box::new(instructions))
    }
}

fn retains_full_instructions(previous: &AgentsMdSnapshot, retained: &str) -> bool {
    // The native renderer owns scope encoding and framing. Render only the
    // empty frame, then compare the retained body without copying ordinary text.
    let frame = UserInstructions {
        directory: previous.directory.clone(),
        text: String::new(),
    }
    .render();
    let Some((header, suffix)) = frame.split_once("<INSTRUCTIONS>\n") else {
        return false;
    };
    let Some(actual) = retained
        .strip_prefix(header)
        .and_then(|text| text.strip_prefix("<INSTRUCTIONS>\n"))
        .and_then(|text| text.strip_suffix(suffix))
    else {
        return false;
    };
    let expected = instruction_body(previous).unwrap_or(AgentsMdState::REMOVAL_NOTICE);
    let expected_rendered;
    let expected = if UserInstructions::escaped_text_len(expected) == expected.len() {
        expected
    } else {
        // Embedded markup must match the exact bytes as encoded at delivery.
        expected_rendered = UserInstructions {
            directory: None,
            text: expected.to_owned(),
        }
        .render();
        let Some((_, body)) = expected_rendered.split_once("<INSTRUCTIONS>\n") else {
            return false;
        };
        let Some(body) = body.strip_suffix(suffix) else {
            return false;
        };
        body
    };
    actual == expected
        || actual
            .strip_prefix(REPLACEMENT_NOTICE)
            .and_then(|body| body.strip_prefix("\n\n"))
            == Some(expected)
}

fn observation_text(snapshot: &AgentsMdSnapshot) -> String {
    if snapshot.text.is_none() && snapshot.freshness == AgentsMdFreshness::Refreshed {
        return concat!(
            "<repository_observation>\n",
            "The current harness AGENTS.md snapshot supplies no instructions. ",
            "This is an observed empty snapshot, not a missing discovery result. ",
            "It does not cover nested directories.\n</repository_observation>",
        )
        .to_string();
    }
    if snapshot.text.is_none() && snapshot.freshness != AgentsMdFreshness::Refreshed {
        return format!(
            "<repository_observation>\nAGENTS.md observation unavailable: {} This is not an instruction removal. Previously accepted instructions retain their original scope; applicability to a new scope is unverified. No automatic retry is requested.\n</repository_observation>",
            snapshot.freshness.model_visible_description(),
        );
    }
    // A tuple of optional strings always serializes.
    let identity =
        serde_json::to_vec(&(&snapshot.directory, instruction_body(snapshot))).unwrap_or_default();
    let global_supersession = if snapshot.has_retained_contributions() {
        format!(" {GLOBAL_SUPERSESSION_NOTICE}")
    } else {
        String::new()
    };
    format!(
        "<repository_observation>\nAGENTS.md observation: {} Body/scope sha256: {}. This is not an instruction removal. Previously accepted instructions retain their stated scope.{global_supersession} No automatic retry is requested.\n</repository_observation>",
        snapshot.freshness.model_visible_description(),
        hex::encode(Sha256::digest(identity)),
    )
}

fn instruction_body(snapshot: &AgentsMdSnapshot) -> Option<&str> {
    let text = snapshot.text.as_deref()?;
    Some(
        snapshot.freshness
            .strip_model_visible_description(text)
            .unwrap_or(text),
    )
}

// Mirrors the markup escapes applied by InternalModelContextFragment. Bound
// the raw input before scanning so an oversized line never needs to be copied.
fn escaped_update_len(text: &str, allowance: usize) -> Option<usize> {
    let mut bytes = text.len();
    allowance.checked_sub(bytes)?;
    for (delimiter, expansion) in [("<codex_internal_context", 3), ("</codex_internal_context>", 6)] {
        for _ in text.matches(delimiter) {
            bytes = bytes.checked_add(expansion)?;
            allowance.checked_sub(bytes)?;
        }
    }
    Some(bytes)
}

/// Unified-diff hunks with one line of context and no file headers. `elapsed`
/// receives how long the diff itself ran, whatever the outcome.
fn line_diff(
    old: &str,
    new: &str,
    mut allowance: usize,
    elapsed: &mut std::time::Duration,
) -> Result<String, LineDiffRefusal> {
    let mut config = similar::TextDiff::configure();
    // Past the deadline the diff is coarser but still exact; the size limit
    // then selects the complete body.
    config.timeout(DIFF_DEADLINE);
    let started = std::time::Instant::now();
    let diff = config.diff_lines(old, new);
    *elapsed = started.elapsed();
    let mut output = String::new();
    for group in diff.grouped_ops(1) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let header = format!(
            "@@ -{} +{} @@",
            hunk_range(first.old_range().start, last.old_range().end),
            hunk_range(first.new_range().start, last.new_range().end),
        );
        allowance = allowance
            .checked_sub(header.len() + usize::from(!output.is_empty()))
            .ok_or(LineDiffRefusal::Size)?;
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&header);
        for change in group.iter().flat_map(|op| diff.iter_changes(op)) {
            // newline and operation marker
            allowance = allowance.checked_sub(2).ok_or(LineDiffRefusal::Size)?;
            // This compact prompt format cannot represent mixed or missing
            // terminators. Send the complete body rather than omit byte changes.
            let line = change
                .value()
                .strip_suffix('\n')
                .ok_or(LineDiffRefusal::LineTerminators)?;
            if line.ends_with('\r') {
                return Err(LineDiffRefusal::LineTerminators);
            }
            allowance = allowance
                .checked_sub(escaped_update_len(line, allowance).ok_or(LineDiffRefusal::Size)?)
                .ok_or(LineDiffRefusal::Size)?;
            output.push('\n');
            output.push(match change.tag() {
                similar::ChangeTag::Equal => ' ',
                similar::ChangeTag::Delete => '-',
                similar::ChangeTag::Insert => '+',
            });
            output.push_str(line);
        }
    }
    if output.is_empty() {
        Err(LineDiffRefusal::Empty)
    } else {
        Ok(output)
    }
}

/// A unified-diff line range: the 1-based first line and the line count, or
/// the preceding line for an empty range.
fn hunk_range(start: usize, end: usize) -> String {
    match end - start {
        0 => format!("{start},0"),
        1 => (start + 1).to_string(),
        len => format!("{},{len}", start + 1),
    }
}

/// Short identity of a complete rendered body; line diffs chain through it.
fn rendered_digest(rendered: &str) -> String {
    hex::encode(&Sha256::digest(rendered.as_bytes())[..8])
}

fn state_digest(directory: Option<&str>, body: &str) -> String {
    rendered_digest(
        &UserInstructions {
            directory: directory.map(str::to_string),
            text: body.to_string(),
        }
        .render(),
    )
}

/// The base and result identities of a retained line diff.
fn parse_update(text: &str) -> Option<(&str, &str)> {
    let body = text
        .trim()
        .strip_prefix(UPDATE_OPEN)?
        .strip_suffix(UPDATE_CLOSE)?
        .trim_end();
    let identity = body.rsplit_once('\n').map_or(body, |(_, line)| line);
    identity
        .strip_prefix(UPDATE_IDENTITY)?
        .strip_suffix(')')?
        .split_once(", result ")
}

fn is_substantive_delivery(role: &str, text: &str) -> bool {
    role == "user"
        && ((UserInstructions::matches_text(text)
            && !text.contains("<INSTRUCTIONS>\nThe previously provided instruction body is unchanged.\n</INSTRUCTIONS>"))
            || parse_update(text).is_some())
}

fn retained_parts(items: &[ResponseItem]) -> impl DoubleEndedIterator<Item = (usize, &str, &str)> {
    items.iter().enumerate().filter_map(|(index, item)| match item {
        ResponseItem::Message { role, content, .. } if matches!(role.as_str(), "user" | "developer") => {
            Some((index, role.as_str(), content))
        }
        _ => None,
    }).flat_map(|(index, role, content)| {
        content.iter().filter_map(move |part| match part {
            ContentItem::InputText { text } => Some((index, role, text.as_str())),
            _ => None,
        })
    })
}

/// Substantive deliveries in history order, with their item index: complete
/// bodies (not freshness-only notices) and line diffs.
fn retained_deliveries(items: &[ResponseItem]) -> impl DoubleEndedIterator<Item = (usize, &str)> {
    retained_parts(items).filter_map(|(index, role, text)| {
        is_substantive_delivery(role, text).then_some((index, text))
    })
}

/// Whether retained line diffs lead from a retained complete body to
/// `previous`. Sampling preserves native bodies and their bounded diff chains
/// in place, including across user turns and steering. Legacy deliveries
/// without trusted identities retain the same-turn restriction.
fn retained_diff_allowance<'a>(
    previous: &AgentsMdSnapshot,
    items: &[ResponseItem],
    deliveries: impl Iterator<Item = (usize, &'a str)>,
) -> Option<usize> {
    let Some(body) = instruction_body(previous) else {
        return None;
    };
    let mut expected = state_digest(previous.directory.as_deref(), body);
    let mut first_update: Option<usize> = None;
    let mut update_bytes = 0_usize;
    let mut native_chain = true;
    for (index, text) in deliveries {
        native_chain &= crate::stable_context::is_trusted_stable_context_item(&items[index]);
        let Some((base, result)) = parse_update(text) else {
            if first_update.is_some_and(|first| {
                (rendered_digest(text) == expected
                    || rendered_digest(&without_replacement_notice(text)) == expected)
                    && (native_chain || !items[first + 1..].iter().any(is_real_user_message))
            }) {
                return (text.len() / 2).checked_sub(update_bytes);
            }
            return None;
        };
        if result != expected {
            return None;
        }
        expected = base.to_string();
        update_bytes = update_bytes.saturating_add(text.len());
        first_update = Some(index);
    }
    None
}

/// A retained complete body as rendered without its replacement notice.
fn without_replacement_notice(text: &str) -> std::borrow::Cow<'_, str> {
    text.split_once("<INSTRUCTIONS>\n")
        .and_then(|(header, body)| {
            let body = body.strip_prefix(REPLACEMENT_NOTICE)?.strip_prefix("\n\n")?;
            Some(std::borrow::Cow::Owned(format!("{header}<INSTRUCTIONS>\n{body}")))
        })
        .unwrap_or(std::borrow::Cow::Borrowed(text))
}

/// A user turn boundary as sampling projection counts one.
fn is_real_user_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, .. } if role == "user")
        && codex_context_fragments::is_user_turn_boundary(item)
        && !crate::stable_context::is_trusted_stable_context_item(item)
}

