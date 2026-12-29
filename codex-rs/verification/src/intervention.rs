//! Turn-local observations for sampling and offline replay. Only the host supplies
//! observations; model text, user wording and transport retries are not signals.

mod refill;
mod slow_commands;
pub use refill::PacketKind;
use slow_commands::SlowCommands;
pub use slow_commands::TimedCommand;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

const USER_STEERING: &str = concat!(
    "<user_steering>\n",
    "Reconcile the full sequence of user messages before the next affected action.\n",
    "Keep compatible requests and constraints; later instructions replace only what conflicts.\n",
    "Answer status questions in progress, not instead of doing the work.\n",
    "Respect pauses until the user authorizes resuming the affected work.\n",
    "</user_steering>",
);
const RAPID_REFILL: &str = concat!(
    "<rapid_refill>\n",
    "Context refilled within three rounds of compaction; read smaller ranges, but still all required evidence.\n",
    "</rapid_refill>",
);
const TIME_REFRESH: &str = concat!(
    "<time_refresh>\n",
    "A command ran for five minutes or more; recheck anything time-sensitive.\n",
    "</time_refresh>",
);
const POPULATION_GAP: &str = concat!(
    "<population_gap>\n",
    "The command reported a partial or inconsistent population; check its denominators.\n",
    "</population_gap>",
);

const LONG_COMMAND: Duration = Duration::from_secs(300);
const RAPID_REFILL_GENERATIONS: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    UserSteering,
    RapidRefill,
    TimeRefresh,
    SlowCommand,
    PopulationGap,
}

impl Notice {
    pub fn kind(self) -> &'static str {
        match self {
            Self::UserSteering => "user_steering",
            Self::RapidRefill => "rapid_refill",
            Self::TimeRefresh => "time_refresh",
            Self::SlowCommand => "slow_command",
            Self::PopulationGap => "population_gap",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::UserSteering => USER_STEERING,
            Self::RapidRefill => RAPID_REFILL,
            Self::TimeRefresh => TIME_REFRESH,
            Self::SlowCommand => slow_commands::REMINDER,
            Self::PopulationGap => POPULATION_GAP,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Sampling {
    pub accepted_input: bool,
    pub terminal: bool,
}

#[derive(Debug, Default)]
pub struct Interventions(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    completed: Vec<TimedCommand>,
    /// Slow commands whose reminder gave way to a background receipt.
    deferred: Vec<TimedCommand>,
    slow_commands: SlowCommands,
    population_gap: bool,
    background_delivered: bool,
    user_steering: bool,
    committed_prompt: bool,
    generations_since_compaction: Option<u8>,
    rapid_refill: bool,
    projection: refill::Projection,
    // Exact retirement keeps the unsampled tail; a remote summary replaces it.
    unsampled: Vec<Notice>,
    resend: bool,
}

impl Interventions {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn inspect_report(&self, command: &[String], stdout: &[u8]) {
        if crate::workload::coverage::has_population_gap(command, stdout) {
            self.state().population_gap = true;
        }
    }

    pub fn observe_command(&self, command: TimedCommand) {
        self.state().completed.push(command);
    }

    /// Only committed prompts count. Startup establishes contact but is not a correction.
    pub fn user_input(&self, steering: bool) {
        let mut state = self.state();
        state.committed_prompt = true;
        state.user_steering |= steering;
    }

    /// A follow-up can arrive as a new turn rather than steering. Only an
    /// incorporated prompt can reconcile inherited work, never an agent event.
    pub fn pending_work(&self, open_plan: bool, live_commands: bool) {
        let mut state = self.state();
        if std::mem::take(&mut state.committed_prompt) && (open_plan || live_commands) {
            state.user_steering = true;
        }
    }

    /// A committed background receipt is the next action for this sample.
    /// Do not spend the slow-command cooldown or suppress other evidence.
    pub fn background_delivered(&self) {
        self.state().background_delivered = true;
    }

    /// Count settled logical generations, not projections, attempts or tool calls.
    pub fn generation_completed(&self) {
        let mut state = self.state();
        state.unsampled.clear();
        if let Some(count) = &mut state.generations_since_compaction {
            *count = count.saturating_add(1);
        }
    }

    /// A manual or compatibility summary starts a new window but is not itself pressure.
    pub fn compacted(&self, context_limit: bool) {
        let mut state = self.state();
        state.rapid_refill = context_limit
            && matches!(
                state.generations_since_compaction,
                Some(1..=RAPID_REFILL_GENERATIONS)
            );
        let rapid = state.rapid_refill;
        state.projection.rotate(rapid);
        state.generations_since_compaction = Some(0);
        state.resend = true;
    }

    pub fn projected(&self, kind: PacketKind, bytes: usize) {
        let mut state = self.state();
        if state.generations_since_compaction.is_some() {
            state.projection.observe(kind, bytes);
        }
    }

    pub fn projection_limit(&self, kind: PacketKind, normal: usize) -> usize {
        let state = self.state();
        if state
            .generations_since_compaction
            .is_some_and(|n| n < RAPID_REFILL_GENERATIONS)
        {
            state.projection.limit(kind, normal)
        } else {
            normal
        }
    }

    pub fn refill_summary(&self) -> Option<String> {
        self.state().projection.summary()
    }

    /// What the last slow-command notice was about.
    pub fn slow_summary(&self) -> Option<String> {
        self.state().slow_commands.summary()
    }

    pub fn take_notices(&self, now: Instant, sampling: Sampling) -> Vec<Notice> {
        self.state().take_notices(now, sampling)
    }
}

impl State {
    fn queue(&mut self, notice: Notice) {
        if !self.unsampled.contains(&notice) {
            self.unsampled.push(notice);
        }
    }

    fn take_notices(&mut self, now: Instant, sampling: Sampling) -> Vec<Notice> {
        // Consume each batch once, including when input or a terminal fence wins.
        let mut commands = std::mem::take(&mut self.completed);
        let mut deferred = std::mem::take(&mut self.deferred);
        self.committed_prompt = false;
        let steering = std::mem::take(&mut self.user_steering);
        let refill = std::mem::take(&mut self.rapid_refill);
        let population_gap = std::mem::take(&mut self.population_gap);
        let delivery = std::mem::take(&mut self.background_delivered);
        let resend = std::mem::take(&mut self.resend);
        // Agent mail during a retry cannot supersede an unsampled user correction.
        let pending_steering = self.unsampled.contains(&Notice::UserSteering);
        if sampling.terminal || steering || (sampling.accepted_input && !pending_steering) {
            self.unsampled.clear();
            if steering && !sampling.terminal {
                self.queue(Notice::UserSteering);
            }
            return self.unsampled.clone();
        }

        let sent = if resend { 0 } else { self.unsampled.len() };
        if !pending_steering {
            if population_gap {
                self.queue(Notice::PopulationGap);
            }
            if refill {
                self.queue(Notice::RapidRefill);
            }
            // One long process, not the sum of several short commands.
            if commands
                .iter()
                .any(|command| command.elapsed() >= LONG_COMMAND)
            {
                self.queue(Notice::TimeRefresh);
            }
            commands.append(&mut deferred);
            if delivery {
                self.deferred = commands;
            } else if self.slow_commands.report(now, commands) {
                self.queue(Notice::SlowCommand);
            }
        }
        self.unsampled[sent..].to_vec()
    }
}
