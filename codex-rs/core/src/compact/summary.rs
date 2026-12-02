//! Local checkpoint schema, validation, rebasing and token-budget rendering.

use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use codex_prompts::COMPACTION_SECTIONS;
use codex_prompts::CURRENT_STATE_HEADING;
use codex_prompts::EVIDENCE_HEADING;
use codex_prompts::GOAL_HEADING;
use codex_prompts::NEXT_ACTION_HEADING;
use codex_prompts::SUMMARY_PREFIX;
use codex_prompts::UNRESOLVED_WORK_HEADING;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_tools::CanonicalToolResult;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_string::TokenCountEstimate;

const COMPACT_UNSTRUCTURED_UPDATE_MAX_TOKENS: usize = 1_000;
// Keep introductory prose subordinate to the structured task-state sections.
const COMPACT_PREAMBLE_MAX_TOKENS: usize = 300;

pub(super) fn local_compaction_output_schema(
    openai: bool, custom_prompt: bool, rebase: bool,
) -> Option<serde_json::Value> {
    // The typed OpenAI Responses provider supports the same strict output
    // contract as ordinary final schemas. Unknown/custom providers, custom
    // prompts and incremental rebases retain their existing text protocol.
    if !openai || custom_prompt || rebase {
        return None;
    }
    let names = COMPACTION_SECTIONS.iter().map(|(heading, _)| heading.trim_start_matches("## ")).collect::<Vec<_>>();
    let properties = names.iter().map(|name| ((*name).to_string(), serde_json::json!({
        "type": "string", "description": "Complete nonempty section body, preserving constraints, unresolved work, evidence and uncertainty; use an explicit none statement where applicable.",
    }))).collect::<serde_json::Map<_, _>>();
    Some(serde_json::json!({
        "type": "object", "properties": properties,
        "required": names, "additionalProperties": false,
    }))
}

pub(super) fn render_structured_compaction_summary(raw: &str) -> CodexResult<String> {
    // Compatibility with already complete text handoffs is not proof that a
    // provider enforced the requested schema. The ordinary semantic validator
    // still checks these below, as it did before the schema was requested.
    if !raw.trim_start().starts_with('{') && has_compaction_section(raw) {
        return Ok(raw.to_string());
    }
    let value = serde_json::from_str::<serde_json::Value>(raw)
        .map_err(|error| CodexErr::Fatal(format!("invalid structured compaction handoff: {error}")))?;
    let fields = value.as_object().filter(|fields| fields.len() == COMPACTION_SECTIONS.len())
        .ok_or_else(|| CodexErr::Fatal("structured compaction requires exactly the six checkpoint sections".into()))?;
    let mut sections = Vec::with_capacity(COMPACTION_SECTIONS.len());
    for (heading, _) in COMPACTION_SECTIONS {
        let name = heading.trim_start_matches("## ");
        let body = fields.get(name).and_then(serde_json::Value::as_str)
            .filter(|body| !body.trim().is_empty())
            .ok_or_else(|| CodexErr::Fatal(format!("structured compaction section {name} is missing or empty")))?;
        sections.push(format!("{heading}\n{}", body.trim()));
    }
    Ok(sections.join("\n\n"))
}

pub(super) fn compaction_rebase_sections(previous: &str) -> Vec<usize> {
    // Several individually small sections can exhaust the aggregate budget.
    // Reserve room for an ordinary update in the first request, not a retry.
    if approx_token_count(previous).saturating_add(COMPACT_UNSTRUCTURED_UPDATE_MAX_TOKENS)
        > COMPACT_TASK_STATE_MAX_TOKENS
    {
        return (0..COMPACTION_SECTIONS.len()).collect();
    }
    let mut bodies = vec![String::new(); COMPACTION_SECTIONS.len()];
    let mut current = None;
    for (line, section) in checkpoint_lines(previous) {
        if let Some(index) = section {
            current = Some(index);
        } else if let Some(index) = current {
            bodies[index].push_str(line);
            bodies[index].push('\n');
        }
    }
    COMPACTION_SECTIONS
        .iter()
        .enumerate()
        .filter_map(|(index, (heading, budget))| {
            (*heading == NEXT_ACTION_HEADING || approx_token_count(&bodies[index]) >= *budget)
                .then_some(index)
        })
        .collect()
}

pub(super) fn compaction_rebase_prompt(sections: &[usize]) -> String {
    if sections.is_empty() {
        return String::new();
    }
    format!(
        "\nRebase these sections instead of appending deltas: {}. Return each as a complete refreshed state, retaining unresolved obligations, constraints, live handles, and indispensable evidence from ALL earlier updates. Keep each previous Goal and Unresolved work line verbatim in its section. Only after the existing update_plan requirement owner records completion or authorized supersession may you account for it on one Completed work line: `Resolved: <exact line> Evidence: <receipt>` or `Superseded: <exact line> User instruction: <accepted instruction>`. Preserve existing requirement IDs as `[ID] <original requirement text>`; do not invent a second ledger. Summary prose never performs a transition. Replace the previous bodies. Keep the combined checkpoint within {COMPACT_TASK_STATE_MAX_TOKENS} tokens; do not omit obligations to fit.",
        sections
            .iter()
            .map(|&index| COMPACTION_SECTIONS[index].0)
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn retained_compaction_sections(previous: &str, rebased: &[usize]) -> String {
    let mut current = None;
    checkpoint_lines(previous)
        .filter_map(|(line, section)| {
            if let Some(index) = section {
                current = Some(index);
            }
            (!current.is_some_and(|index| rebased.contains(&index))).then_some(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn compaction_update_budget_prompt(previous: &str, rebased: &[usize]) -> String {
    let retained = retained_compaction_sections(previous, rebased);
    let retained_tokens = approx_token_count(retained.trim());
    let remaining = COMPACT_TASK_STATE_MAX_TOKENS
        .saturating_sub(retained_tokens.saturating_add(approx_token_count("\n\n")));
    format!(
        "\nFirst-request output budget: at most {remaining} tokens for this response, including headings and refreshed sections. The runtime retains approximately {retained_tokens} tokens of the earlier checkpoint. The {COMPACT_TASK_STATE_MAX_TOKENS}-token target applies to the combined checkpoint, NOT to this update alone. Preserve obligations and qualifications; do not fill the allowance with unchanged prose."
    )
}

// Accounting prose alone cannot retire scope. Reuse the existing requirement
// owner instead of deriving another obligation ledger from summary text.
fn compaction_anchor_accounted_for(
    completed: &str,
    anchor: &str,
    lineage: Option<&crate::plan_store::PlanLineage>,
) -> bool {
    completed.lines().any(|line| {
        let line = line.trim().trim_start_matches("- ");
        [
            ("Resolved:", "Evidence:"),
            ("Superseded:", "User instruction:"),
        ]
        .iter()
        .any(|(prefix, marker)| {
            line.strip_prefix(prefix).is_some_and(|body| {
                body.split_once(marker).is_some_and(|(claim, evidence)| {
                    claim.trim() == anchor && !evidence.trim().is_empty()
                        && lineage.is_some_and(|lineage| {
                            lineage.compaction_anchor_closed(anchor, *prefix == "Superseded:")
                        })
                })
            })
        })
    })
}

/// `bound_overflow` is set only for the corrective attempt, after a complete
/// rebase was already requested. Conserved anchors can still exceed the fixed
/// budget (accounting for a resolved anchor costs more than keeping it), and
/// failing again would fail every later compaction on the same anchors. Bound
/// that checkpoint as a first checkpoint is bounded instead: marked incomplete,
/// with both exact handoffs kept by generated_summary_recovery_canonical.
pub(super) fn rebased_compaction_summary(
    previous: &str,
    suffix: &str,
    rebased: &[usize],
    bound_overflow: bool,
    lineage: Option<&crate::plan_store::PlanLineage>,
) -> CodexResult<String> {
    validate_new_compaction_summary(Some(previous), suffix)?;
    let populated = compaction_section_bodies(suffix);
    if rebased.iter().any(|&index| !populated[index]) {
        return Err(CodexErr::Fatal(
            "compaction omitted a requested refreshed section".into(),
        ));
    }
    // Text quoted in Next action is not conservation of a Goal/Unresolved
    // anchor. Retain missing anchors without dropping the new state or making
    // a second generation. Next-action-only updates do not need this scan.
    // Completed-work accounting remains a model claim, never authorization.
    let mut repairs = [Vec::new(), Vec::new()];
    if rebased.contains(&0) || rebased.contains(&3) {
        let mut protected = [String::new(), String::new()];
        let mut completed = String::new();
        let mut current = None;
        for (line, section) in checkpoint_lines(suffix) {
            if let Some(index) = section {
                current = Some(index);
            } else {
                let target = match current {
                    Some(0) => Some(&mut protected[0]),
                    Some(3) => Some(&mut protected[1]),
                    Some(2) => Some(&mut completed),
                    _ => None,
                };
                if let Some(target) = target {
                    target.push_str(line);
                    target.push('\n');
                }
            }
        }
        current = None;
        for (line, section) in checkpoint_lines(previous) {
            if let Some(index) = section {
                current = Some(index);
            } else if let Some(index @ (0 | 3)) = current
                && rebased.contains(&index)
                && !line.trim().is_empty()
                // A runtime marker on a bounded checkpoint is not an obligation.
                && line.trim() != INCOMPLETE_CHECKPOINT_EXCERPT
                && !protected[usize::from(index == 3)]
                    .lines()
                    .any(|retained| retained.trim() == line.trim())
                && !compaction_anchor_accounted_for(&completed, line.trim(), lineage)
            {
                repairs[usize::from(index == 3)].push(line);
            }
        }
    }
    let retained = retained_compaction_sections(previous, rebased);
    let mut combined = format!("{}\n\n{}", retained.trim(), suffix.trim());
    for (index, repair) in [0, 3].into_iter().zip(repairs) {
        if !repair.is_empty() {
            combined.push_str("\n\n");
            combined.push_str(COMPACTION_SECTIONS[index].0);
            combined.push('\n');
            combined.push_str(&repair.join("\n"));
        }
    }
    // Never evict an old delta merely because unrelated updates used the
    // remaining budget. The existing corrective attempt can request a rebase.
    if !bound_overflow && approx_token_count(&combined) > COMPACT_TASK_STATE_MAX_TOKENS {
        return Err(CodexErr::Fatal("incremental checkpoint needs a complete rebase to fit; no prior obligations were discarded".into()));
    }
    // The fresh update was validated above, markers included. The retained
    // remainder and anchor repairs come from the previous checkpoint and may
    // carry its runtime incomplete-excerpt markers; check structure only.
    validate_compaction_sections_populated(&combined)?;
    Ok(truncate_compaction_summary(
        &combined,
        COMPACT_TASK_STATE_MAX_TOKENS,
    ))
}

fn bounded_task_state_summary(previous_summary: Option<&str>, summary_suffix: &str) -> String {
    let summary_suffix = summary_suffix.trim();
    match (previous_summary, summary_suffix.is_empty()) {
        (Some(previous_summary), true) => {
            truncate_compaction_summary(previous_summary, COMPACT_TASK_STATE_MAX_TOKENS)
        }
        (Some(previous_summary), false) if has_compaction_section(summary_suffix) => {
            truncate_compaction_summary(
                &format!("{previous_summary}\n\n{summary_suffix}"),
                COMPACT_TASK_STATE_MAX_TOKENS,
            )
        }
        (Some(previous_summary), false) => retain_unstructured_incremental_update(
            previous_summary,
            summary_suffix,
            COMPACT_TASK_STATE_MAX_TOKENS,
        ),
        (None, _) => truncate_compaction_summary(
            &format!("{SUMMARY_PREFIX}\n{summary_suffix}"),
            COMPACT_TASK_STATE_MAX_TOKENS,
        ),
    }
}

pub(super) fn has_compaction_section(summary: &str) -> bool {
    checkpoint_lines(summary).any(|(_, section)| section.is_some())
}

/// Only outer headings are checkpoint structure. Fenced/indented excerpts are
/// evidence, even when they contain literal checkpoint headings.
fn checkpoint_lines(summary: &str) -> impl Iterator<Item = (&str, Option<usize>)> {
    checkpoint_lines_with_structure(summary).map(|(line, section, _)| (line, section))
}

fn checkpoint_lines_with_structure(
    summary: &str,
) -> impl Iterator<Item = (&str, Option<usize>, bool)> {
    summary.lines().scan(None::<(u8, usize)>, |fence, line| {
        let left = line.trim_start_matches(' ');
        let outer = line.len() - left.len() <= 3 && !left.starts_with('\t');
        let marker = left.as_bytes().first().copied();
        if outer && matches!(marker, Some(b'`' | b'~')) {
            let marker = marker.unwrap_or_default();
            let count = left.bytes().take_while(|byte| *byte == marker).count();
            match *fence {
                Some((open, length))
                    if marker == open && count >= length && left[count..].trim().is_empty() =>
                {
                    *fence = None
                }
                None if count >= 3 => *fence = Some((marker, count)),
                _ => {}
            }
            if count >= 3 || fence.is_some() {
                return Some((line, None, false));
            }
        }
        let section = if outer && fence.is_none() {
            COMPACTION_SECTIONS
                .iter()
                .position(|(heading, _)| left.trim_end() == *heading)
        } else {
            None
        };
        Some((line, section, outer && fence.is_none()))
    })
}

// Check only fresh default-model output. Older persisted checkpoints, runtime
// excerpt markers, additive sections, and custom prompts keep their protocols.
fn validate_new_compaction_summary(
    previous_summary: Option<&str>,
    summary_suffix: &str,
) -> CodexResult<()> {
    validate_generated_compaction_summary(previous_summary, summary_suffix)?;
    let mut section_count = 0;
    let mut next_actions = 0;
    for (line, section, outer) in checkpoint_lines_with_structure(summary_suffix.trim()) {
        if let Some(index) = section {
            if previous_summary.is_none() && index != section_count {
                return Err(CodexErr::Fatal(
                    "full compaction requires each checkpoint heading once in standard order".into(),
                ));
            }
            section_count += 1;
            next_actions += usize::from(COMPACTION_SECTIONS[index].0 == NEXT_ACTION_HEADING);
        } else if outer && line.trim_start().starts_with("## ") {
            return Err(CodexErr::Fatal(
                "compaction returned an unrecognized outer checkpoint heading".into(),
            ));
        }
    }
    if previous_summary.is_some() && next_actions != 1 {
        return Err(CodexErr::Fatal(
            "incremental compaction requires exactly one Next action heading".into(),
        ));
    }
    if previous_summary.is_some()
        && !compaction_section_bodies(summary_suffix.trim())[COMPACTION_SECTIONS.len() - 1]
    {
        return Err(CodexErr::Fatal(
            "incremental compaction requires a non-empty Next action body".into(),
        ));
    }
    Ok(())
}

fn validate_generated_compaction_summary(
    previous_summary: Option<&str>,
    summary_suffix: &str,
) -> CodexResult<()> {
    let summary_suffix = summary_suffix.trim();
    if summary_suffix.is_empty() {
        return Err(CodexErr::Fatal(
            "compaction completed without a checkpoint handoff".to_string(),
        ));
    }

    if (summary_suffix.contains(INCOMPLETE_CHECKPOINT_EXCERPT)
        || summary_suffix.contains("[truncated]"))
        && checkpoint_lines_with_structure(summary_suffix).any(|(line, _, outer)| {
            outer && matches!(line.trim(), INCOMPLETE_CHECKPOINT_EXCERPT | "[truncated]")
        })
    {
        return Err(CodexErr::Fatal(
            "compaction returned an incomplete excerpt, not a standalone checkpoint".into(),
        ));
    }

    if !has_compaction_section(summary_suffix) {
        return Err(CodexErr::Fatal(
            "default compaction requires structured checkpoint sections".into(),
        ));
    }

    if previous_summary.is_some() && !has_nonempty_compaction_section(summary_suffix) {
        return Err(CodexErr::Fatal(
            "incremental compaction handoff did not contain a recognized non-empty checkpoint section"
                .to_string(),
        ));
    }

    let complete_summary = match previous_summary {
        Some(previous_summary) => format!("{previous_summary}\n\n{summary_suffix}"),
        None => summary_suffix.to_string(),
    };
    validate_compaction_sections_populated(&complete_summary)
}

/// Section completeness only. Runtime incomplete-excerpt markers inherited
/// from an earlier bounded checkpoint are not model output: their exact
/// originals stay recoverable, so they must not make a fresh update invalid.
fn validate_compaction_sections_populated(complete_summary: &str) -> CodexResult<()> {
    let populated_sections = compaction_section_bodies(complete_summary);
    let missing = COMPACTION_SECTIONS
        .iter()
        .zip(populated_sections)
        .filter_map(|((heading, _), populated)| (!populated).then_some(*heading))
        .collect::<Vec<_>>();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(CodexErr::Fatal(format!(
            "compaction handoff is incomplete; missing non-empty sections: {}",
            missing.join(", ")
        )))
    }
}

pub(super) fn generated_summary_recovery_canonical(
    previous_summary: Option<&str>,
    summary_suffix: &str,
    bounded: &str,
) -> Option<CanonicalToolResult> {
    let items = previous_summary
        .into_iter()
        .chain(std::iter::once(summary_suffix))
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>();
    (!items.iter().all(|text| bounded.contains(text.trim()))).then(|| {
        CanonicalToolResult::json(serde_json::json!({
            "version": 1,
            "kind": "generated_compaction_summary_recovery",
            "instruction": "Exact generated handoffs before local trimming, in chronological order. Marked incomplete sections are not standalone conclusions: recover omitted requirements, qualifications and actions under /items before relying on them; newer position alone does not establish supersession.",
            "items": items,
        }))
    })
}

pub(super) fn validated_compaction_summary(
    previous_summary: Option<&str>,
    summary_suffix: &str,
    validate_suffix: bool,
    allow_custom_freeform: bool,
) -> CodexResult<String> {
    if validate_suffix && summary_suffix.trim().is_empty() {
        return Err(CodexErr::Fatal(
            "compaction completed without a checkpoint handoff".into(),
        ));
    }
    if validate_suffix && !allow_custom_freeform {
        validate_new_compaction_summary(previous_summary, summary_suffix)?;
    }
    let summary_text = bounded_task_state_summary(previous_summary, summary_suffix);
    // Locally bounded excerpts are explicitly incomplete, with exact originals
    // attached by generated_summary_recovery_canonical. Do not certify them as
    // complete generated checkpoints merely because their headings survived.
    if !allow_custom_freeform
        && has_compaction_section(&summary_text)
        && !summary_text.contains(INCOMPLETE_CHECKPOINT_EXCERPT)
    {
        validate_generated_compaction_summary(None, &summary_text)?;
    }
    Ok(summary_text)
}

fn has_nonempty_compaction_section(summary: &str) -> bool {
    compaction_section_bodies(summary)
        .into_iter()
        .any(|populated| populated)
}

fn compaction_section_bodies(summary: &str) -> [bool; COMPACTION_SECTIONS.len()] {
    let mut populated = [false; COMPACTION_SECTIONS.len()];
    let mut current = None;
    for (line, section) in checkpoint_lines(summary) {
        let trimmed = line.trim();
        if let Some(index) = section {
            current = Some(index);
        } else if !trimmed.is_empty()
            && let Some(index) = current
        {
            // Incremental checkpoints may repeat a heading. An earlier empty
            // occurrence must not hide a later body for the same section.
            populated[index] = true;
        }
    }
    populated
}

fn retain_unstructured_incremental_update(
    previous_summary: &str,
    summary_suffix: &str,
    max_tokens: usize,
) -> String {
    let update = bounded_checkpoint_excerpt(
        &format!("\n\n{summary_suffix}"),
        COMPACT_UNSTRUCTURED_UPDATE_MAX_TOKENS.min(max_tokens),
    );
    let previous_budget = max_tokens.saturating_sub(approx_token_count(&update));
    bounded_checkpoint_excerpt(
        &format!(
            "{}{}",
            truncate_compaction_summary(previous_summary, previous_budget),
            update
        ),
        max_tokens,
    )
}

const INCOMPLETE_CHECKPOINT_EXCERPT: &str = "[Incomplete excerpt; recover /items.]";

fn bounded_checkpoint_excerpt(text: &str, max_tokens: usize) -> String {
    if approx_token_count(text) <= max_tokens {
        return text.to_string();
    }
    let budget = max_tokens.saturating_sub(approx_token_count(INCOMPLETE_CHECKPOINT_EXCERPT) + 1);
    let units = vec![(text.to_string(), approx_token_count(text))];
    format!(
        "{INCOMPLETE_CHECKPOINT_EXCERPT}\n{}",
        retain_newest_section_updates(&units, budget)
    )
}

fn truncate_compaction_summary(summary: &str, max_tokens: usize) -> String {
    if approx_token_count(summary) <= max_tokens {
        return summary.to_string();
    }
    // Origin is harness-owned, not introductory prose competing with sections.
    // Keep the current ID-plus-prefix recognition contract on every later pass.
    if let Some(body) = summary.strip_prefix(SUMMARY_PREFIX) {
        let body = truncate_compaction_summary(
            body.trim_start(),
            max_tokens.saturating_sub(approx_token_count(SUMMARY_PREFIX) + 1),
        );
        return format!("{SUMMARY_PREFIX}\n{body}");
    }
    if !has_compaction_section(summary) {
        return bounded_checkpoint_excerpt(summary, max_tokens);
    }

    let mut preamble = Vec::new();
    let mut sections = COMPACTION_SECTIONS
        .iter()
        .map(|(heading, budget)| (*heading, *budget, Vec::<Vec<&str>>::new()))
        .collect::<Vec<_>>();
    let mut current = None;
    for (line, section) in checkpoint_lines(summary) {
        if let Some(index) = section {
            current = Some(index);
            sections[index].2.push(Vec::new());
            continue;
        }
        match current {
            Some(index) => {
                if let Some(body) = sections[index].2.last_mut() {
                    body.push(line);
                }
            }
            None => preamble.push(line),
        }
    }

    let sections = sections
        .into_iter()
        .filter(|(_, _, updates)| !updates.is_empty())
        .map(|(heading, budget, updates)| {
            let updates = updates
                .into_iter()
                .map(|lines| {
                    let body = lines.join("\n");
                    let tokens = approx_token_count(body.trim());
                    (body, tokens)
                })
                .collect::<Vec<_>>();
            (heading, budget, updates)
        })
        .collect::<Vec<_>>();
    let full_preamble = preamble.join("\n");
    let full_bodies = sections
        .iter()
        .map(|(heading, _, updates)| {
            if *heading == GOAL_HEADING {
                retain_latest_goal(updates, usize::MAX)
            } else {
                updates
                    .iter()
                    .map(|(body, _)| body.trim())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            }
        })
        .collect::<Vec<_>>();
    let full = render_structured_compaction(&full_preamble, &sections, &full_bodies);
    if approx_token_count(&full) <= max_tokens {
        return full;
    }
    let section_units = sections.iter().map(|(heading, _, updates)| {
        if *heading == GOAL_HEADING { Vec::new() } else { section_update_units(updates) }
    }).collect::<Vec<_>>();
    let mut bodies = vec![INCOMPLETE_CHECKPOINT_EXCERPT.to_string(); sections.len()];
    let mut bounded_preamble = String::new();
    let headings = sections
        .iter()
        .map(|(heading, _, _)| TokenCountEstimate::new(heading))
        .collect::<Vec<_>>();
    let mut body_costs = bodies
        .iter()
        .map(|body| TokenCountEstimate::new(body))
        .collect::<Vec<_>>();
    let summary_cost = |preamble: Option<TokenCountEstimate>, costs: &[TokenCountEstimate]| {
        let mut parts = headings
            .iter()
            .zip(costs)
            .map(|(heading, body)| heading.then(*body, 1));
        let first = preamble.unwrap_or_else(|| parts.next().unwrap_or_default());
        parts
            .fold(first, |total, part| total.then(part, 2))
            .tokens()
    };
    if summary_cost(None, &body_costs) > max_tokens {
        // A syntactically complete handoff has an irreducible minimum. Callers use a
        // substantially larger bound, but preserve the typed structure if a future caller
        // supplies an impossible limit instead of cutting a heading or body mid-field.
        return render_structured_compaction(&bounded_preamble, &sections, &bodies);
    }

    // Protect goal/next-action allocations, then spend spare capacity on
    // unresolved obligations before completed work or introductory prose.
    let mut allocation_order = (0..sections.len()).collect::<Vec<_>>();
    allocation_order.sort_by_key(|&index| match sections[index].0 {
        GOAL_HEADING => 0,
        NEXT_ACTION_HEADING => 1,
        UNRESOLVED_WORK_HEADING => 2,
        EVIDENCE_HEADING => 3,
        CURRENT_STATE_HEADING => 4,
        _ => 5,
    });
    for borrow_spare in [false, true] {
        for &index in &allocation_order {
            let (heading, configured_budget, updates) = &sections[index];
            if bodies[index] == full_bodies[index] {
                continue;
            }
            let mut low = 0usize;
            let mut high = if borrow_spare || *heading == UNRESOLVED_WORK_HEADING {
                max_tokens
            } else {
                (*configured_budget).min(max_tokens)
            };
            let mut selected_cost = body_costs[index];
            while low < high {
                let candidate_budget = low.saturating_add(high).saturating_add(1) / 2;
                let candidate = if *heading == GOAL_HEADING {
                    retain_latest_goal(updates, candidate_budget)
                } else {
                    retain_section_units(&section_units[index], candidate_budget)
                };
                let candidate = if candidate != full_bodies[index] {
                    format!("{INCOMPLETE_CHECKPOINT_EXCERPT}\n{candidate}")
                } else {
                    candidate
                };
                body_costs[index] = TokenCountEstimate::new(&candidate);
                if summary_cost(None, &body_costs) <= max_tokens {
                    low = candidate_budget;
                    bodies[index] = candidate;
                    selected_cost = body_costs[index];
                } else {
                    high = candidate_budget.saturating_sub(1);
                }
            }
            body_costs[index] = selected_cost;
        }
    }

    // Introductory prose receives only capacity left after obligations.
    let mut low = 0usize;
    let mut high = COMPACT_PREAMBLE_MAX_TOKENS.min(max_tokens);
    while low < high {
        let candidate_budget = low.saturating_add(high).saturating_add(1) / 2;
        let candidate = bounded_checkpoint_excerpt(&full_preamble, candidate_budget);
        let cost = (!candidate.trim().is_empty()).then(|| TokenCountEstimate::new(&candidate));
        if summary_cost(cost, &body_costs) <= max_tokens {
            low = candidate_budget;
            bounded_preamble = candidate;
        } else {
            high = candidate_budget.saturating_sub(1);
        }
    }
    render_structured_compaction(&bounded_preamble, &sections, &bodies)
}

type CompactionSection<'a> = (&'a str, usize, Vec<(String, usize)>);

fn render_structured_compaction(
    preamble: &str,
    sections: &[CompactionSection<'_>],
    bodies: &[String],
) -> String {
    let mut rendered = String::new();
    if !preamble.trim().is_empty() {
        rendered.push_str(preamble);
    }
    for ((heading, _, _), body) in sections.iter().zip(bodies) {
        if !rendered.is_empty() {
            rendered.push_str("\n\n");
        }
        rendered.push_str(heading);
        rendered.push('\n');
        rendered.push_str(body);
    }
    rendered
}

fn retain_newest_section_updates(updates: &[(String, usize)], max_tokens: usize) -> String {
    retain_section_units(&section_update_units(updates), max_tokens)
}

fn section_update_units(updates: &[(String, usize)]) -> Vec<(&str, TokenCountEstimate)> {
    let mut prepared = Vec::new();
    for (update, _) in updates.iter().rev() {
        let structured = checkpoint_lines_with_structure(update).any(|(line, _, outer)| {
            !outer || line.trim_start().starts_with('>') || line.trim_start().starts_with("Source:")
        });
        let units = if structured { vec![update.as_str()] } else { update.rsplit("\n\n").collect() };
        prepared.extend(units.into_iter().map(str::trim).filter(|unit| !unit.is_empty())
            .map(|unit| (unit, TokenCountEstimate::new(unit))));
    }
    prepared
}

fn retain_section_units(units: &[(&str, TokenCountEstimate)], max_tokens: usize) -> String {
    let mut retained = Vec::new();
    let mut retained_cost: Option<TokenCountEstimate> = None;
    // Paragraphs keep multiline obligations and their qualifications together.
    // Never sample characters from a negation or fabricate a complete sentence.
    for &(unit, cost) in units {
        let cost = retained_cost.map_or(cost, |previous| previous.then(cost, 2));
        if cost.tokens() <= max_tokens {
            retained.push(unit);
            retained_cost = Some(cost);
        }
    }
    retained.reverse();
    retained.join("\n\n")
}

/// Goal updates can contain still-binding constraints. Preserve fitting updates
/// in source order; exact omissions are retained in the recovery artifact.
fn retain_latest_goal(updates: &[(String, usize)], max_tokens: usize) -> String {
    retain_newest_section_updates(updates, max_tokens)
}
