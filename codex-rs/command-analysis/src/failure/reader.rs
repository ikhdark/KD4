//! Walks the output of a failed run and gives each line, or block of lines, to what can read it.

use super::FailureClass;
use super::Problem;
use super::environment::message_class;
use super::findings::Findings;
use super::located;
use super::located::Kind;
use super::located::Place;
use super::located::Reported;
use super::test_names;
use super::test_names::Captured;
use super::test_names::TestLine;

mod diagnostic;
mod scripts;

use scripts::Exception;

/// Longer lines are data.
const MAX_LINE_BYTES: usize = 4096;
/// A compiler message in JSON is one line, however long its rendered text is.
const MAX_JSON_BYTES: usize = 128 * 1024;
/// A longer line that names a system error quotes it.
const MAX_STRAY_BYTES: usize = 600;

const EXIT_CODE: &str = "(exit code: ";

pub(super) fn read(output: &str) -> Findings {
    let lines = output.lines().map(readable).collect::<Vec<_>>();
    let mut reader = Reader {
        lines: &lines,
        findings: Findings::default(),
        heading: "",
        place: None,
        exception: None,
        linking: None,
    };
    let mut next = 0;
    while next < lines.len() {
        next = reader.read(next);
    }
    reader.finish()
}

fn readable(line: &str) -> &str {
    if line.len() <= MAX_LINE_BYTES
        || line.len() <= MAX_JSON_BYTES && located::is_json_message(line)
    {
        return line.trim_end();
    }
    // Cargo ends the command line of a compiler that crashed with its exit code.
    line.rfind(EXIT_CODE)
        .map(|start| &line[start..])
        .filter(|end| end.len() < MAX_STRAY_BYTES)
        .unwrap_or_default()
}

struct Reader<'a> {
    lines: &'a [&'a str],
    findings: Findings,
    /// The last line that was not indented.
    heading: &'a str,
    /// Where the next exception comes from: a stack frame or quoted source above it.
    place: Option<Place<'a>>,
    exception: Option<Exception>,
    /// The linker failed; its own errors say why, if it printed any.
    linking: Option<Problem>,
}

impl<'a> Reader<'a> {
    /// Returns the next line to read.
    fn read(&mut self, index: usize) -> usize {
        let line = self.lines[index];
        if line.is_empty() {
            return index + 1;
        }
        let is_heading = !line.starts_with(char::is_whitespace);
        let next = self
            .test_output(index, line)
            .or_else(|| self.script_error(index, line))
            .or_else(|| self.diagnostic(index, line))
            .or_else(|| self.go_package(index, line))
            .unwrap_or_else(|| {
                self.single_line(line, is_heading);
                index + 1
            });
        if is_heading {
            self.heading = line;
        }
        next
    }

    fn finish(mut self) -> Findings {
        self.end_exception();
        if let Some(problem) = self.linking
            && ![
                FailureClass::LinkError,
                FailureClass::FileInUse,
                FailureClass::MissingPath,
            ]
            .into_iter()
            .any(|class| self.findings.has(class))
        {
            self.findings.add(FailureClass::LinkError, problem);
        }
        self.findings
    }

    fn test_output(&mut self, index: usize, line: &str) -> Option<usize> {
        if let Some(section) = test_names::captured_section(line) {
            return Some(self.captured(index + 1, section));
        }
        if line == "failures:" {
            return Some(self.failure_list(index + 1));
        }
        match test_names::test_line(line)? {
            TestLine::Failed(name) => self.findings.add_failed_test(name),
            TestLine::PassedOnRetry(name) => self.findings.test_passed_on_retry(name),
            TestLine::SomeFailed => self.findings.tests_failed(),
        }
        Some(index + 1)
    }

    /// Of what tests print, only an exhausted machine is about the run.
    fn captured(&mut self, mut index: usize, section: Captured) -> usize {
        while let Some(line) = self.lines.get(index)
            && !section.ends_at(line)
        {
            if (line.contains("os error ") || line.contains("Os { code: "))
                && message_class(line) == Some(FailureClass::OutOfResources)
            {
                self.findings
                    .add(FailureClass::OutOfResources, Problem::of(line.trim()));
            }
            index += 1;
        }
        index
    }

    /// libtest lists the names below `failures:`, after their output.
    fn failure_list(&mut self, mut index: usize) -> usize {
        while let Some(line) = self.lines.get(index) {
            match line.strip_prefix("    ") {
                Some(name) if !name.starts_with(' ') => self.findings.add_failed_test(name),
                _ if line.is_empty() => {}
                _ => break,
            }
            index += 1;
        }
        index
    }

    /// `go build` prints the errors of a package below `# package`.
    fn go_package(&mut self, index: usize, line: &str) -> Option<usize> {
        let package = line.strip_prefix("# ")?;
        let errors = self.lines[index + 1..]
            .iter()
            .map_while(|line| {
                let (path, rest) = line.split_once(".go:")?;
                let (number, rest) = rest.split_once(':')?;
                let (column, message) = rest.split_once(": ").unwrap_or(("0", rest));
                column.parse::<u32>().ok()?;
                Some(Problem {
                    path: Some(format!("{path}.go")),
                    line: Some(number.parse().ok()?),
                    ..Problem::of(message.trim())
                })
            })
            .collect::<Vec<_>>();
        if errors.is_empty() {
            return None;
        }
        self.findings.add_failed_unit(package);
        let next = index + 1 + errors.len();
        for error in errors {
            self.findings.add_error(error);
        }
        Some(next)
    }

    fn single_line(&mut self, line: &str, is_heading: bool) {
        if located::is_json_message(line) {
            if let Some(found) = located::json_error(line) {
                self.report(found);
            }
        } else if let Some(found) = located::reported(line) {
            self.report(found);
        } else if let Some(problem) = located::eslint_finding(line, self.heading) {
            self.findings.add_lint(problem);
        } else if let Some(problem) = located::format_finding(line) {
            self.findings.add_lint(problem);
        } else if is_heading && !is_data(line) {
            self.stray(line);
        }
    }

    fn report(&mut self, found: Reported) {
        if let Some(unit) = found.unit {
            self.findings.add_failed_unit(&unit);
        }
        match found.kind {
            Kind::Error => self.findings.add_error(found.problem),
            Kind::Lint => self.findings.add_lint(found.problem),
            Kind::Class(class) => self.findings.add(class, found.problem),
            Kind::Summary => self.findings.compiler_stopped(),
        }
    }

    /// A message that stands alone, as of `rg`, cmd.exe or PowerShell in its short form.
    fn stray(&mut self, line: &str) {
        let cmdlet = line
            .split_once(':')
            .map(|(label, message)| (label.trim_end(), message.trim()))
            .filter(|(label, message)| is_cmdlet(label) && !message.is_empty());
        let class = match cmdlet {
            _ if names_stale_lockfile(line) => FailureClass::StaleLockfile,
            _ if line.ends_with("regex parse error:") => FailureClass::ScriptError,
            Some((label, message)) => scripts::powershell_class(label, message),
            None => match message_class(line) {
                Some(class) => class,
                None => return,
            },
        };
        let message = cmdlet.map_or(line, |(_, message)| message);
        self.findings.add(
            class,
            Problem {
                path: named_path(line).filter(|_| names_path(class)),
                ..Problem::of(message)
            },
        );
    }
}

/// Cargo, uv, pnpm and npm refuse a run that may not update the lock file.
fn names_stale_lockfile(message: &str) -> bool {
    message.contains("lock file") && message.contains("--locked was passed")
        || message.contains("The lockfile at ") && message.contains("needs to be updated")
        || message.contains("ERR_PNPM_OUTDATED_LOCKFILE")
        || message.contains("package-lock.json") && message.contains("are in sync")
}

/// `Get-Item`, not a path or a sentence.
fn is_cmdlet(label: &str) -> bool {
    label.split_once('-').is_some_and(|(verb, noun)| {
        [verb, noun].into_iter().all(|part| {
            part.starts_with(|first: char| first.is_ascii_uppercase())
                && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
    })
}

/// Whether a failure of this class is about one file.
fn names_path(class: FailureClass) -> bool {
    matches!(
        class,
        FailureClass::MissingPath
            | FailureClass::AccessDenied
            | FailureClass::FileInUse
            | FailureClass::OutOfResources
    )
}

/// The path of `rg: path: reason`, or the first quoted one.
fn named_path(message: &str) -> Option<String> {
    message
        .strip_prefix("rg: ")
        .and_then(|rest| rest.split_once(": "))
        .map(|(path, _)| path)
        .or_else(|| located::quoted_path(message))
        .map(str::to_string)
}

/// Source, search results, tables and logs quote errors that are not of this run.
fn is_data(line: &str) -> bool {
    line.len() > MAX_STRAY_BYTES
        || line.starts_with(|first: char| {
            first.is_ascii_digit() || "+-*/#\"{[(<>|$@;=`.".contains(first)
        })
        || line.starts_with("warning")
        || line.ends_with([';', '{', '}'])
        || line.contains("(\"")
        || line.contains("=> ")
        || is_search_hit(line)
}

/// `path:12:text`
fn is_search_hit(line: &str) -> bool {
    line.split_once(' ')
        .map_or(line, |(start, _)| start)
        .split(':')
        .skip(1)
        .any(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}
