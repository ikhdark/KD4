//! Owns the wait of the root for its workers: which it covers, and what ends it.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_agent_task_store::AttemptId;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_tools::builtin_specs::CompletionMode;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

use crate::FunctionCallError;
use crate::agent::control::completion::Acceptance;
use crate::agent::control::completion::ChildCompletionWait;
use crate::agent::control::completion::ChildWatch;
use crate::agent::control::completion::CompletionReason;
use crate::agent::control::completion::NotStartedChild;
use crate::agent::control::completion::PendingChild;
use crate::session::session::Session;

use super::super::spawn::unstarted::SpawnStage;
use super::super::spawn::unstarted::UnstartedSpawns;
use super::super::target::resolve_agent_target;
use super::super::task_store_errors::task_store_context_error;
use super::arguments::WaitArgs;
use super::authority::nothing_open;
use super::open_wait::OpenWait;
use super::open_wait::wait_until_deadline;
use super::progress::WaitProgress;
use super::receipt_batch::ReceiptBatch;
use super::receivers::observe_wait_enrichment;
use super::result::MAILBOX_WAKE_MESSAGE;
use super::result::STEERED_WAKE;
use super::result::WaitAgentResult;
use super::result::wait_cancelled;
use super::result_mail::news_by_mail;
use super::result_mail::results_in_history;
use super::result_mail::results_in_messages;
use super::stall::Found;
use super::stall::StallCheck;
use super::stall::any_worker_works;

const TARGET_RESOLUTIONS: usize = 8;

fn news_from_workers(paths: &[String]) -> String {
    format!(
        "Wait ended because a worker published something for you or waits for your answer; it arrives with your next request: {}.",
        crate::session::turn_execution::bounded_path_list(paths),
    )
}

const HAD_BEFORE: &str =
    "You had these results before, so this wait ended at once. Other workers still work: a wait without targets covers them.";
const NOT_STARTED: &str =
    "Wait ended because a queued worker was not started, so nobody does its work: not_started says why. The others work on.";

/// Attempts that an earlier wait of this session returned.
#[derive(Default)]
struct ReturnedAttempts(Mutex<HashSet<AttemptId>>);

type Starting = Pin<Box<dyn Future<Output = (String, SpawnStage)> + Send>>;

/// The workers of one wait. Queued ones join the watch when they start.
struct Awaited {
    watch: ChildWatch,
    queued: FuturesUnordered<Starting>,
    queued_paths: Vec<String>,
    not_started: Vec<NotStartedChild>,
}

impl Awaited {
    fn queue(&mut self, path: String, stage: tokio::sync::watch::Receiver<SpawnStage>) {
        if !self.queued_paths.contains(&path) {
            self.queued_paths.push(path.clone());
            self.queued.push(Box::pin(async move { (path, SpawnStage::settled(stage).await) }));
        }
    }

    fn nothing_left(&self) -> bool {
        self.queued_paths.is_empty() && self.watch.pending_threads().is_empty()
    }
}

/// How a wait ended, with the sentence for it unless it simply completed.
struct Ended(CompletionReason, Option<String>, Cause);

#[derive(Clone, Copy, Eq, PartialEq)]
enum Cause {
    /// No worker of the wait is left, or none of them works.
    NothingWorks,
    Mail,
    Other,
}

/// What a wait covers, and when that is enough.
struct Scope {
    mode: CompletionMode,
    /// It names no worker, so news about any of them ends it.
    any_worker: bool,
}

pub(super) async fn wait_for_workers(
    open: &mut OpenWait<'_>,
    args: &WaitArgs,
    call_id: &str,
) -> Result<WaitAgentResult, FunctionCallError> {
    let caller = open.turn.session_source.get_agent_path().unwrap_or_else(AgentPath::root);
    let targets = args.targets();
    let select = select_workers(open, &caller, &targets);
    let mut awaited = tokio::select! {
        biased;
        _ = open.cancellation_token.cancelled() => return Err(wait_cancelled()),
        selected = select => selected?,
    };
    if targets.is_empty() && awaited.nothing_left() {
        return nothing_open(open.session, &caller).await;
    }
    let returned = open.session.services.session_extension_data.get_or_init(ReturnedAttempts::default);
    let scope = Scope { mode: args.mode(), any_worker: targets.is_empty() };
    let Ended(reason, message, cause) = follow(open, &mut awaited, scope, &returned).await?;
    let has_news = !awaited.not_started.is_empty()
        || awaited.watch.outcomes.iter().any(|outcome| !outcome.returned_before);

    let mut pending = awaited.watch.pending_children();
    pending.extend(awaited.queued_paths.into_iter().map(|task_name| PendingChild { task_name, thread_id: None }));
    let mut completion = ChildCompletionWait {
        reason,
        outcomes: std::mem::take(&mut awaited.watch.outcomes),
        not_started: awaited.not_started,
        pending,
        acceptance: Acceptance::NotEvaluated,
    };
    drop(awaited.watch);
    let attempts = completion.terminal_attempts();
    let in_messages = results_in_messages(open, caller.as_str(), &attempts).await;
    let batch = ReceiptBatch::new(completion.fit_receipts(&in_messages));
    let recovery = observe_wait_enrichment(
        open.deadline, open.cancellation_token, batch.retain(open.session, call_id),
    ).await.flatten();
    // The wait can see a sealed receipt before the runtime publishes its terminal metric.
    // Reconcile those exact attempts before the root gets a plan revision.
    if !attempts.is_empty() {
        let _ = observe_wait_enrichment(
            open.deadline, open.cancellation_token,
            open.session.settle_spawn_rows(Some(&attempts), Some(open.cancellation_token), open.deadline),
        ).await;
    }
    returned.0.lock().unwrap_or_else(PoisonError::into_inner).extend(attempts.into_values());
    let others_work = !has_news && cause == Cause::NothingWorks && any_worker_works(open.session).await;
    // Without a message nothing is left of what the wait covered.
    let message = message.or_else(|| others_work.then(|| HAD_BEFORE.to_string()));
    let mut result = WaitAgentResult::selected(completion, recovery);
    // The root had all of this before, and no worker at all works, so nothing changes by itself.
    result.idle = !has_news && cause == Cause::NothingWorks && !others_work;
    result.mailbox_wake = cause == Cause::Mail;
    if let Some(message) = message {
        result.message = message;
    }
    Ok(result)
}

async fn select_workers(
    open: &OpenWait<'_>,
    caller: &AgentPath,
    targets: &[String],
) -> Result<Awaited, FunctionCallError> {
    let spawns = UnstartedSpawns::of(open.session);
    let watch = open.session.services.agent_control.watch_children(caller.clone()).await.map_err(store_error)?;
    let mut awaited = Awaited {
        watch, queued: FuturesUnordered::new(), queued_paths: Vec::new(), not_started: Vec::new(),
    };
    if targets.is_empty() {
        // Queued ones first: one that starts in between is then found by its binding.
        for path in spawns.paths() {
            if let Some(stage) = spawns.stage_of(&path) {
                awaited.queue(path, stage);
            }
        }
        awaited.watch.add_open().await.map_err(store_error)?;
        return Ok(awaited);
    }
    let mut started = Vec::new();
    for target in targets {
        let path = caller.resolve(target).ok().map(|path| path.to_string());
        match path.and_then(|path| Some((spawns.stage_of(&path)?, path))) {
            Some((stage, path)) => awaited.queue(path, stage),
            None => started.push(target.as_str()),
        }
    }
    let threads = resolve_threads(open, &started).await?;
    awaited.watch.add(&threads).await.map_err(store_error)?;
    Ok(awaited)
}

async fn follow(
    open: &mut OpenWait<'_>,
    awaited: &mut Awaited,
    scope: Scope,
    returned: &ReturnedAttempts,
) -> Result<Ended, FunctionCallError> {
    let session = open.session;
    let coordinator = session.services.agent_control.task_coordinator();
    let spawns = UnstartedSpawns::of(session);
    let mut stall = StallCheck::new();
    let returned = returned.0.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut judged = 0;
    let progress = WaitProgress::new(open.turn);
    loop {
        tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => return Ok(cancelled()),
            _ = open.input.steered() => return Ok(steered()),
            _ = awaited.watch.read_changed() => {}
        }
        let ended = &mut awaited.watch.outcomes[judged..];
        if !ended.is_empty() {
            let attempts = ended.iter().map(|outcome| outcome.attempt_id).collect::<Vec<_>>();
            let read = results_in_history(session, attempts.iter()).await;
            for outcome in ended {
                outcome.returned_before = returned.contains(&outcome.attempt_id) || read.contains(&outcome.attempt_id);
                judged += 1;
            }
        }
        if awaited.nothing_left() {
            return Ok(Ended(CompletionReason::Completed, None, Cause::NothingWorks));
        }
        // Whatever the root waits for, it has to know that nobody does this work.
        if scope.mode != CompletionMode::Ready && !awaited.not_started.is_empty() {
            return Ok(Ended(CompletionReason::Cancelled, Some(NOT_STARTED.to_string()), Cause::Other));
        }
        // What the root already has would end every later wait at once.
        let fresh = !awaited.not_started.is_empty()
            || awaited.watch.outcomes.iter().any(|outcome| !outcome.returned_before);
        if scope.mode == CompletionMode::Ready && fresh {
            return Ok(Ended(CompletionReason::Completed, None, Cause::Other));
        }
        let threads = awaited.watch.pending_threads();
        progress.waits_for(awaited.watch.pending_children().into_iter().map(|child| child.task_name)
            .chain(awaited.queued_paths.iter().cloned()));
        let Awaited { watch, queued, queued_paths, not_started } = &mut *awaited;
        // What the queued ones wait for can have been stopped. Then nothing here ever ends.
        let holders = || holding_threads(session, &spawns, queued_paths);
        let results_by_mail = scope.any_worker && scope.mode == CompletionMode::Ready;
        tokio::select! {
            biased;
            _ = open.cancellation_token.cancelled() => return Ok(cancelled()),
            _ = open.input.steered() => return Ok(steered()),
            _ = wait_until_deadline(open.deadline) => {
                return Ok(Ended(CompletionReason::TimedOut, None, Cause::Other));
            }
            Some((path, stage)) = queued.next() => {
                queued_paths.retain(|queued| *queued != path);
                let joined = match stage {
                    SpawnStage::NotStarted(reason) => Err(reason),
                    // A queued worker that was started is found by its name from now on.
                    _ => match resolve_agent_target(session, open.turn, &path).await {
                        Ok(thread) => watch.add(&[thread]).await.map_err(|error| error.to_string()),
                        Err(error) => Err(error.to_string()),
                    },
                };
                if let Err(reason) = joined {
                    not_started.push(NotStartedChild { task_name: path, reason });
                }
            }
            changed = watch.next_change() => changed.map_err(store_error)?,
            _ = news_by_mail(session, &returned, results_by_mail) => {
                return Ok(Ended(CompletionReason::Cancelled, Some(MAILBOX_WAKE_MESSAGE.to_string()), Cause::Mail));
            }
            found = stall.watch(session, &threads, holders, || coordinator.claim_news(&threads)) => {
                let (message, cause) = match found {
                    Found::News(workers) => (news_from_workers(&workers), Cause::Other),
                    Found::Halted(message) => (message, Cause::Other),
                    Found::Stalled(message) => (message, Cause::NothingWorks),
                };
                return Ok(Ended(CompletionReason::Cancelled, Some(message), cause));
            }
        }
    }
}

fn cancelled() -> Ended {
    Ended(CompletionReason::Cancelled, None, Cause::Other)
}

fn steered() -> Ended {
    Ended(CompletionReason::Cancelled, Some(STEERED_WAKE.to_string()), Cause::Other)
}

fn store_error(error: codex_agent_task_store::StoreError) -> FunctionCallError {
    task_store_context_error("wait_agent", "the wait could not read the task store", error)
}

/// The started workers on which the queued ones depend. `None` when a queued worker can still start
/// without any of them.
fn holding_threads(
    session: &Session,
    spawns: &UnstartedSpawns,
    queued: &[String],
) -> Option<Vec<ThreadId>> {
    let coordinator = session.services.agent_control.task_coordinator();
    let mut threads = Vec::new();
    for path in spawns.held_up_by(queued)? {
        let Some(binding) = AgentPath::try_from(path.as_str()).ok()
            .and_then(|path| coordinator.binding_for_agent_path(&path))
        else {
            continue;
        };
        if spawns.successor_of(binding.assignment_id).is_some() {
            return None;
        }
        threads.extend(binding.thread_id.and_then(|id| ThreadId::from_string(&id).ok()));
    }
    Some(threads)
}

async fn resolve_threads(open: &OpenWait<'_>, targets: &[&str]) -> Result<Vec<ThreadId>, FunctionCallError> {
    // Overlap cold recoveries, but report the first failing target in caller order.
    let lookups = targets.iter()
        .map(|target| resolve_agent_target(open.session, open.turn, target))
        .collect::<Vec<_>>();
    let resolved = futures::stream::iter(lookups)
        .buffered(TARGET_RESOLUTIONS)
        .collect::<Vec<_>>()
        .await;
    resolved.into_iter().collect()
}
