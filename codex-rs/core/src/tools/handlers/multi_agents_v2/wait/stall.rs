//! Owns the regular look at awaited workers: whether one has something for the root, and which of them can no longer go on by themselves.

use std::collections::HashMap;
use std::time::Duration;

use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AttemptState;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use serde_json::Value;
use tokio::time::Instant;

use crate::agent::control::Occupation;
use crate::session::session::Session;

use super::super::spawn::unstarted::UnstartedSpawns;

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
/// The store learns within moments that a turn has ended. An attempt that is open for longer was
/// never started: the message for it did not reach the worker.
const UNSTARTED_AFTER: Duration = Duration::from_secs(10);
/// A turn is built within moments, or not at all.
const UNTAKEN_AFTER: Duration = Duration::from_secs(10);

const NOBODY_WORKS: &str = "None of the pending agents is working.";
const SOME_HALTED: &str = "Wait ended because a worker cannot go on by itself. The others work on.";
const PARKED: &str = "These wait until you answer them with send_message:";
/// What is said before and after the names.
const STOPPED: [&str; 2] = [
    "Stopped, with their work kept:",
    "followup_task continues one, agent_control/abandon ends its assignment.",
];
const UNTAKEN: [&str; 2] = [
    "Your message is there, but the turn for it could not be started:",
    "Another followup_task makes KD4 try again, agent_control/abandon ends the assignment.",
];
const UNSTARTED: [&str; 2] = [
    "Open but not started, because the message that starts them never reached them:",
    "Send it again with followup_task, or end the assignment with agent_control/abandon.",
];

/// Why an awaited worker does nothing.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Halt {
    /// It waits for a message.
    Parked,
    Stopped,
    /// Its turn has ended, and nothing will start its open attempt.
    Unstarted,
    /// The message is there, but no turn came of it.
    Untaken,
}

impl Halt {
    /// How long it has to last, so that what was just sent has the time to start.
    fn counts_after(self) -> Duration {
        match self {
            Self::Parked | Self::Stopped => CHECK_INTERVAL,
            Self::Unstarted => UNSTARTED_AFTER,
            Self::Untaken => UNTAKEN_AFTER,
        }
    }
}

pub(super) enum Found {
    /// The names of workers that published something or wait for an answer.
    News(Vec<String>),
    /// Some cannot go on, which the root did not know. Others work.
    Halted(String),
    /// None of them works, and nobody else can release them.
    Stalled(String),
}

/// One timer serves all questions: a second one in the same wait would cut off the looks.
pub(super) struct StallCheck {
    next_look: Instant,
    halted: HashMap<ThreadId, (Halt, Instant)>,
}

impl StallCheck {
    pub(super) fn new() -> Self {
        Self { next_look: Instant::now(), halted: HashMap::new() }
    }

    /// Ends when the root has to know something about these `started` workers. `holders` are those
    /// on which queued ones depend, or `None` while a queued one can still start by itself.
    /// Dropping and calling it again keeps its pace.
    pub(super) async fn watch(
        &mut self,
        session: &Session,
        started: &[ThreadId],
        holders: impl Fn() -> Option<Vec<ThreadId>>,
        news: impl Fn() -> Vec<String>,
    ) -> Found {
        let coordinator = session.services.agent_control.task_coordinator();
        loop {
            tokio::time::sleep_until(self.next_look).await;
            // A worker that begins to wait writes no event.
            let workers = news();
            if !workers.is_empty() {
                return Found::News(workers);
            }
            let holders = holders();
            let mut covered = started.to_vec();
            covered.extend(holders.iter().flatten().filter(|thread| !started.contains(thread)));
            let halted = self.look(session, &covered).await;
            self.next_look = Instant::now() + CHECK_INTERVAL;
            let all_halted = holders.is_some() && !covered.is_empty() && halted.len() == covered.len();
            let one_waits = halted.iter().any(|(_, halt)| *halt == Halt::Parked);
            if all_halted {
                // Another worker can send a message or change a prerequisite.
                if !one_waits || !any_worker_works(session).await {
                    return Found::Stalled(format!("{NOBODY_WORKS}{}", describe(session, &halted)));
                }
                // The root knows that they wait for it and covers nobody who works.
                let waiting = coordinator.claim_reminder(&covered);
                if !waiting.is_empty() {
                    return Found::News(waiting);
                }
            }
            let unknown = halted.into_iter()
                .filter(|(binding, halt)| *halt != Halt::Parked && coordinator.claim_halted(binding.attempt_id))
                .collect::<Vec<_>>();
            if !unknown.is_empty() {
                return Found::Halted(format!("{SOME_HALTED}{}", describe(session, &unknown)));
            }
        }
    }

    /// Those that have done nothing for long enough.
    async fn look(&mut self, session: &Session, threads: &[ThreadId]) -> Vec<(AgentTaskBinding, Halt)> {
        let coordinator = session.services.agent_control.task_coordinator();
        let parked = coordinator.parked_among(threads);
        let bindings = coordinator.bindings_for_recovery();
        let mut halted = Vec::new();
        for thread in threads {
            let id = thread.to_string();
            let binding = bindings.iter().find(|binding| binding.thread_id.as_deref() == Some(id.as_str()));
            let halt = match binding {
                Some(_) if parked.contains(thread) => Some(Halt::Parked),
                Some(binding) => halt_of(session, *thread, binding).await,
                None => None,
            };
            let (Some(binding), Some(halt)) = (binding, halt) else {
                self.halted.remove(thread);
                continue;
            };
            let entry = self.halted.entry(*thread).or_insert_with(|| (halt, Instant::now()));
            if entry.0 != halt {
                *entry = (halt, Instant::now());
            }
            if entry.1.elapsed() >= halt.counts_after() {
                halted.push((binding.clone(), halt));
            }
        }
        halted
    }
}

/// `None` for a worker that works, is about to, or whose end the store is about to learn.
async fn halt_of(session: &Session, thread: ThreadId, binding: &AgentTaskBinding) -> Option<Halt> {
    let control = &session.services.agent_control;
    let status = control.get_status(thread).await;
    if status == AgentStatus::Running {
        return None;
    }
    // Its last status does not say what it has received since.
    match control.occupation(thread).await {
        Some(Occupation::Works) => return None,
        Some(Occupation::HasUntakenMessage) => return Some(Halt::Untaken),
        None => {}
    }
    // Without a live or retained runtime only a follow-up can continue it.
    if matches!(status, AgentStatus::Interrupted | AgentStatus::NotFound) {
        return Some(Halt::Stopped);
    }
    let task = control.task_coordinator().get_agent_task_authorization(binding.assignment_id).await.ok()?;
    (task.current_attempt.state == AttemptState::Active).then_some(Halt::Unstarted)
}

/// Whether a worker of this root, awaited or not, works or will start by itself.
pub(super) async fn any_worker_works(session: &Session) -> bool {
    let spawns = UnstartedSpawns::of(session);
    let queued = spawns.paths();
    if !queued.is_empty() && spawns.held_up_by(&queued).is_none() {
        return true;
    }
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let threads = coordinator.bindings_for_recovery().into_iter()
        .filter_map(|binding| ThreadId::from_string(&binding.thread_id?).ok())
        .collect::<Vec<_>>();
    let parked = coordinator.parked_among(&threads);
    for thread in threads.into_iter().filter(|thread| !parked.contains(thread)) {
        if control.occupation(thread).await == Some(Occupation::Works) {
            return true;
        }
    }
    false
}

fn describe(session: &Session, halted: &[(AgentTaskBinding, Halt)]) -> String {
    let names = |wanted: Halt| halted.iter()
        .filter(|(_, halt)| *halt == wanted)
        .map(|(binding, _)| binding.agent_path.clone())
        .collect::<Vec<_>>();
    let mut text = String::new();
    for (halt, [state, advice]) in [(Halt::Stopped, STOPPED), (Halt::Unstarted, UNSTARTED), (Halt::Untaken, UNTAKEN)] {
        let names = names(halt);
        if !names.is_empty() {
            let names = crate::session::turn_execution::bounded_path_list(&names);
            text.push_str(&format!(" {state} {names}. {advice}"));
        }
    }
    let waiting = halted.iter()
        .filter(|(_, halt)| *halt == Halt::Parked)
        .filter_map(|(binding, _)| ThreadId::from_string(binding.thread_id.as_deref()?).ok())
        .collect::<Vec<_>>();
    if !waiting.is_empty() {
        let rows = session.services.agent_control.task_coordinator().describe_parked(&waiting);
        text.push_str(&format!(" {PARKED} {}", Value::from(rows)));
    }
    text
}
