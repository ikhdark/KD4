//! Join surviving generation spans to their own provider receipts during replay.
//! Never infer usage from cumulative counts, quota updates or the previous turn.

use crate::context_manager::ContextManager;
use crate::session::model_usage::UsageSource;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReasoningGenerationItem;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SamplingBoundaryItem;
use codex_protocol::protocol::TokenUsage;
use std::collections::HashMap;

type AttemptKey<'a> = (&'a str, &'a str);

struct Generation<'a> {
    record: &'a ReasoningGenerationItem,
    span: std::ops::Range<usize>,
}

#[derive(PartialEq)]
enum Attempt {
    Started,
    Settled,
    Ambiguous,
}

#[derive(Default)]
pub(super) struct ReasoningReplay<'a> {
    attempt: Option<(&'a SamplingBoundaryItem, usize)>,
    generation: Option<Generation<'a>>,
    // Terminal settlement can publish an interrupted delivery after later attempts.
    deferred: HashMap<AttemptKey<'a>, Generation<'a>>,
    attempts: HashMap<AttemptKey<'a>, Attempt>,
    unique_generations: HashMap<(&'a str, u32), bool>,
    last_generation: Option<&'a ReasoningGenerationItem>,
    receipts: HashMap<usize, (Generation<'a>, AttemptKey<'a>, &'a TokenUsage)>,
}

impl<'a> ReasoningReplay<'a> {
    pub(super) fn end_turn(&mut self) {
        self.attempt = None;
        self.generation = None;
        self.deferred.clear();
        self.last_generation = None;
    }

    pub(super) fn observe(&mut self, item: &'a RolloutItem, position: usize) {
        match item {
            RolloutItem::SamplingBoundary(boundary) => {
                if let Some((previous, _)) = self.attempt
                    && previous.turn_id != boundary.turn_id
                {
                    self.end_turn();
                }
                if let (Some((previous, _)), Some(record)) = (self.attempt, self.generation.take()) {
                    self.deferred.insert(
                        (previous.sampling_request_id.as_str(), previous.physical_attempt_id.as_str()),
                        record,
                    );
                }
                // A duplicate identity invalidates even a previously settled join.
                let key = (boundary.sampling_request_id.as_str(), boundary.physical_attempt_id.as_str());
                let fresh = self.attempts.insert(key, Attempt::Started).is_none();
                if !fresh {
                    self.attempts.insert(key, Attempt::Ambiguous);
                }
                self.attempt = fresh.then_some((boundary, position));
            }
            RolloutItem::ReasoningGeneration(record) => {
                // The live writer rejects overlapping or out-of-order spans.
                // Absolute positions can change between turns on resume.
                let ordered = self.last_generation.is_none_or(|previous| {
                    previous.turn_id != record.turn_id
                        || (previous.generation < record.generation && previous.end <= record.start)
                });
                if ordered {
                    self.last_generation = Some(record);
                }
                self.unique_generations
                    .entry((record.turn_id.as_str(), record.generation))
                    .and_modify(|unique| *unique = false)
                    .or_insert(true);
                if let Some((boundary, start)) = self.attempt
                    && self.generation.is_none()
                    && boundary.turn_id.as_ref() == Some(&record.turn_id)
                    && start < position
                    && record.end.checked_sub(record.start) == Some(position - start)
                    && (record.start == start || ordered)
                {
                    self.generation = Some(Generation { record, span: start..position });
                } else {
                    self.attempt = None;
                }
            }
            RolloutItem::EventMsg(EventMsg::TokenCount(event)) => {
                let Some(receipt) = &event.sampling_attempt else {
                    return;
                };
                let key = (receipt.sampling_request_id.as_str(), receipt.physical_attempt_id.as_str());
                if self.attempts.insert(key, Attempt::Settled) != Some(Attempt::Started) {
                    self.attempts.insert(key, Attempt::Ambiguous);
                    return;
                }
                let generation = if self.attempt.is_some_and(|(boundary, _)| {
                    receipt.sampling_request_id == boundary.sampling_request_id
                        && receipt.physical_attempt_id == boundary.physical_attempt_id
                }) {
                    self.attempt = None;
                    self.generation.take()
                } else {
                    // Normal delivery precedes the next boundary. Only terminal
                    // recovery publishes receipt-only rows out of order.
                    self.deferred.remove(&key).filter(|_| event.info.is_none())
                };
                // A recovered receipt has no UI snapshot. Forks deliberately
                // zero the ledger but preserve the original attempt for replay.
                // Neither case may supply a new accounting or calibration anchor.
                let source = event.usage_source.as_deref().and_then(UsageSource::from_wire);
                let consistent = match (source, &event.info) {
                    (Some(UsageSource::ProviderMetered), Some(info)) => info.last_token_usage == receipt.usage,
                    (Some(UsageSource::Inherited), Some(info)) => *info == info.for_fork(),
                    (Some(UsageSource::ProviderMetered | UsageSource::Inherited), None) => event.rate_limits.is_none(),
                    (Some(UsageSource::LocalEstimate) | None, _) => false,
                };
                if let Some(generation) = generation
                    && !receipt.sampling_request_id.is_empty()
                    && !receipt.physical_attempt_id.is_empty()
                    && consistent
                {
                    self.receipts.insert(generation.span.start, (generation, key, &receipt.usage));
                }
            }
            RolloutItem::Compacted(_) => *self = Self::default(),
            RolloutItem::EventMsg(
                EventMsg::TurnStarted(_)
                | EventMsg::TurnComplete(_)
                | EventMsg::ImportedTurnClosed(_)
                | EventMsg::TurnAborted(_)
                | EventMsg::ThreadRolledBack(_),
            ) => self.end_turn(),
            _ => {}
        }
    }

    fn unambiguous(&self, record: &ReasoningGenerationItem, key: AttemptKey<'_>) -> bool {
        self.attempts.get(&key) == Some(&Attempt::Settled)
            && self.unique_generations.get(&(record.turn_id.as_str(), record.generation)) == Some(&true)
    }

    pub(super) fn usage(&self, record: &ReasoningGenerationItem) -> Option<TokenUsage> {
        let (accepted, key, usage) = self.receipts.get(&record.start)?;
        (accepted.record == record && self.unambiguous(record, *key)).then(|| (*usage).clone())
    }

    pub(super) fn estimates(
        &self,
        history: &ContextManager,
        generations: &[ReasoningGenerationItem],
    ) -> HashMap<[u8; 32], TokenUsage> {
        if self.receipts.is_empty() {
            return HashMap::new();
        }
        // Cold installation can also remove old runtime notices *after*
        // materialization. Keep the exact path for all unaffected positions.
        let removable = history.raw_items().iter().position(|item| {
            super::is_unified_exec_resume_invalidation(item)
                || crate::unified_exec::process_inventory::is_process_inventory(item)
        });
        self.receipts
            .values()
            .filter_map(|(generation, attempt, usage)| {
                let record = generation.record;
                if !self.unambiguous(record, *attempt) {
                    return None;
                }
                if record.start == generation.span.start {
                    // Unshifted replay must have passed normal generation admission.
                    // Several empty generations can precede a nonempty span at this start.
                    let index = generations.partition_point(|entry| entry.end <= record.start);
                    if generations.get(index) != Some(record)
                        || removable.is_none_or(|index| index >= record.end)
                    {
                        return None;
                    }
                }
                let digest = history.replayed_reasoning_key(record, generation.span.clone())?;
                Some((digest, (*usage).clone()))
            })
            .collect()
    }
}
