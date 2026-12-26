//! Turn-local observations for sampling and offline replay. Only the host supplies
//! observations; model text, user wording and transport retries are not signals.

mod refill;
pub use refill::PacketKind;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

const USER_STEERING: &str = concat!(
    "<user_steering>\n",
    "Apply the user's latest message before the next step it affects.\n",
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

const SLOW_BATCH: Duration = Duration::from_secs(15);
const REMINDER_INTERVAL: Duration = Duration::from_secs(60);
const LONG_COMMAND: Duration = Duration::from_secs(300);
const RAPID_REFILL_GENERATIONS: u8 = 3;
const REMINDER: &str = concat!(
    "<slow_command>\n",
    "Recent commands took substantial time. Shorten the next slow operations where practical.\n",
    "Batch independent work safely without overloading the machine or skewing measurements.\n",
    "About a minute per diagnostic script is a planning target, not a timeout or verification limit. Keep work intact when reliable evidence requires longer.\n",
    "Keep all required checks and their frequency, isolation, safety and authorization limits.\n",
    "Do not restart live work or repeat completed commands just to shorten them.\n",
    "</slow_command>",
);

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
            Self::SlowCommand => REMINDER,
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
    completed: Vec<(Instant, Instant)>,
    /// Slow commands whose reminder gave way to a background receipt.
    deferred: Vec<(Instant, Instant)>,
    last_notice: Option<Instant>,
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

    pub fn observe_command(&self, start: Instant, duration: Duration) {
        self.state().completed.push((start, start + duration));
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
        let mut intervals = std::mem::take(&mut self.completed);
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
            if intervals
                .iter()
                .any(|(start, end)| end.duration_since(*start) >= LONG_COMMAND)
            {
                self.queue(Notice::TimeRefresh);
            }
            intervals.append(&mut deferred);
            if delivery {
                self.deferred = intervals;
            } else if self
                .last_notice
                .is_none_or(|last| now.saturating_duration_since(last) >= REMINDER_INTERVAL)
                && slow_batch(&mut intervals)
            {
                self.last_notice = Some(now);
                self.queue(Notice::SlowCommand);
            }
        }
        self.unsampled[sent..].to_vec()
    }
}

fn slow_batch(intervals: &mut [(Instant, Instant)]) -> bool {
    if intervals.is_empty() {
        return false;
    }
    // Completion order can differ from launch order. Count overlapping commands
    // once and exclude gaps, model time between commands and output drain.
    intervals.sort_unstable();
    let mut through = intervals[0].0;
    let mut elapsed = Duration::ZERO;
    for &(start, end) in intervals.iter() {
        elapsed += end.saturating_duration_since(start.max(through));
        through = through.max(end);
        if elapsed >= SLOW_BATCH {
            return true;
        }
    }
    false
}
