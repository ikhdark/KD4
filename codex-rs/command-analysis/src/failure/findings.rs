//! Collects what a failed run names and decides which class explains the rest.

use super::Failure;
use super::FailureClass;
use super::MAX_PROBLEMS;
use super::Problem;
use super::environment;

const MAX_MESSAGE_BYTES: usize = 400;

/// A tool or the command line is at fault, the class that explains the others first.
const ENVIRONMENT: [FailureClass; 5] = [
    FailureClass::FileInUse,
    FailureClass::MissingProgram,
    FailureClass::AccessDenied,
    FailureClass::MissingPath,
    FailureClass::Network,
];

const CLASSES: usize = FailureClass::Unknown as usize + 1;

#[derive(Default)]
struct Found {
    problems: Vec<Problem>,
    omitted: usize,
}

impl Found {
    fn add(&mut self, mut problem: Problem) {
        let end = problem.message.floor_char_boundary(MAX_MESSAGE_BYTES);
        problem.message.truncate(end);
        // Cargo prints an error of a library again for its test target.
        if self.problems.contains(&problem) {
            return;
        }
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(problem);
        } else {
            self.omitted += 1;
        }
    }
}

#[derive(Default)]
pub(super) struct Findings {
    /// By class. Lint findings are with the compile errors, in the order of the output.
    found: [Found; CLASSES],
    failed_units: Vec<String>,
    /// Whether a diagnostic is surely no lint finding, and whether one surely is.
    errors: bool,
    lints: bool,
    compiler_stopped: bool,
    tests_failed: bool,
    /// Classes of the exceptions and panics that ended a program, in order.
    uncaught: Vec<FailureClass>,
}

impl Findings {
    pub(super) fn add(&mut self, class: FailureClass, problem: Problem) {
        self.found[class as usize].add(problem);
    }

    pub(super) fn add_error(&mut self, problem: Problem) {
        // Without a code it looks the same as a lint finding.
        self.errors |= problem.code.is_some();
        self.add(FailureClass::CompileError, problem);
    }

    pub(super) fn add_lint(&mut self, problem: Problem) {
        self.lints = true;
        self.add(FailureClass::CompileError, problem);
    }

    pub(super) fn add_uncaught(&mut self, class: FailureClass, problem: Problem) {
        if !self.uncaught.contains(&class) {
            self.uncaught.push(class);
        }
        self.add(class, problem);
    }

    pub(super) fn add_failed_test(&mut self, name: &str) {
        self.tests_failed = true;
        self.add(FailureClass::TestFailure, Problem::of(name));
    }

    pub(super) fn tests_failed(&mut self) {
        self.tests_failed = true;
    }

    pub(super) fn test_passed_on_retry(&mut self, name: &str) {
        let tests = &mut self.found[FailureClass::TestFailure as usize].problems;
        tests.retain(|test| test.message != name);
        self.tests_failed = !tests.is_empty();
    }

    pub(super) fn compiler_stopped(&mut self) {
        self.compiler_stopped = true;
    }

    pub(super) fn add_failed_unit(&mut self, unit: &str) {
        self.compiler_stopped = true;
        if self.failed_units.len() < MAX_PROBLEMS
            && !self.failed_units.iter().any(|failed| failed == unit)
        {
            self.failed_units.push(unit.to_string());
        }
    }

    pub(super) fn has(&self, class: FailureClass) -> bool {
        !self.found[class as usize].problems.is_empty()
    }

    fn first_of(&self, classes: &[FailureClass]) -> Option<FailureClass> {
        classes.iter().copied().find(|&class| self.has(class))
    }

    fn class(&self, exit_code: Option<i32>) -> FailureClass {
        let exit = exit_code.and_then(environment::exit_class);
        // These make a compiler, a linker and tests fail in turn.
        if let Some(class) = self.first_of(&[
            FailureClass::StaleLockfile,
            FailureClass::OutOfResources,
            FailureClass::ToolchainMismatch,
        ]) {
            return class;
        }
        if self.has(FailureClass::CompileError) {
            return match self.lints && !self.errors {
                true => FailureClass::LintFinding,
                false => FailureClass::CompileError,
            };
        }
        if self.compiler_stopped || self.has(FailureClass::LinkError) {
            return self
                .first_of(&[FailureClass::FileInUse, FailureClass::LinkError])
                .or_else(|| self.first_of(&ENVIRONMENT))
                // A build script may panic over the source; a compiler that crashes does not.
                .or_else(|| {
                    self.first_of(&[FailureClass::Crash])
                        .filter(|class| !self.uncaught.contains(class))
                })
                .unwrap_or(FailureClass::CompileError);
        }
        if self.tests_failed {
            return FailureClass::TestFailure;
        }
        // What ended the program comes before what it printed on the way.
        let is_general =
            |class: &FailureClass| matches!(class, FailureClass::Crash | FailureClass::ScriptError);
        self.uncaught
            .iter()
            .find(|class| !is_general(class))
            .copied()
            .or(exit)
            .or_else(|| self.uncaught.first().copied())
            .or_else(|| self.first_of(&[FailureClass::Crash]))
            .or_else(|| self.first_of(&ENVIRONMENT))
            .or_else(|| self.first_of(&[FailureClass::ScriptError]))
            .unwrap_or(FailureClass::Unknown)
    }

    pub(super) fn into_failure(mut self, exit_code: Option<i32>) -> Failure {
        let class = self.class(exit_code);
        let listed = match class {
            FailureClass::LintFinding => Some(FailureClass::CompileError),
            // The compiler stopped without a diagnostic: what it said, or how a build script ended.
            FailureClass::CompileError => self.first_of(&[
                FailureClass::CompileError,
                FailureClass::Unknown,
                FailureClass::Crash,
            ]),
            class => Some(class),
        };
        let mut found = listed
            .map(|class| std::mem::take(&mut self.found[class as usize]))
            .unwrap_or_default();
        if found.problems.is_empty()
            && let Some(description) = exit_code.and_then(environment::exit_description)
        {
            found.add(Problem::of(description));
        }
        Failure {
            class,
            problems: found.problems,
            failed_units: self.failed_units,
            omitted: found.omitted,
        }
    }
}
