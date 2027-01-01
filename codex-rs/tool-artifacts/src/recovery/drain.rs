//! Drive recovery pages under the caller's source, envelope and cancellation limits.
use codex_protocol::artifact::script_pages::serialized_len;
use tokio_util::sync::CancellationToken;

use super::reconstruction::missing_search_context;
use super::{
    ContinuationStep, ContinuationStopReason, DrainedRecoveryTransaction, RecoveryContinuationState,
    RecoveryResultCost, merge_adjacent_recovery_pages, recovery_envelope,
};
use crate::selector::search::{EXCERPTS_ONLY, ExcerptRoom};
use crate::{
    ReadToolOutputError, ReadToolOutputResult, ToolOutputSelector, ToolOutputSelectorResult,
    ToolOutputSelectorStatus, ToolOutputSnapshot,
};

pub async fn drain_recovery_snapshot_with_byte_limit(
    snapshot: &std::sync::Arc<ToolOutputSnapshot>,
    selectors: Vec<ToolOutputSelector>,
    mut token_ceiling: usize,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    serialized_bytes: usize,
    max_pages: u32,
) -> Result<DrainedRecoveryTransaction, ReadToolOutputError> {
    loop {
        let (mut result, envelope_bytes) = drain_recovery_snapshot_with_source_budget(
            snapshot,
            selectors.clone(),
            token_ceiling,
            max_bytes,
            cancellation_token,
            max_pages,
        )
        .await?;
        if envelope_bytes <= serialized_bytes {
            let limit = serialized_bytes.min(codex_utils_string::approx_bytes_for_tokens(token_ceiling));
            let delivered = result.output.results.iter().map(crate::recovery_source_charge).sum::<u64>();
            let mut room = ExcerptRoom::new(
                (max_bytes as u64).saturating_sub(delivered), limit.saturating_sub(envelope_bytes),
            );
            for row in &mut result.output.results {
                if row.value.as_mut().is_some_and(|value| room.fill(value, &snapshot.bytes)) {
                    row.message = Some(EXCERPTS_ONLY.into());
                }
            }
            return Ok(result);
        }
        // Refit against the same authenticated snapshot, never rerun or reread
        // the producer. Preserve the selector engine's exact ranges/continuation.
        let smaller =
            token_ceiling.saturating_mul(serialized_bytes) / envelope_bytes.max(1);
        if smaller >= token_ceiling || smaller < 256 {
            return Err(ReadToolOutputError::InvalidRange(
                "recovery metadata exceeds the serialized payload budget".to_string(),
            ));
        }
        token_ceiling = smaller;
    }
}


const EXACT_SELECTION_OVER_BUDGET: &str =
    "Read row continuation on the same artifact/owner. Cover any remaining bytes through canonical_range.end.";

// Source bytes and envelope metadata have independent budgets. Turn an exact
// oversized selection into the same byte-subdivision contract used by the
// selector owner, rather than shrinking the token budget below its metadata floor.
fn bound_recovery_source_bytes(output: &mut ReadToolOutputResult, max_bytes: usize) {
    let mut remaining = max_bytes as u64;
    let mut delivered_hydration = Vec::<(u64, u64)>::new();
    for result in &mut output.results {
        if result.status != ToolOutputSelectorStatus::Ok {
            continue;
        }
        if matches!(result.selector, ToolOutputSelector::Structured { .. }) {
            // Projections carry no canonical range: charge delivered JSON, not
            // invented exact-source coverage, against an explicit byte limit.
            let bytes = crate::recovery_source_charge(result);
            if bytes <= remaining {
                remaining -= bytes;
            } else {
                // Selection already fit rows to this same remainder, so only a
                // page whose empty frame cannot fit lands here.
                crate::structured::mark_page_too_large(
                    result,
                    crate::structured::PAGE_OVER_REMAINING_BYTES,
                );
                output.complete = false;
            }
            continue;
        }
        if result.selector.is_search()
            && let Some(value) = result.value.as_mut()
        {
            // Recheck represented bytes in delivery order. In particular, an
            // earlier exact result omitted here cannot back a later reference.
            // Keep each independently affordable range instead of clearing all
            // context when a single body does not fit.
            let mut missing = Vec::new();
            if let Some(ranges) = value["hydrated_ranges"].as_array_mut() {
                ranges.retain(|entry| {
                    let Some((start, end)) = entry["canonical_range"]["start"].as_u64()
                        .zip(entry["canonical_range"]["end"].as_u64())
                    else { return false; };
                    let has_body = entry["text"].is_string() || entry["data_base64"].is_string();
                    let available = if entry["shared"] == true {
                        delivered_hydration.sort_unstable();
                        let mut covered = start;
                        for &(left, right) in &delivered_hydration {
                            if left > covered { break; }
                            covered = covered.max(right);
                        }
                        covered >= end
                    } else if has_body && end.saturating_sub(start) <= remaining {
                        remaining -= end.saturating_sub(start);
                        delivered_hydration.push((start, end));
                        true
                    } else {
                        false
                    };
                    if !available {
                        missing.push(ToolOutputSelector::Bytes { start, end });
                    }
                    available
                });
            }
            if !missing.is_empty() {
                missing.extend(missing_search_context(result));
                crate::mark_missing_search_context(result, &missing);
                output.complete = false;
            }
            continue;
        }
        let bytes = result
            .canonical_range
            .filter(|_| {
                result.text.is_some() || result.data_base64.is_some() || result.value.is_some()
            })
            .map_or(0, |range| range.end - range.start);
        if bytes <= remaining {
            remaining -= bytes;
            if (result.text.is_some() || result.data_base64.is_some())
                && let Some(range) = result.canonical_range
            {
                delivered_hydration.push((range.start, range.end));
            }
            continue;
        }
        result.status = ToolOutputSelectorStatus::SelectorTooLarge;
        result.complete = false;
        result.text = None;
        result.data_base64 = None;
        result.value = None;
        result.child_selectors.clear();
        result.subdivision_plan = None;
        result.continuation = Some(result.canonical_range.map_or_else(
            || result.selector.clone(),
            |range| ToolOutputSelector::Bytes {
                start: range.start,
                end: range.start.saturating_add(remaining.max(1)).min(range.end),
            },
        ));
        result.message = Some(EXACT_SELECTION_OVER_BUDGET.into());
        output.complete = false;
    }
}

// Measure the final wire envelope once for both delivery ceilings.
fn envelope_bytes(
    output: &ReadToolOutputResult,
    stop: Option<&super::RecoveryContinuationStopV1>,
) -> Result<usize, ReadToolOutputError> {
    recovery_envelope(output, stop)
        .and_then(|value| serialized_len(&value))
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))
}

const RECOVERY_METADATA_OVER_BUDGET: &str =
    "Recovery metadata exceeds the output budget. Split the failed read_tool_output call's selectors into smaller batches; keep its artifact_id and source_thread_id and do not rerun the producer.";

async fn drain_recovery_snapshot_with_source_budget(
    snapshot: &std::sync::Arc<ToolOutputSnapshot>,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
    max_bytes: usize,
    cancellation_token: &CancellationToken,
    max_pages: u32,
) -> Result<(DrainedRecoveryTransaction, usize), ReadToolOutputError> {
    crate::check_selection_cancelled(Some(cancellation_token))?;
    let token_ceiling = token_ceiling.saturating_add(
        crate::RECOVERY_RETRY_AVOIDANCE_TOKEN_MARGIN,
    );
    let mut complete_output = snapshot
        .select_within_source_bytes_cancellable(
            selectors.clone(), token_ceiling, max_bytes, Some(cancellation_token.clone()),
        )
        .await?;
    bound_recovery_source_bytes(&mut complete_output, max_bytes);
    // A complete selection has no pending fragments. Preserve the same
    // adjacent-byte normalization without building per-page rollback costs.
    if complete_output.complete && !cancellation_token.is_cancelled() {
        merge_adjacent_recovery_pages(&mut complete_output.results);
    }
    let selected_bytes = envelope_bytes(&complete_output, None)?;
    if complete_output.complete && !cancellation_token.is_cancelled()
        && selected_bytes <= codex_utils_string::approx_bytes_for_tokens(token_ceiling)
    {
        return Ok((DrainedRecoveryTransaction {
            output: complete_output,
            drained_continuation_pages: 0,
            continuation_stop: None,
        }, selected_bytes));
    }
    // Reserve stop metadata, including caller-supplied selectors. Byte continuations
    // fit within the fixed allowance; arbitrary error text is checked at finalization.
    let reserve = selectors
        .iter()
        .filter_map(|selector| serde_json::to_string(selector).ok())
        .map(|text| codex_utils_string::approx_token_count(&text))
        .sum::<usize>()
        .saturating_add(256);
    let output = if cancellation_token.is_cancelled()
        || selected_bytes <= codex_utils_string::approx_bytes_for_tokens(token_ceiling.saturating_sub(reserve))
    {
        // An incomplete source-byte-limited or failed selection can already
        // leave the full stop-metadata reserve. Reuse those exact selections
        // instead of repeating search, hydration and payload construction.
        complete_output
    } else {
        match snapshot.select_within_source_bytes_cancellable(
            selectors, token_ceiling.saturating_sub(reserve), max_bytes, Some(cancellation_token.clone()),
        ).await {
            Ok(mut output) => {
                bound_recovery_source_bytes(&mut output, max_bytes);
                output
            }
            Err(_) if cancellation_token.is_cancelled() => complete_output,
            Err(error) => return Err(error),
        }
    };
    // Loading this transaction did perform an artifact read. Following its
    // pages reuses that same identity-checked observation, without more I/O.
    let mut state = RecoveryContinuationState::new(output, token_ceiling);
    // Charge delivered structured pages like bound_recovery_source_bytes. The
    // loop only appends accepted pages, so serialize each page's value once.
    let structured_bytes = |results: &[ToolOutputSelectorResult]| {
        results
            .iter()
            .filter(|result| matches!(result.selector, ToolOutputSelector::Structured { .. }))
            .map(crate::recovery_source_charge)
            .sum::<u64>()
    };
    let mut projected_bytes = structured_bytes(&state.output.results);
    loop {
        if cancellation_token.is_cancelled() {
            let selector = state.first_pending_selector();
            state.record_stop(ContinuationStopReason::Cancelled, selector);
            break;
        }
        let (result_index, mut selector) = match state.next_step() {
            ContinuationStep::Complete => break,
            ContinuationStep::Stop(reason) => {
                let selector = state.first_pending_selector();
                state.record_stop(reason, selector);
                break;
            }
            ContinuationStep::Follow {
                result_index,
                selector,
            } => (result_index, selector),
        };
        if cancellation_token.is_cancelled() {
            state.record_stop(ContinuationStopReason::Cancelled, Some(selector));
            break;
        }
        if state.drained_continuation_pages >= max_pages {
            state.record_stop(ContinuationStopReason::PageLimit, Some(selector));
            break;
        }
        let delivered = state.output.represented_source_bytes().saturating_add(projected_bytes);
        let remaining = (max_bytes as u64).saturating_sub(delivered);
        // Keep the reserved overflow/stop metadata space once a large byte
        // page has filled the script payload. Do not subdivide the suffix
        // again against the residual metadata allowance.
        let byte_page_full = token_ceiling > crate::RECOVERY_AGGREGATE_TOKEN_CEILING
            && max_bytes >= codex_utils_string::approx_bytes_for_tokens(token_ceiling)
            && state.initial_result_count == 1
            && matches!(state.output.results[0].selector, ToolOutputSelector::Bytes { .. })
            && state.projected_size(None).tokens()
                >= token_ceiling - crate::RECOVERY_FRAGMENT_TOKEN_CEILING;
        if remaining == 0 || byte_page_full {
            state.record_stop(ContinuationStopReason::Budget, Some(selector));
            break;
        }
        if let ToolOutputSelector::Bytes { start, end } = &mut selector
            && *end - *start > remaining
        {
            *end = start.saturating_add(remaining);
            state.output.results[result_index].continuation = Some(selector.clone());
            state.result_costs[result_index] =
                RecoveryResultCost::new(&state.output.results[result_index]);
        }
        let page = if let Some(page) = state.cached_page(&selector) {
            Ok(page)
        } else {
            let ceiling = state.page_token_ceiling(result_index);
            if ceiling == 0 {
                state.record_stop(ContinuationStopReason::Budget, Some(selector));
                break;
            }
            snapshot
                .select_within_source_bytes_cancellable(
                    vec![selector.clone()],
                    ceiling,
                    usize::try_from(remaining).unwrap_or(usize::MAX),
                    Some(cancellation_token.clone()),
                )
                .await
        };
        if cancellation_token.is_cancelled() {
            state.record_stop(ContinuationStopReason::Cancelled, Some(selector));
            break;
        }
        let mut page = match page {
            Ok(page) => page,
            Err(error) => {
                state.record_page_read_error(&error, selector);
                break;
            }
        };
        bound_recovery_source_bytes(&mut page, usize::try_from(remaining).unwrap_or(usize::MAX));
        if page.delivered_ranges().is_empty()
            && page
                .results
                .iter()
                .any(|result| result.continuation.as_ref() == Some(&selector))
        {
            state.record_stop(ContinuationStopReason::Budget, Some(selector));
            break;
        }
        let page_projected_bytes = structured_bytes(&page.results);
        if let Err(reason) = state.accept_page(result_index, &selector, page) {
            state.record_stop(reason, Some(selector));
            break;
        }
        projected_bytes = projected_bytes.saturating_add(page_projected_bytes);
    }
    // Only incomplete reads need a page directory. Reserving it before draining
    // would consume the retry-avoidance margin on nearly complete selections.
    if token_ceiling >= 2_000
        && state
            .continuation_stop
            .as_ref()
            .is_some_and(|stop| stop.reason == ContinuationStopReason::Budget)
    {
        state.token_ceiling = token_ceiling.saturating_sub(256);
    }
    let mut result = state.finish();
    if let Some(stop) = result.continuation_stop.as_mut()
        && stop.reason == ContinuationStopReason::Budget
        && let Some(ToolOutputSelector::Bytes { start, end }) = &stop.selector
    {
        stop.page_selectors =
            snapshot.page_selectors(*start, *end, token_ceiling.saturating_sub(1_000));
    }
    loop {
        let bytes = envelope_bytes(&result.output, result.continuation_stop.as_ref())?;
        if bytes <= codex_utils_string::approx_bytes_for_tokens(token_ceiling) {
            return Ok((result, bytes));
        }
        if result.continuation_stop.as_mut().and_then(|stop| stop.page_selectors.pop()).is_none() {
            return Err(ReadToolOutputError::InvalidRange(
                RECOVERY_METADATA_OVER_BUDGET
                    .to_string(),
            ));
        }
    }
}
