//! Which commands took long, and when that is worth a notice.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::time::Duration;
use std::time::Instant;

use codex_shell_command::launch::program_name;
use sha2::Digest;

pub(super) const REMINDER: &str = concat!(
    "<slow_command>\n",
    "The commands named below took long. Do not stop, restart or repeat them because of this notice.\n",
    "While a long command runs, go on with work that does not need its result; its completion arrives by itself. Run independent commands together unless that would distort a measurement.\n",
    "Before the next long command, check whether a smaller one answers the same question. A run that reliable evidence needs may take as long as it takes.\n",
    "</slow_command>",
);
const REUSE_THE_PROGRAM: &str = "The program that a build wrote stays usable while its sources are unchanged: run it directly, and put further cases in it instead of building another one.";

const SLOW_BATCH: Duration = Duration::from_secs(15);
const REMINDER_INTERVAL: Duration = Duration::from_secs(60);
const NAMED_COMMANDS: usize = 3;
const INLINE_SCRIPT: &str = "script";
const NAME_CHARS: usize = 100;
const SUBCOMMAND_CHARS: usize = 40;

/// A finished command as its host timed it.
#[derive(Debug)]
pub struct TimedCommand {
    start: Instant,
    elapsed: Duration,
    name: String,
    /// The program and its subcommand. Other arguments do not make it another command.
    kind: String,
    wrote_program: bool,
}

impl TimedCommand {
    /// `script` is what a shell ran, if the command was a shell.
    pub fn new(
        start: Instant,
        elapsed: Duration,
        command: &[String],
        script: Option<&str>,
        wrote_program: bool,
    ) -> Self {
        let words = match script {
            // A setup statement, pipeline or conditional is not the program
            // that ran. Identify opaque scripts without exposing their bodies
            // or launching another parser on the command completion path.
            Some(script) if script.trim().contains(['\n', '\r', ';', '|', '&', '$', '#', '(', ')', '{', '}'])
                || script.trim_start().starts_with(['\'', '"']) => {
                let shell = command.first().map(|word| program_name(word)).unwrap_or_default();
                // Only suppress a repeat of the same opaque script, not
                // unrelated programs launched by the same shell.
                let digest = hex::encode(sha2::Sha256::digest(script.as_bytes()));
                let name = format!("{shell} {INLINE_SCRIPT} {}", &digest[..10]);
                return Self { start, elapsed, name, kind: digest, wrote_program };
            }
            Some(script) => script.split_whitespace().collect(),
            None => command.iter().map(String::as_str).collect::<Vec<_>>(),
        };
        let (program, args) = words
            .split_first()
            .map_or((String::new(), &[][..]), |(program, args)| (program_name(program), args));
        // An inline script has no subcommand. Every one of them is the same kind.
        let subcommand = args
            .iter()
            .find(|word| !word.starts_with('-'))
            .filter(|word| word.len() <= SUBCOMMAND_CHARS && !word.contains(char::is_whitespace));
        let kind = subcommand.map_or_else(|| program.clone(), |word| format!("{program} {word}"));
        let line = args.iter().flat_map(|arg| arg.split_whitespace()).fold(program, |mut line, word| {
            if line.len() <= NAME_CHARS {
                line.push(' ');
                line.push_str(word);
            }
            line
        });
        let name = match line.char_indices().nth(NAME_CHARS) {
            Some((end, _)) => format!("{}…", &line[..end]),
            None => line,
        };
        Self { start, elapsed, name, kind, wrote_program }
    }

    pub(super) fn elapsed(&self) -> Duration {
        self.elapsed
    }
}

#[derive(Debug, Default)]
pub(super) struct SlowCommands {
    /// Kinds of commands that this turn was already told about.
    named: BTreeSet<String>,
    last_notice: Option<Instant>,
    summary: Option<String>,
}

impl SlowCommands {
    /// Whether these commands are worth a notice. Repeating a command that was already
    /// named, such as the next build, brings nothing new.
    pub(super) fn report(&mut self, now: Instant, mut ran: Vec<TimedCommand>) -> bool {
        if self
            .last_notice
            .is_some_and(|last| now.saturating_duration_since(last) < REMINDER_INTERVAL)
        {
            return false;
        }
        let waited = busy_time(&mut ran);
        if waited < SLOW_BATCH {
            return false;
        }
        ran.sort_by_key(|command| Reverse(command.elapsed));
        let count = ran.len();
        ran.truncate(NAMED_COMMANDS);
        if ran.first().is_none_or(|slowest| self.named.contains(&slowest.kind)) {
            return false;
        }
        let names = ran
            .iter()
            .map(|command| format!("{} ({} s)", command.name, command.elapsed.as_secs()))
            .collect::<Vec<_>>()
            .join("; ");
        let mut summary = match count {
            1 => format!("Slow command: {names}."),
            _ => format!("Slowest of {count} commands, {} s in total: {names}.", waited.as_secs()),
        };
        if ran.iter().any(|command| command.wrote_program) {
            summary.push(' ');
            summary.push_str(REUSE_THE_PROGRAM);
        }
        self.summary = Some(summary);
        self.last_notice = Some(now);
        self.named.extend(ran.into_iter().map(|command| command.kind));
        true
    }

    pub(super) fn summary(&self) -> Option<String> {
        self.summary.clone()
    }
}

/// Completion order can differ from launch order. Count overlapping commands once
/// and leave out gaps, model time between commands and output drain.
fn busy_time(ran: &mut [TimedCommand]) -> Duration {
    ran.sort_unstable_by_key(|command| command.start);
    let mut through = None;
    let mut busy = Duration::ZERO;
    for TimedCommand { start, elapsed, .. } in ran.iter() {
        let end = *start + *elapsed;
        let from = through.map_or(*start, |through: Instant| through.max(*start));
        busy += end.saturating_duration_since(from);
        through = Some(from.max(end));
    }
    busy
}
