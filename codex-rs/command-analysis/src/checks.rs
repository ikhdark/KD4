//! Owns which checks a launch makes, and when a later launch settles what an earlier one left
//! open. It compares command lines only; whether a check passed is known from its launch.

mod work;

use std::path::Path;

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::repairs_its_findings;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;
use work::Work;
use work::own_folder;

use crate::project_file::belongs_to_project;

const LABEL_CHARS: usize = 120;
const NAMED_CHECKS: usize = 3;

/// How a launch ended, as far as the harness knows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchEnd {
    Passed,
    Failed,
    /// It was stopped, or its exit code is unknown.
    NoResult,
}

/// The checks of one launch, and its runs that correct what a check reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommandChecks {
    checks: Vec<Check>,
    repairs: Vec<Check>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Check {
    /// The command as written, on one short line.
    label: String,
    tests: bool,
    /// It only compiles, so any later build of the same code settles it, and it settles no more.
    only_compiles: bool,
    /// Whether a failing exit code of the launch can be its own.
    decides_exit: bool,
    place: Place,
    work: Work,
}

/// A check answers only for the place that it runs in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Place {
    directory: String,
    selected: Vec<String>,
}

impl Check {
    fn of(command: &FoundCommand, cwd: &Path) -> Option<Self> {
        let (program, args) = command.argv.split_first()?;
        let directory = AbsolutePathBuf::resolve_path_against_base(command.place.directory(cwd), cwd);
        let directory = own_folder(program, args)
            .map_or_else(|| directory.clone(), |folder| AbsolutePathBuf::resolve_path_against_base(folder, &directory));
        // An assignment in front of a command does not make it another check.
        let selected = command.place.selected.iter().filter(|word| !word.contains('='));
        Some(Self {
            label: label(program, args),
            tests: command.class == CommandClass::Tests,
            only_compiles: command.class.only_compiles(),
            decides_exit: command.decides_exit,
            place: Place {
                directory: directory.to_string_lossy().to_lowercase(),
                selected: selected.cloned().collect(),
            },
            work: Work::of(program, args),
        })
    }

    fn settles(&self, open: &Self) -> bool {
        self.place == open.place
            && (open.only_compiles || !self.only_compiles)
            && self.work.covers(&open.work, open.only_compiles)
    }

    /// The paths that it names, else the folder that it runs in.
    fn subjects(&self) -> Vec<PathUri> {
        let directory = &self.place.directory;
        let mut subjects = self.work.paths()
            .map(|path| AbsolutePathBuf::resolve_path_against_base(path, directory))
            .collect::<Vec<_>>();
        if subjects.is_empty() {
            subjects.push(AbsolutePathBuf::resolve_path_against_base(directory, directory));
        }
        subjects.iter().map(PathUri::from_abs_path).collect()
    }
}

impl CommandChecks {
    pub fn of(contents: &LaunchContents, cwd: &Path) -> Option<Self> {
        let found = |wanted: fn(&FoundCommand) -> bool| {
            let commands = contents.commands.iter().filter(|command| wanted(command));
            commands.filter_map(|command| Check::of(command, cwd)).collect::<Vec<_>>()
        };
        let checks = found(|command| command.class.is_check());
        let repairs = found(|command| {
            command.class == CommandClass::Tooling
                && command.argv.split_first().is_some_and(|(program, args)| repairs_its_findings(program, args))
        });
        (!checks.is_empty() || !repairs.is_empty()).then_some(Self { checks, repairs })
    }

    /// Whether it checks anything, beside correcting what a check reports.
    pub fn has_checks(&self) -> bool {
        !self.checks.is_empty()
    }

    pub fn has_tests(&self) -> bool {
        self.checks.iter().any(|check| check.tests)
    }

    /// Those that can be what a launch that did not pass leaves open. Without a result it is all of them.
    pub fn suspects(&self, end: LaunchEnd) -> Option<Self> {
        let suspects = Self { checks: self.answering(end).cloned().collect(), repairs: Vec::new() };
        suspects.has_checks().then_some(suspects)
    }

    /// The checks that the end of the launch says something about. The exit code of a check in
    /// front of another command is lost, unless the launch ends with it.
    fn answering(&self, end: LaunchEnd) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(move |check| check.decides_exit || end == LaunchEnd::NoResult)
    }

    /// Whether they are about anything that the project keeps. A throwaway program in an ignored
    /// folder is nothing of it.
    pub async fn concern_project(&self, workspace: &AbsolutePathBuf) -> bool {
        let workspace = PathUri::from_abs_path(workspace);
        for subject in self.checks.iter().flat_map(Check::subjects) {
            if belongs_to_project(&workspace, &subject).await {
                return true;
            }
        }
        false
    }

    /// What stays open of `earlier` after a launch with these ended. A check answers an earlier
    /// one with any result, because that result is the newer answer. The launch that left them
    /// open went no further than its first failure, so an answer for one of them says nothing
    /// about those behind it: they failed, or they never ran.
    pub fn leave_open(&self, earlier: &Self, end: LaunchEnd) -> Option<Self> {
        let repairs = self.repairs.iter().filter(|repair| end == LaunchEnd::Passed || !repair.decides_exit);
        let answers = self.answering(end).chain(repairs).collect::<Vec<_>>();
        let answered = earlier.checks.iter().rposition(|open| answers.iter().any(|answer| answer.settles(open)));
        let open = &earlier.checks[answered.map_or(0, |last| last + 1)..];
        (!open.is_empty()).then(|| Self { checks: open.to_vec(), repairs: Vec::new() })
    }

    /// Whether a pass of a launch with these shows that every check of `other` passes. Unlike an answer
    /// for the last one, this needs each of them.
    pub fn covers(&self, other: &Self) -> bool {
        other.checks.iter().all(|check| self.answering(LaunchEnd::Passed).any(|answer| answer.settles(check)))
    }

    /// Whether a launch with these ran something of `open` again, but nobody knows how that ended.
    pub fn hide_a_result_of(&self, open: &Self, end: LaunchEnd) -> bool {
        end != LaunchEnd::NoResult
            && self.checks.iter().filter(|check| !check.decides_exit)
                .any(|check| open.checks.iter().any(|open| check.settles(open)))
    }
}

/// Names the commands for a reader: `` `cargo clippy` or `cargo test` ``.
impl std::fmt::Display for CommandChecks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names = self.checks.iter().take(NAMED_CHECKS).map(|check| format!("`{}`", check.label)).collect::<Vec<_>>();
        if self.checks.len() > NAMED_CHECKS {
            names.push(format!("one of {} more checks", self.checks.len() - NAMED_CHECKS));
        }
        match names.split_last() {
            Some((last, [])) => formatter.write_str(last),
            Some((last, others)) => write!(formatter, "{} or {last}", others.join(", ")),
            None => Ok(()),
        }
    }
}

fn label(program: &str, args: &[String]) -> String {
    let words = args.iter().map(|arg| {
        let arg = arg.split_whitespace().collect::<Vec<_>>().join(" ");
        if arg.contains(' ') || arg.is_empty() { format!("\"{arg}\"") } else { arg }
    });
    let label = std::iter::once(program_name(program)).chain(words).collect::<Vec<_>>().join(" ");
    match label.char_indices().nth(LABEL_CHARS) {
        Some((end, _)) => format!("{} …", label[..end].trim_end()),
        None => label,
    }
}
