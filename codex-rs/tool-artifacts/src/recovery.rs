//! Bounded recovery over an authenticated immutable snapshot. Callers provide delivery limits.
use crate::{ReadToolOutputError, ReadToolOutputResult, ToolOutputSelector, ToolOutputSelectorResult, ToolOutputSelectorStatus};
use codex_utils_string::TokenCountEstimate;
use serde::Serialize;
use serde_json::Value;

mod drain;
mod reconstruction;

pub use drain::drain_recovery_snapshot_with_byte_limit;
use reconstruction::{
    merge_adjacent_recovery_pages, missing_search_context, next_owner_continuation,
    pending_search_context, push_uncovered_bytes, reconstruct_selection, selection_has_coverage,
    selection_has_coverage_from, selector_stop_reason, shortened_search_cursor,
};

#[derive(Debug)]
pub struct DrainedRecoveryTransaction {
    pub output: ReadToolOutputResult,
    pub drained_continuation_pages: u32,
    pub continuation_stop: Option<RecoveryContinuationStopV1>,
}

pub fn recovery_envelope(
    output: &ReadToolOutputResult,
    stop: Option<&RecoveryContinuationStopV1>,
) -> serde_json::Result<Value> {
    let mut value = serde_json::to_value(output)?;
    if let (Some(stop), Some(object)) = (stop, value.as_object_mut()) {
        object.insert("continuation_stop".to_string(), serde_json::to_value(stop)?);
    }
    Ok(value)
}

fn recovery_envelope_fits(
    output: &ReadToolOutputResult,
    stop: Option<&RecoveryContinuationStopV1>,
    ceiling: usize,
) -> bool {
    recovery_envelope(output, stop)
        .and_then(|value| serde_json::to_string(&value))
        .is_ok_and(|text| codex_utils_string::approx_token_count(&text) <= ceiling)
}

struct RecoveryCheckpoint {
    index: usize,
    selector: ToolOutputSelector,
    length: usize,
    complete: bool,
    continuation: Option<ToolOutputSelector>,
    owner_complete: bool,
    owner_cost: RecoveryResultCost,
}

#[expect(
    clippy::expect_used,
    reason = "Recovery selectors and envelopes have infallible JSON serialization"
)]
fn recovery_size(value: &impl Serialize) -> TokenCountEstimate {
    TokenCountEstimate::new(&serde_json::to_string(value).expect("recovery value serializes"))
}

fn continuation_size(selector: Option<&ToolOutputSelector>) -> TokenCountEstimate {
    selector.map_or_else(TokenCountEstimate::default, |selector| {
        TokenCountEstimate::new(",\"continuation\":").add_delimited(recovery_size(selector))
    })
}

#[derive(Clone, Copy)]
struct RecoveryResultCost {
    serialized: TokenCountEstimate,
    payload_tokens: usize,
}

impl RecoveryResultCost {
    fn new(result: &ToolOutputSelectorResult) -> Self {
        let payload_tokens = if result.status == ToolOutputSelectorStatus::Ok {
            result
                .text
                .as_ref()
                .or(result.data_base64.as_ref())
                .map(recovery_size)
                .or_else(|| result.value.as_ref().map(recovery_size))
                .map_or(0, TokenCountEstimate::tokens)
        } else {
            0
        };
        Self {
            serialized: recovery_size(result),
            payload_tokens,
        }
    }
}

struct ReconstructedSelection {
    result: ToolOutputSelectorResult,
    cost: RecoveryResultCost,
    source_length: usize,
    direct_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ContinuationStopReason {
    Budget,
    PageLimit,
    Cancelled,
    IdentityDrift,
    IncompleteOwnerResult,
    EnrichmentUnavailable,
    InvalidSelector,
    SelectorNotFound,
    PageReadError,
    RepeatedSelector,
    NoProgress,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RecoveryContinuationStopV1 {
    version: u8,
    reason: ContinuationStopReason,
    selector: Option<ToolOutputSelector>,
    resumable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    page_selectors: Vec<ToolOutputSelector>,
    remaining_selectors: Vec<ToolOutputSelector>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ContinuationStep {
    Complete,
    Follow {
        result_index: usize,
        selector: ToolOutputSelector,
    },
    Stop(ContinuationStopReason),
}

struct RecoveryContinuationState {
    checkpoints: Vec<RecoveryCheckpoint>,
    initial_result_count: usize,
    output: ReadToolOutputResult,
    followed_selectors: Vec<(usize, ToolOutputSelector)>,
    result_owners: Vec<usize>,
    drained_continuation_pages: u32,
    token_ceiling: usize,
    continuation_stop: Option<RecoveryContinuationStopV1>,
    result_costs: Vec<RecoveryResultCost>,
    reconstructed: Vec<Option<ReconstructedSelection>>,
    covered_until: Vec<u64>,
    envelope_costs: [TokenCountEstimate; 2],
}

impl RecoveryContinuationState {
    fn new(mut output: ReadToolOutputResult, token_ceiling: usize) -> Self {
        let results = std::mem::take(&mut output.results);
        let complete = output.complete;
        output.complete = false;
        let incomplete_cost = recovery_size(&output);
        output.complete = true;
        let complete_cost = recovery_size(&output);
        output.complete = complete;
        output.results = results;
        let mut state = Self {
            checkpoints: Vec::new(),
            initial_result_count: output.results.len(),
            result_owners: (0..output.results.len()).collect(),
            result_costs: output.results.iter().map(RecoveryResultCost::new).collect(),
            reconstructed: (0..output.results.len()).map(|_| None).collect(),
            covered_until: output
                .results
                .iter()
                .map(|result| result.canonical_range.map_or(0, |range| range.start))
                .collect(),
            envelope_costs: [incomplete_cost, complete_cost],
            output,
            followed_selectors: Vec::new(),
            drained_continuation_pages: 0,
            token_ceiling,
            continuation_stop: None,
        };
        state.refresh_reconstruction();
        state
    }

    fn record_stop(
        &mut self,
        reason: ContinuationStopReason,
        selector: Option<ToolOutputSelector>,
    ) {
        let resumable = matches!(
            reason,
            ContinuationStopReason::Budget
                | ContinuationStopReason::PageLimit
                | ContinuationStopReason::Cancelled
        );
        let selector = selector.map(|selector| {
            if resumable {
                self.remaining_owner_selector(selector)
            } else {
                selector
            }
        });
        self.continuation_stop = Some(RecoveryContinuationStopV1 {
            page_selectors: Vec::new(),
            remaining_selectors: self.remaining_selectors(),
            version: 1,
            reason,
            selector,
            resumable,
            message: Some(match reason {
                ContinuationStopReason::Budget => "Recovery reached its output budget. Continue with the unconsumed selector in a new call.",
                ContinuationStopReason::PageLimit => "Recovery reached its automatic page limit. Continue with the unconsumed selector in a new call.",
                ContinuationStopReason::Cancelled => "Recovery was cancelled. Already recovered pages are retained; the unconsumed selector can be retried.",
                ContinuationStopReason::IdentityDrift => "The artifact identity or continuation changed. Re-identify the artifact and start a new recovery; do not combine pages from different identities.",
                ContinuationStopReason::EnrichmentUnavailable => "This snapshot has no complete enclosing enrichment. Ordinary search evidence was retained; repeating this selector cannot add the missing enrichment.",
                ContinuationStopReason::IncompleteOwnerResult => "The artifact has unavailable ranges or returned an incomplete continuation result. Inspect the retained evidence and obtain the missing source before claiming complete recovery.",
                ContinuationStopReason::InvalidSelector => "The selector is invalid. Correct it using the selector result message and the read_tool_output schema.",
                ContinuationStopReason::SelectorNotFound => "The selector did not find the requested content. Inspect the artifact structure or revise the selector.",
                ContinuationStopReason::RepeatedSelector => "The continuation repeated an already consumed selector. Stop this traversal and choose a different selector.",
                ContinuationStopReason::NoProgress => "The continuation did not advance within the original selection. Preserve recovered pages and inspect the remaining selectors; do not rerun the producer.",
                ContinuationStopReason::PageReadError => "The continuation page could not be read.",
            }.to_string()),
        });
    }

    fn record_page_read_error(
        &mut self,
        error: &ReadToolOutputError,
        selector: ToolOutputSelector,
    ) {
        let resumable = matches!(error, ReadToolOutputError::StillWriting);
        let selector = if resumable {
            self.remaining_owner_selector(selector)
        } else {
            selector
        };
        self.continuation_stop = Some(RecoveryContinuationStopV1 {
            page_selectors: Vec::new(),
            remaining_selectors: self.remaining_selectors(),
            version: 1,
            reason: ContinuationStopReason::PageReadError,
            selector: Some(selector),
            resumable,
            message: Some(error.for_model()),
        });
    }

    fn original_selections(&self) -> impl Iterator<Item = &ToolOutputSelectorResult> {
        self.output.results[..self.initial_result_count]
            .iter()
            .zip(&self.reconstructed)
            .map(|(owner, cached)| cached.as_ref().map_or(owner, |page| &page.result))
    }

    // Describe every unfinished original owner, not just the page which hit a
    // limit. Subtract delivered fragments without widening the original range;
    // unrelated siblings must survive cancellation and output-budget stops.
    fn remaining_selectors(&self) -> Vec<ToolOutputSelector> {
        let delivered = self.output.delivered_ranges();
        let mut remaining = Vec::new();
        for owner in self.original_selections() {
            if owner.status == ToolOutputSelectorStatus::Ok && owner.complete {
                continue;
            }
            if let Some(range) = owner.canonical_range {
                push_uncovered_bytes(&mut remaining, &delivered, range.start, range.end);
            } else if owner.status == ToolOutputSelectorStatus::Ok && owner.selector.is_search() {
                remaining.extend(pending_search_context(owner, &delivered));
                if let Some(cursor) = shortened_search_cursor(owner) {
                    remaining.push(cursor);
                }
            } else {
                remaining.push(owner.selector.clone());
            }
        }
        remaining
    }

    // Internal draining follows bounded child ranges. Across model calls the
    // continuation must also carry the owner's remaining extent: retrying only
    // one child would complete that child and silently lose every later page.
    fn remaining_owner_selector(&self, selector: ToolOutputSelector) -> ToolOutputSelector {
        let ToolOutputSelector::Bytes { start, end } = &selector else {
            return selector;
        };
        let remaining_end = self
            .output
            .results
            .iter()
            .enumerate()
            .find_map(|(index, owner)| {
                if owner.continuation.as_ref() != Some(&selector) {
                    return None;
                }
                let range = self.output.results[self.result_owners[index]].canonical_range?;
                (range.start <= *start && *end <= range.end).then_some(range.end)
            });
        match remaining_end {
            Some(end) => ToolOutputSelector::Bytes { start: *start, end },
            None => selector,
        }
    }

    fn first_pending_selector(&self) -> Option<ToolOutputSelector> {
        let delivered = self.output.delivered_ranges();
        (self.initial_result_count..self.output.results.len())
            .rev()
            .chain(0..self.initial_result_count)
            .find_map(|index| {
                let result = &self.output.results[index];
                if self.reconstructed[self.result_owners[index]]
                    .as_ref().is_some_and(|cached| cached.result.complete)
                    || selector_stop_reason(result.status).is_some() || result.complete
                {
                    None
                } else if result.status == ToolOutputSelectorStatus::Ok && result.selector.is_search() {
                    shortened_search_cursor(result)
                        .or_else(|| pending_search_context(result, &delivered).into_iter().next())
                } else {
                    result.continuation.clone()
                }
            })
    }

    fn next_step(&self) -> ContinuationStep {
        // Accepted pages have already passed the reconstruction budget check.
        // Initial overlap alone can duplicate a large body beyond that budget;
        // do not suppress the overflow stop in that case.
        let reconstruction_fits = !self.checkpoints.is_empty()
            || !self.reconstructed.iter().any(Option::is_some)
            || self.projected_size(None).tokens() <= self.token_ceiling;
        // Drain an unfinished child before advancing its parent's next range.
        // Otherwise a bounded child can leave a gap ahead of later source bytes.
        for result_index in (self.initial_result_count..self.output.results.len())
            .rev()
            .chain(0..self.initial_result_count)
        {
            // Overlapping results may already cover this owner. Neither its
            // old cursor nor a nested subdivision is pending work anymore.
            if reconstruction_fits && self.reconstructed[self.result_owners[result_index]].is_some() {
                continue;
            }
            let result = &self.output.results[result_index];
            if selector_stop_reason(result.status).is_some() {
                // A selector-local failure remains in results, but must not
                // strand independent selectors later in this transaction.
                continue;
            }
            let Some(selector) = result.continuation.as_ref() else {
                continue;
            };
            // Search/structured cursors request another page, not an unfinished
            // fragment. Preserve the caller's max_results/max_rows.
            if result.status == ToolOutputSelectorStatus::Ok
                && selector.is_paged()
                && (result.complete || result.selector.is_search())
            {
                continue;
            }
            if let ToolOutputSelector::Bytes { start, end } = selector
                && self
                    .output
                    .unavailable_ranges
                    .iter()
                    .any(|range| *start < range.end && range.start < *end)
            {
                return ContinuationStep::Stop(ContinuationStopReason::IncompleteOwnerResult);
            }
            if self
                .followed_selectors
                .contains(&(self.result_owners[result_index], selector.clone()))
            {
                return ContinuationStep::Stop(ContinuationStopReason::RepeatedSelector);
            }
            return ContinuationStep::Follow {
                result_index,
                selector: selector.clone(),
            };
        }
        ContinuationStep::Complete
    }

    fn accept_page(
        &mut self,
        result_index: usize,
        selector: &ToolOutputSelector,
        page: ReadToolOutputResult,
    ) -> Result<(), ContinuationStopReason> {
        let Some(predecessor) = self.output.results.get(result_index) else {
            return Err(ContinuationStopReason::IncompleteOwnerResult);
        };
        if predecessor.continuation.as_ref() != Some(selector)
            || page.artifact_id != self.output.artifact_id
            || page.canonical_sha256 != self.output.canonical_sha256
            || page.canonical_bytes != self.output.canonical_bytes
            || page.retained_bytes != self.output.retained_bytes
            || page.capture_complete != self.output.capture_complete
            || page.unavailable_ranges != self.output.unavailable_ranges
        {
            return Err(ContinuationStopReason::IdentityDrift);
        }
        if page.results.len() != 1 || &page.results[0].selector != selector {
            return Err(ContinuationStopReason::IncompleteOwnerResult);
        }
        let selector_failed = selector_stop_reason(page.results[0].status).is_some();
        if !selector_failed {
            let result = &page.results[0];
            if let ToolOutputSelector::Bytes { start, end } = selector {
                // A smaller child is allowed, but not a backwards, empty or
                // escaping interval. Each accepted page must deliver bytes or
                // strictly subdivide this exact unfinished extent.
                let advances = result.canonical_range.is_some_and(|range|
                    *start <= range.start && range.start < range.end && range.end <= *end)
                    && (!page.delivered_ranges().is_empty() || result.value.is_some());
                let subdivides = matches!(result.continuation.as_ref(), Some(ToolOutputSelector::Bytes { start: next, end: limit })
                    if *next == *start && *next < *limit && *limit < *end);
                if !advances && !subdivides { return Err(ContinuationStopReason::NoProgress); }
                if let Some(ToolOutputSelector::Bytes { start: next, end: limit }) = &result.continuation
                    && (*next < *start || *limit > *end || next >= limit
                        || (advances && result.canonical_range.is_some_and(|range| *next < range.end)))
                {
                    return Err(ContinuationStopReason::NoProgress);
                }
            }
            if result.continuation.as_ref() == Some(selector) {
                return Err(ContinuationStopReason::NoProgress);
            }
        }

        let previous_length = self.output.results.len();
        let previous_complete = self.output.complete;
        let previous_cost = self.result_costs[result_index];
        let predecessor = &mut self.output.results[result_index];
        let next_continuation = if selector_failed {
            None
        } else {
            next_owner_continuation(predecessor, selector)
        };
        let previous_continuation =
            std::mem::replace(&mut predecessor.continuation, next_continuation);
        let predecessor_was_complete = predecessor.complete;
        if predecessor.status == ToolOutputSelectorStatus::Ok {
            predecessor.complete = predecessor.continuation.is_none();
        }
        self.result_costs[result_index].serialized = previous_cost
            .serialized
            .subtract_delimited(continuation_size(previous_continuation.as_ref()))
            .subtract_delimited(recovery_size(&predecessor_was_complete))
            .add_delimited(continuation_size(predecessor.continuation.as_ref()))
            .add_delimited(recovery_size(&predecessor.complete));
        self.result_costs
            .extend(page.results.iter().map(RecoveryResultCost::new));
        // Keep already-drained pages in traversal order. Inserting every page
        // immediately after the owner reverses multi-page continuations.
        self.result_owners.extend(std::iter::repeat_n(
            self.result_owners[result_index],
            page.results.len(),
        ));
        self.output.results.extend(page.results);
        self.output.complete = self.output.results.iter().all(|result| {
            result.status == ToolOutputSelectorStatus::Ok
                && result.complete
                && (result.selector.is_paged() || result.continuation.is_none())
        });
        self.refresh_reconstruction();
        if self.projected_size(None).tokens() > self.token_ceiling {
            // Roll back only this page rather than copying every accumulated
            // page for each budget check.
            self.output.results.truncate(previous_length);
            self.result_owners.truncate(previous_length);
            self.output.complete = previous_complete;
            let predecessor = &mut self.output.results[result_index];
            predecessor.continuation = previous_continuation;
            predecessor.complete = predecessor_was_complete;
            self.rollback_costs(previous_length, result_index, previous_cost);
            return Err(ContinuationStopReason::Budget);
        }

        self.followed_selectors
            .push((self.result_owners[result_index], selector.clone()));
        self.checkpoints.push(RecoveryCheckpoint {
            index: result_index,
            selector: selector.clone(),
            length: previous_length,
            complete: previous_complete,
            continuation: previous_continuation,
            owner_complete: predecessor_was_complete,
            owner_cost: previous_cost,
        });
        self.drained_continuation_pages = self.drained_continuation_pages.saturating_add(1);
        Ok(())
    }


    // Charge unrelated selections and already accepted payload before reading
    // another page. The active owner's overflow descriptor and fragment
    // envelopes will be replaced by its exact selection.
    fn page_token_ceiling(&self, result_index: usize) -> usize {
        let owner = self.result_owners[result_index];
        let occupied = self
            .result_costs
            .iter()
            .enumerate()
            .map(|(index, cost)| {
                if self.result_owners[index] != owner {
                    cost.serialized.tokens()
                } else {
                    cost.payload_tokens
                }
            })
            .sum::<usize>();
        self.token_ceiling.saturating_sub(occupied)
    }

    fn cached_page(&self, selector: &ToolOutputSelector) -> Option<ReadToolOutputResult> {
        // Coverage/reconstruction needs only the requested extent. Do not copy
        // an unrelated first result's body to create this temporary descriptor.
        let owner = ToolOutputSelectorResult {
            selector: selector.clone(),
            status: self.output.results.first()?.status,
            complete: false,
            canonical_range: match selector {
            ToolOutputSelector::Bytes { start, end } => {
                Some(codex_tools::CanonicalByteRange::new(*start, *end))
            }
            _ => None,
            },
            exact_bytes: None, text: None, value: None, data_base64: None,
            subdivision_plan: None, child_selectors: Vec::new(),
            continuation: None, message: None,
        };
        if !selection_has_coverage(&owner, &self.output.results) {
            return None;
        }
        let exact = reconstruct_selection(&owner, &self.output.results)?;
        Some(ReadToolOutputResult {
            artifact_id: self.output.artifact_id.clone(),
            canonical_sha256: self.output.canonical_sha256.clone(),
            canonical_bytes: self.output.canonical_bytes,
            retained_bytes: self.output.retained_bytes,
            capture_complete: self.output.capture_complete,
            unavailable_ranges: self.output.unavailable_ranges.clone(),
            results: vec![exact],
            complete: true,
        })
    }

    fn finish(mut self) -> DrainedRecoveryTransaction {
        if self.continuation_stop.is_none()
            && let Some((reason, selector)) = self.output.results.iter().find_map(|result| {
                selector_stop_reason(result.status).map(|reason| (reason, result.selector.clone()))
            })
        {
            // Report the local error after draining independent work, without
            // replacing a global identity/cancellation/budget stop.
            self.record_stop(reason, Some(selector));
        }
        if self.continuation_stop.is_none() {
            let mut terminal = None;
            let delivered = self.output.delivered_ranges();
            for owner in self.original_selections() {
                if owner.complete {
                    continue;
                }
                let search = owner.status == ToolOutputSelectorStatus::Ok && owner.selector.is_search();
                let pending = if search {
                    shortened_search_cursor(owner)
                        .or_else(|| pending_search_context(owner, &delivered).into_iter().next())
                } else {
                    owner.continuation.clone().or_else(|| match owner.canonical_range {
                        Some(range) => Some(ToolOutputSelector::Bytes {
                            start: range.start, end: range.end,
                        }),
                        None => owner.child_selectors.first().cloned(),
                    })
                };
                if let Some(selector) = pending {
                    // A terminal enrichment miss cannot strand a different
                    // selector's recoverable remainder.
                    terminal = Some((ContinuationStopReason::Budget, selector));
                    break;
                }
                terminal.get_or_insert_with(|| {
                    let reason = if search && missing_search_context(owner).is_empty()
                        && owner.value.as_ref().is_some_and(|value| value["enclosing_complete"] == false)
                    {
                        ContinuationStopReason::EnrichmentUnavailable
                    } else {
                        ContinuationStopReason::IncompleteOwnerResult
                    };
                    (reason, owner.selector.clone())
                });
            }
            if let Some((reason, selector)) = terminal {
                self.record_stop(reason, Some(selector));
            }
        }
        loop {
            if self
                .projected_size(self.continuation_stop.as_ref())
                .tokens()
                <= self.token_ceiling
            {
                self.materialize_reconstruction();
                break;
            }
            let Some(checkpoint) = self.checkpoints.pop() else {
                // Error text is optional metadata; recovered source bytes remain exact.
                if let Some(stop) = self.continuation_stop.as_mut() {
                    stop.message = None;
                }
                break;
            };
            self.output.results.truncate(checkpoint.length);
            self.result_owners.truncate(checkpoint.length);
            self.output.complete = checkpoint.complete;
            self.output.results[checkpoint.index].continuation = checkpoint.continuation;
            self.output.results[checkpoint.index].complete = checkpoint.owner_complete;
            self.rollback_costs(checkpoint.length, checkpoint.index, checkpoint.owner_cost);
            self.followed_selectors.pop();
            self.drained_continuation_pages = self.drained_continuation_pages.saturating_sub(1);
            self.record_stop(ContinuationStopReason::Budget, Some(checkpoint.selector));
        }
        merge_adjacent_recovery_pages(&mut self.output.results);
        if self.output.complete
            && self.continuation_stop.as_ref().is_some_and(|stop| {
                matches!(
                    stop.reason,
                    ContinuationStopReason::Budget | ContinuationStopReason::PageLimit
                )
            })
            && recovery_envelope_fits(&self.output, None, self.token_ceiling)
        {
            // Reconstruction can satisfy overlapping owners from bytes already
            // delivered, including cached pages counted toward the page limit.
            // Do not advertise those bytes as pending work.
            self.continuation_stop = None;
        }
        DrainedRecoveryTransaction {
            output: self.output,
            drained_continuation_pages: self.drained_continuation_pages,
            continuation_stop: self.continuation_stop,
        }
    }

    fn rollback_costs(&mut self, length: usize, index: usize, cost: RecoveryResultCost) {
        self.result_costs.truncate(length);
        self.result_costs[index] = cost;
        for cached in &mut self.reconstructed {
            if cached
                .as_ref()
                .is_some_and(|cached| cached.source_length > length)
            {
                *cached = None;
            }
        }
        for (index, cursor) in self.covered_until.iter_mut().enumerate() {
            *cursor = self.output.results[index]
                .canonical_range
                .map_or(0, |range| range.start);
        }
        self.refresh_reconstruction();
    }

    fn refresh_reconstruction(&mut self) {
        for (index, owner) in self.output.results[..self.initial_result_count]
            .iter()
            .enumerate()
        {
            if owner.status == ToolOutputSelectorStatus::Ok || selector_stop_reason(owner.status).is_some() {
                continue;
            }
            // An omitted search/structured page can fit on its own. Its
            // cursor belongs to that delivered page, not to the old omission.
            // Preserve partial search context and the caller's page boundary.
            if owner.selector.is_paged() {
                if self.reconstructed[index].is_none()
                    && let Some((page_index, page)) = self.output.results.iter().enumerate()
                        .skip(self.initial_result_count)
                        .find(|(child, page)| self.result_owners[*child] == index
                            && page.selector == owner.selector
                            && page.status == ToolOutputSelectorStatus::Ok)
                {
                    self.reconstructed[index] = Some(ReconstructedSelection {
                        result: page.clone(),
                        cost: self.result_costs[page_index],
                        source_length: page_index + 1,
                        direct_index: Some(page_index),
                    });
                }
                continue;
            }
            let direct_index = self.output.results.iter().position(|page| {
                page.selector == owner.selector
                    && page.status == ToolOutputSelectorStatus::Ok
                    && page.complete
                    && page.continuation.is_none()
            });
            if self.reconstructed[index]
                .as_ref()
                .is_some_and(|cached| cached.direct_index == direct_index)
                || !selection_has_coverage_from(
                    owner,
                    &self.output.results,
                    &mut self.covered_until[index],
                )
            {
                continue;
            }
            if let Some(result) = reconstruct_selection(owner, &self.output.results) {
                self.reconstructed[index] = Some(ReconstructedSelection {
                    cost: RecoveryResultCost::new(&result),
                    result,
                    source_length: self.output.results.len(),
                    direct_index,
                });
            }
        }
    }

    fn fragment_is_reconstructed(&self, index: usize) -> bool {
        if index < self.initial_result_count {
            return false;
        }
        let page = &self.output.results[index];
        self.reconstructed.iter().flatten().any(|cached| {
            let owner = &cached.result;
            page.selector == owner.selector
                || (matches!(page.selector, ToolOutputSelector::Bytes { .. })
                    && owner.canonical_range.zip(page.canonical_range).is_some_and(
                        |(owner, page)| owner.start <= page.start && page.end <= owner.end,
                    ))
        })
    }

    fn projected_size(&self, stop: Option<&RecoveryContinuationStopV1>) -> TokenCountEstimate {
        let mut size = TokenCountEstimate::default();
        let mut count = 0;
        let mut complete = true;
        let mut any_success = false;
        let mut all_selections_complete = true;
        for (index, raw) in self.output.results.iter().enumerate() {
            if self.fragment_is_reconstructed(index) {
                continue;
            }
            let (result, cost) = self
                .reconstructed
                .get(index)
                .and_then(Option::as_ref)
                .map_or((raw, &self.result_costs[index]), |cached| {
                    (&cached.result, &cached.cost)
                });
            if count > 0 {
                size = size.add_delimited(TokenCountEstimate::new(","));
            }
            size = size.add_delimited(cost.serialized);
            count += 1;
            any_success |= result.status == ToolOutputSelectorStatus::Ok;
            all_selections_complete &=
                result.status == ToolOutputSelectorStatus::Ok && result.complete;
            complete &= result.status == ToolOutputSelectorStatus::Ok
                && result.complete
                && (result.selector.is_paged() || result.continuation.is_none());
        }
        if !self.reconstructed.iter().any(Option::is_some) {
            complete = self.output.complete;
        }
        size = size.add_delimited(self.envelope_costs[usize::from(complete)]);
        // Cached envelopes have no results and therefore a "failed" status.
        let status = if complete && any_success && all_selections_complete {
            "\"complete\""
        } else if any_success {
            "\"partial\""
        } else {
            "\"failed\""
        };
        size = size
            .subtract_delimited(TokenCountEstimate::new("\"failed\""))
            .add_delimited(TokenCountEstimate::new(status));
        if let Some(stop) = stop {
            size = size
                .add_delimited(TokenCountEstimate::new(",\"continuation_stop\":"))
                .add_delimited(recovery_size(stop));
        }
        size
    }

    fn materialize_reconstruction(&mut self) {
        if !self.reconstructed.iter().any(Option::is_some) {
            return;
        }
        let keep = (0..self.output.results.len())
            .map(|index| !self.fragment_is_reconstructed(index))
            .collect::<Vec<_>>();
        self.output.results = std::mem::take(&mut self.output.results)
            .into_iter()
            .enumerate()
            .filter_map(|(index, result)| {
                keep[index].then(|| {
                    self.reconstructed
                        .get_mut(index)
                        .and_then(Option::take)
                        .map_or(result, |cached| cached.result)
                })
            })
            .collect();
        self.output.complete = self.output.results.iter().all(|result| {
            result.status == ToolOutputSelectorStatus::Ok
                && result.complete
                && (result.selector.is_paged() || result.continuation.is_none())
        });
    }
}

pub fn recovery_call_succeeded(
    output: &ReadToolOutputResult,
    stop: Option<&RecoveryContinuationStopV1>,
) -> bool {
    let bounded_stop = stop.is_some_and(|stop| matches!(
        stop.reason, ContinuationStopReason::Budget | ContinuationStopReason::PageLimit
    ));
    if stop.is_some() && !bounded_stop {
        return false;
    }
    if output.selection_status() == "complete" {
        return true;
    }
    output.unavailable_ranges.is_empty()
        && !output.results.is_empty()
        && stop.is_some_and(|stop| {
            bounded_stop
                && stop.resumable
                && (stop.selector.is_some() || !stop.page_selectors.is_empty())
        })
        && output.results.iter().all(|result| {
            matches!(
                result.status,
                ToolOutputSelectorStatus::Ok
                    | ToolOutputSelectorStatus::SelectorTooLarge
                    | ToolOutputSelectorStatus::AggregateOmitted
            )
        })
}
