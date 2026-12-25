use super::AgentsMdSnapshot;
use super::AgentsMdState;
use super::instruction_body;
use super::REPLACEMENT_NOTICE;
use codex_protocol::models::ResponseItem;
use crate::context::ContextualUserFragment;
use crate::context::INSTRUCTIONS_BODY_OPEN;
use crate::context::InternalContextSource;
use crate::context::InternalModelContextFragment;
use crate::context::UserInstructions;
use crate::instruction_snapshot::AgentsMdFreshness;
use sha2::Digest;
use sha2::Sha256;

const UPDATE_RESULT: &str = ", result ";

/// A line diff is hidden context, not the repository slot: retiring superseded
/// slots must keep the complete body it applies to.
const UPDATE_SOURCE: &str = "agents_md_update";
pub(super) const UPDATE_OPEN: &str = "<codex_internal_context source=\"agents_md_update\">";
const UPDATE_CLOSE: &str = codex_context_fragments::user_context::INTERNAL_CONTEXT.1;
const UPDATE_IDENTITY: &str = "(diff identity: base ";
/// A changed body is sent as a line diff only when the diff is at most this
/// large and at most half the size of the body.
const MAX_UPDATE_BYTES: usize = 4 * 1024;
/// Past this the diff is coarser but still exact.
pub(super) const DIFF_DEADLINE: std::time::Duration = std::time::Duration::from_millis(100);

/// Why a changed body is delivered complete instead of as a line diff.
/// Attribution for diagnostics only; it never takes part in the choice.
#[derive(Clone, Copy)]
pub(super) enum FallbackReason {
    RetainedContextUnavailable,
    PreviousUnknown,
    Freshness,
    RetainedContributions,
    ScopeChanged,
    BodyAddedOrRemoved,
    CumulativeAllowance,
    HalfBody,
    MaxUpdateBytes,
    LineTerminators,
    EmptyDiff,
}

impl FallbackReason {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::RetainedContextUnavailable => "retained_context_unavailable",
            Self::PreviousUnknown => "previous_unknown",
            Self::Freshness => "freshness",
            Self::RetainedContributions => "retained_contributions",
            Self::ScopeChanged => "scope_changed",
            Self::BodyAddedOrRemoved => "body_added_or_removed",
            Self::CumulativeAllowance => "cumulative_allowance",
            Self::HalfBody => "half_body",
            Self::MaxUpdateBytes => "max_update_bytes",
            Self::LineTerminators => "line_terminators",
            Self::EmptyDiff => "empty_diff",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FullBodyFallback {
    pub(super) reason: FallbackReason,
    /// How long the diff ran, when one was computed. The diff library does not
    /// report a coarsened result, so reaching `DIFF_DEADLINE` here is the only
    /// evidence that the deadline shaped a diff refused for its size.
    pub(super) diff_elapsed: Option<std::time::Duration>,
}

impl FullBodyFallback {
    pub(super) const fn before_diff(reason: FallbackReason) -> Self {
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

impl AgentsMdState {
    /// A body change within one verified scope as a bounded line diff from the
    /// accepted body, so a mid-turn edit does not append another complete copy.
    /// An error selects the complete replacement: unverified, recovered or legacy
    /// state, a changed scope, or a diff that is large or not much smaller than
    /// the body. It names which of those applied.
    pub(super) fn render_update(
        &self,
        previous: &AgentsMdSnapshot,
        current: &AgentsMdSnapshot,
        remaining_diff_bytes: usize,
    ) -> Result<Box<dyn ContextualUserFragment>, FullBodyFallback> {
        if previous.freshness != AgentsMdFreshness::Refreshed
            || current.freshness != AgentsMdFreshness::Refreshed
        {
            return Err(FullBodyFallback::before_diff(FallbackReason::Freshness));
        }
        if previous.has_retained_contributions()
            || current.has_retained_contributions()
            || self.instructions_are_recovered_aggregate
        {
            return Err(FullBodyFallback::before_diff(FallbackReason::RetainedContributions));
        }
        if previous.directory != current.directory {
            return Err(FullBodyFallback::before_diff(FallbackReason::ScopeChanged));
        }
        let (Some(old), Some(new)) = (instruction_body(previous), instruction_body(current))
        else {
            return Err(FullBodyFallback::before_diff(FallbackReason::BodyAddedOrRemoved));
        };
        let half_body = UserInstructions::escaped_text_len(new) / 2;
        let limit = MAX_UPDATE_BYTES.min(half_body).min(remaining_diff_bytes);
        // The bound that produced `limit`, named for a size refusal below.
        let size = FullBodyFallback::before_diff(
            if remaining_diff_bytes < MAX_UPDATE_BYTES.min(half_body) {
                FallbackReason::CumulativeAllowance
            } else if half_body < MAX_UPDATE_BYTES {
                FallbackReason::HalfBody
            } else {
                FallbackReason::MaxUpdateBytes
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
                    LineDiffRefusal::LineTerminators => FallbackReason::LineTerminators,
                    LineDiffRefusal::Empty => FallbackReason::EmptyDiff,
                },
                diff_elapsed,
            )
        })?;
        let update = InternalModelContextFragment::new(
            InternalContextSource::from_static(UPDATE_SOURCE),
            format!(
                "{INTRO}{scope}{GUIDANCE}{diff}\n{UPDATE_IDENTITY}{}{UPDATE_RESULT}{})",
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

// Mirrors the markup escapes applied by InternalModelContextFragment. Bound
// the raw input before scanning so an oversized line never needs to be copied.
fn escaped_update_len(text: &str, allowance: usize) -> Option<usize> {
    let mut bytes = text.len();
    allowance.checked_sub(bytes)?;
    let (open, close) = codex_context_fragments::user_context::INTERNAL_CONTEXT;
    for (delimiter, expansion) in [(open, 3), (close, 6)] {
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
    // Hunk coordinates count LF records, including when a bare CR occurs
    // outside the emitted context.
    let old_lines = old.split_inclusive('\n').collect::<Vec<_>>();
    let new_lines = new.split_inclusive('\n').collect::<Vec<_>>();
    let diff = config.diff_slices(&old_lines, &new_lines);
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
            if line.contains('\r') {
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
pub(super) fn parse_update(text: &str) -> Option<(&str, &str)> {
    let body = text
        .trim()
        .strip_prefix(UPDATE_OPEN)?
        .strip_suffix(UPDATE_CLOSE)?
        .trim_end();
    let identity = body.rsplit_once('\n').map_or(body, |(_, line)| line);
    identity
        .strip_prefix(UPDATE_IDENTITY)?
        .strip_suffix(')')?
        .split_once(UPDATE_RESULT)
}

/// Whether retained line diffs lead from a retained complete body to
/// `previous`. Sampling preserves native bodies and their bounded diff chains
/// in place, including across user turns and steering. Legacy deliveries
/// without trusted identities retain the same-turn restriction.
pub(super) fn retained_diff_allowance<'a>(
    previous: &AgentsMdSnapshot,
    items: &[ResponseItem],
    deliveries: impl Iterator<Item = (usize, &'a str)>,
) -> Option<usize> {
    let body = instruction_body(previous)?;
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
    text.split_once(INSTRUCTIONS_BODY_OPEN)
        .and_then(|(header, body)| {
            let body = body.strip_prefix(REPLACEMENT_NOTICE)?.strip_prefix("\n\n")?;
            Some(std::borrow::Cow::Owned(format!("{header}{INSTRUCTIONS_BODY_OPEN}{body}")))
        })
        .unwrap_or(std::borrow::Cow::Borrowed(text))
}

/// A user turn boundary as sampling projection counts one.
fn is_real_user_message(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, .. } if role == "user")
        && codex_context_fragments::is_user_turn_boundary(item)
        && !crate::stable_context::is_trusted_stable_context_item(item)
}
