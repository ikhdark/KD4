//! Owns which failed checks of a turn no later launch has answered again.

use codex_command_analysis::checks::CommandChecks;
use codex_command_analysis::checks::LaunchEnd;
use codex_utils_absolute_path::AbsolutePathBuf;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::CheckEnd;
use crate::tools::context::CheckFailure;

/// The first words name the notice in recorded sessions.
const ANSWER_DEFERRED: &str = "Final answer deferred: a check failed, and no later run of it passed.";
const SETTLE_FAILED_CHECK: &str = concat!(
    "If you changed anything since, run it again; if not, fix the cause first. ",
    "If the failure is expected, older than your work or not yours to fix, say so in the answer. This holds a finished answer once.",
);
/// A notice names the newest failures. The finished turn keeps all of them on record.
const MAX_NAMED_FAILURES: usize = 3;

/// Present once this turn was asked about its failed checks.
struct Asked;

/// The number of a turn's first request. What an earlier turn launched has the one before it.
pub(super) const FIRST_REQUEST: u64 = 1;

/// The checks of one launch, or its runs that correct what a check reports.
#[derive(Clone, Debug)]
pub(super) struct LaunchedChecks {
    /// The request that made the launch, and its place in that request.
    pub(super) order: (u64, u64),
    pub(super) call_id: Option<String>,
    pub(super) checks: CommandChecks,
}

struct FinishedChecks {
    launch: LaunchedChecks,
    end: LaunchEnd,
}

struct FailedChecks {
    /// With only the checks that can be what failed.
    launch: LaunchedChecks,
    failure: CheckFailure,
    /// Those of them that no later launch has answered.
    open: CommandChecks,
    /// A later launch ran one of these again and lost its exit code.
    reran_unseen: bool,
}

impl FailedChecks {
    /// Whether anything of it is open after a later launch.
    fn stands_after(&mut self, later: &CommandChecks, end: LaunchEnd) -> bool {
        self.reran_unseen |= later.hide_a_result_of(&self.open, end);
        match later.leave_open(&self.open, end) {
            Some(open) => {
                self.open = open;
                true
            }
            None => false,
        }
    }

    fn sentence(&self) -> String {
        let Self { launch, failure, open, reran_unseen } = self;
        let end = match failure.end {
            CheckEnd::ExitCode(code) => format!("ended with exit code {code}"),
            CheckEnd::Stopped => "was stopped before it ended".to_owned(),
            CheckEnd::Unknown => "ended without a known result".to_owned(),
        };
        let excerpt = failure.excerpt.as_ref()
            .filter(|_| failure.end != CheckEnd::Stopped)
            .map(|excerpt| format!(" ({excerpt})"))
            .unwrap_or_default();
        let part = if *open == launch.checks { String::new() } else { format!("{open} ") };
        let since = if *reran_unseen { "has no known result since" } else { "was not run again" };
        format!("{} {end} and {part}{since}{excerpt}.", launch.checks)
    }
}

/// What a finished turn says about its failed checks.
#[derive(Default)]
pub(super) struct StandingFailures {
    /// One sentence for each launch whose failure stands.
    pub(super) sentences: Vec<String>,
    pub(super) calls: Vec<String>,
}

impl super::TurnExecutionControl {
    /// Asks once for the checks that failed by themselves and were not answered by a later run.
    pub(crate) async fn failed_check_request(&self, session: &Session, turn: &TurnContext) -> Option<String> {
        if turn.extension_data.get::<Asked>().is_some() {
            return None;
        }
        let mut lines = Vec::new();
        for failed in self.checks.failed.iter().rev() {
            if lines.len() == MAX_NAMED_FAILURES {
                break;
            }
            if matches!(failed.failure.end, CheckEnd::ExitCode(_)) && failed.open.concern_project(turn.cwd()).await {
                let call = match &failed.launch.call_id {
                    Some(call_id) => crate::tools::runs::same_call(session, call_id).await,
                    None => None,
                };
                let call = call.map(|call| format!(" The same call again: run_command({call}).")).unwrap_or_default();
                lines.push(format!("{}{call}", failed.sentence()));
            }
        }
        if lines.is_empty() {
            return None;
        }
        turn.extension_data.insert(Asked);
        Some(format!("{ANSWER_DEFERRED} {SETTLE_FAILED_CHECK}\n{}", lines.join("\n")))
    }
}

#[derive(Default)]
pub(super) struct TurnChecks {
    finished: Vec<FinishedChecks>,
    failed: Vec<FailedChecks>,
    pub(super) log_incomplete: bool,
}

impl TurnChecks {
    /// Whether this is a new failure. Results can arrive in another order than their launches,
    /// so a launch that was made later can already have answered it.
    pub(super) fn finish(&mut self, launch: LaunchedChecks, failure: Option<CheckFailure>) -> bool {
        let end = match &failure {
            None => LaunchEnd::Passed,
            Some(CheckFailure { end: CheckEnd::ExitCode(_), .. }) => LaunchEnd::Failed,
            Some(_) => LaunchEnd::NoResult,
        };
        self.failed.retain_mut(|earlier| {
            earlier.launch.order > launch.order || earlier.stands_after(&launch.checks, end)
        });
        let is_new = failure.is_some_and(|failure| self.fail(&launch, failure, end));
        self.finished.push(FinishedChecks { launch, end });
        is_new
    }

    fn fail(&mut self, launch: &LaunchedChecks, failure: CheckFailure, end: LaunchEnd) -> bool {
        let Some(checks) = launch.checks.suspects(end) else {
            // Something else in the launch failed.
            return true;
        };
        let was_stopped = failure.end == CheckEnd::Stopped;
        let launch = LaunchedChecks { checks: checks.clone(), ..launch.clone() };
        let mut failed = FailedChecks { launch, failure, open: checks, reran_unseen: false };
        let order = failed.launch.order;
        let mut later = self.finished.iter().filter(|later| later.launch.order > order);
        if later.any(|later| !failed.stands_after(&later.launch.checks, later.end)) {
            return false;
        }
        self.failed.push(failed);
        !was_stopped
    }

    /// A failed build of a throwaway program says nothing about the project.
    pub(super) async fn standing_failures(&self, workspace: &AbsolutePathBuf) -> StandingFailures {
        let mut standing = StandingFailures::default();
        for failed in &self.failed {
            if failed.open.concern_project(workspace).await {
                standing.sentences.push(failed.sentence());
                standing.calls.extend(failed.launch.call_id.clone());
            }
        }
        standing
    }
}
