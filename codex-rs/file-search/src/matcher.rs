use super::FileSearchSnapshot;
use super::IndexedPath;
use super::QuerySubmission;
use super::SessionInner;
use super::WalkDiagnostics;
use super::WorkSignal;
use super::ranking::Ranker;
use crossbeam_channel::Receiver;
use crossbeam_channel::after;
use crossbeam_channel::never;
use crossbeam_channel::select;
use nucleo::Nucleo;
use nucleo::pattern::CaseMatching;
use nucleo::pattern::Normalization;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// Rewrites Windows path separators to the slash used by the index.
/// Keep backslashes only where the nucleo atom grammar treats them as escapes.
fn match_query(query: &str) -> Cow<'_, str> {
    if !cfg!(windows) || !query.contains('\\') {
        return Cow::Borrowed(query);
    }
    let mut normalized = String::with_capacity(query.len());
    let mut chars = query.chars().peekable();
    let mut at_start = true;
    let mut after_negation = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(space) = chars.next_if(|c| c.is_whitespace()) {
                normalized.push('\\');
                normalized.push(space);
            } else {
                let is_escape = match chars.peek() {
                    Some('!') => at_start,
                    Some('^' | '\'') => at_start || after_negation,
                    Some('$') => chars.clone().nth(1).is_none_or(char::is_whitespace),
                    _ => false,
                };
                normalized.push(if is_escape { '\\' } else { '/' });
            }
            at_start = false;
            after_negation = false;
        } else {
            normalized.push(c);
            after_negation = at_start && c == '!';
            at_start = c.is_whitespace();
        }
    }
    Cow::Owned(normalized)
}

/// Plain ASCII path growth cannot reinterpret operators or change normalization.
/// Other edits rematch the retained index, never the filesystem.
fn can_filter_previous_candidates(previous: &str, next: &str) -> bool {
    !previous.is_empty()
        && next.starts_with(previous)
        && next
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./-".contains(&byte))
}

pub(super) fn matcher_worker(
    inner: Arc<SessionInner>,
    work_rx: Receiver<WorkSignal>,
    nucleo_notify_queued: Arc<AtomicBool>,
    mut nucleo: Nucleo<IndexedPath>,
) -> anyhow::Result<()> {
    const TICK_TIMEOUT_MS: u64 = 10;
    // Every publication ranks the whole matched set. While the walk or the
    // matcher is still running, a repeat publication of the same query
    // generation waits for a multiple of what the previous one cost. The first
    // publication of a generation and the terminal one are never deferred.
    const RANK_COOLDOWN_FACTOR: u32 = 4;
    const MAX_RANK_COOLDOWN: Duration = Duration::from_millis(200);
    let mut last_rank: Option<(Instant, Duration)> = None;
    let mut ranker = Ranker::new(inner.compute_indices);
    let cancel_requested = || inner.cancelled.load(Ordering::Relaxed);
    let shutdown_requested = || inner.shutdown.load(Ordering::Relaxed);

    let mut last_query: Option<QuerySubmission> = None;
    let mut last_snapshot = FileSearchSnapshot::default();
    let mut completed_generation = None;
    let mut metadata_changed = false;
    let mut next_notify = never();
    let mut will_notify = false;
    let mut walk_finished = false;
    let mut walk_diagnostics = WalkDiagnostics::default();

    loop {
        if cancel_requested() || shutdown_requested() {
            break;
        }
        select! {
            recv(work_rx) -> signal => {
                let Ok(signal) = signal else {
                    break;
                };
                match signal {
                    WorkSignal::QueryUpdated => {
                        let query = inner.latest_query.read_for_worker();
                        if let Some(last) = &last_query
                            && last.generation == query.generation
                        {
                            continue;
                        }
                        if last_query.as_ref().is_none_or(|last| last.text != query.text) {
                            let pattern_text = match_query(&query.text);
                            let append = last_query
                                .as_ref()
                                .is_some_and(|last| can_filter_previous_candidates(&match_query(&last.text), &pattern_text));
                            nucleo.pattern.reparse(
                                0,
                                &pattern_text,
                                CaseMatching::Ignore,
                                Normalization::Smart,
                                append,
                            );
                            ranker.set_pattern(&pattern_text);
                            last_snapshot = FileSearchSnapshot::default();
                            metadata_changed = true;
                        }
                        // Identical text can reuse match state, but a new
                        // generation still needs publication and completion.
                        last_query = Some(query);
                        will_notify = true;
                        next_notify = after(Duration::from_millis(0));
                    }
                    WorkSignal::NucleoNotify => {
                        nucleo_notify_queued.store(false, Ordering::Release);
                        // After the walk, a matcher notification may be the
                        // one that settles the search, so it replaces a
                        // deferred tick instead of waiting behind it.
                        if !will_notify || walk_finished {
                            will_notify = true;
                            next_notify = after(Duration::from_millis(TICK_TIMEOUT_MS));
                        }
                    }
                    WorkSignal::WalkComplete => {
                        walk_finished = true;
                        walk_diagnostics = inner.walk_diagnostics.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        metadata_changed = true;
                        // Replace any pending tick: the terminal publication
                        // must not wait behind a deferred intermediate one.
                        will_notify = true;
                        next_notify = after(Duration::from_millis(0));
                    }
                    WorkSignal::Shutdown => {
                        break;
                    }
                }
            }
            recv(next_notify) -> _ => {
                will_notify = false;
                let status = nucleo.tick(TICK_TIMEOUT_MS);
                // A running match can still expose the previous query's snapshot.
                // Compare the parsed pattern while allowing updates during the walk.
                metadata_changed |= status.changed;
                let Some(query) = last_query.as_ref() else { continue; };
                if cancel_requested() || shutdown_requested() {
                    break;
                }
                // A newer query may win before its coalesced work signal is read.
                // Preserve the pending matcher change, but don't rank obsolete work.
                if !inner.latest_query.is_current(query.generation) {
                    continue;
                }
                let current_pattern = &nucleo.pattern.column_pattern(0).atoms;
                let snapshot_pattern = &nucleo.snapshot().pattern().column_pattern(0).atoms;
                let settled = walk_finished && !status.running;
                if metadata_changed
                    && current_pattern == snapshot_pattern
                    && !settled
                    && last_snapshot.generation == query.generation
                    && let Some((ranked_at, rank_cost)) = last_rank
                    && let Some(wait) = (rank_cost * RANK_COOLDOWN_FACTOR)
                        .min(MAX_RANK_COOLDOWN)
                        .checked_sub(ranked_at.elapsed())
                    && !wait.is_zero()
                {
                    // `metadata_changed` stays set for the rescheduled tick.
                    will_notify = true;
                    next_notify = after(wait);
                    continue;
                }
                if metadata_changed && current_pattern == snapshot_pattern {
                    let rank_started = Instant::now();
                    let snapshot = nucleo.snapshot();
                    let matches = ranker.top_matches(snapshot, inner.limit, &inner.search_directories);

                    let result = FileSearchSnapshot {
                        query: query.text.clone(),
                        generation: query.generation,
                        matches,
                        total_match_count: snapshot.matched_item_count() as usize,
                        scanned_file_count: snapshot.item_count() as usize,
                        walk_complete: walk_finished && walk_diagnostics.reasons.is_empty(),
                        incompleteness_reasons: walk_diagnostics.reasons.clone(),
                        incompleteness_details: walk_diagnostics.details.clone(),
                        match_complete: walk_finished && !status.running,
                        cancelled: false,
                    };
                    last_snapshot = result;
                    inner.reporter.on_update(&last_snapshot);
                    metadata_changed = false;
                    last_rank = Some((Instant::now(), rank_started.elapsed()));
                } else if current_pattern == snapshot_pattern
                    && last_snapshot.generation != query.generation
                {
                    // No matcher or walk metadata changed; acknowledge the
                    // new generation without rebuilding the ranked top-N.
                    last_snapshot.generation = query.generation;
                    last_snapshot.match_complete = walk_finished && !status.running;
                    inner.reporter.on_update(&last_snapshot);
                }
                if !status.running && walk_finished
                    && current_pattern == snapshot_pattern
                    && inner.latest_query.is_current(query.generation)
                    && completed_generation != Some(query.generation)
                    && !cancel_requested()
                    && !shutdown_requested()
                {
                    if !last_snapshot.match_complete {
                        last_snapshot.query = query.text.clone();
                        last_snapshot.generation = query.generation;
                        last_snapshot.match_complete = true;
                        inner.reporter.on_update(&last_snapshot);
                    }
                    completed_generation = Some(query.generation);
                    inner.reporter.on_complete_snapshot(&last_snapshot);
                }
            }
            default(Duration::from_millis(100)) => {
                // Occasionally check the cancel flag.
            }
        }

        if cancel_requested() || shutdown_requested() {
            break;
        }
    }

    let latest = inner.latest_query.current();
    if completed_generation != Some(latest.generation) {
        if last_query
            .as_ref()
            .is_none_or(|query| query.text != latest.text)
        {
            last_snapshot = FileSearchSnapshot::default();
        }
        last_snapshot.query = latest.text;
        last_snapshot.generation = latest.generation;
        last_snapshot.match_complete = false;
        last_snapshot.cancelled = true;
        // The matcher can see cancellation before WalkComplete is delivered.
        // Preserve errors the walker had already observed at that point.
        let mut diagnostics = inner
            .walk_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        diagnostics.record_cancelled();
        last_snapshot.incompleteness_reasons = diagnostics.reasons;
        last_snapshot.incompleteness_details = diagnostics.details;
        inner.reporter.on_update(&last_snapshot);
        inner.reporter.on_complete_snapshot(&last_snapshot);
    }

    Ok(())
}
