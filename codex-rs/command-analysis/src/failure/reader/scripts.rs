//! Reads how a program or script ended: panics, the exceptions of Python, Node and .NET with their
//! stack frames, and the error blocks of PowerShell.

use super::Reader;
use crate::failure::FailureClass;
use crate::failure::Problem;
use crate::failure::environment::message_class;
use crate::failure::located::Place;
use crate::failure::located::path_and_line;

/// PowerShell puts this line between the kind of an error and its position and message.
const POWERSHELL_HEADER: &str = "Line |";
const WEB_CMDLETS: [&str; 2] = ["Invoke-WebRequest", "Invoke-RestMethod"];
/// Node quotes one line of source, or a few, above the mark of a syntax error.
const QUOTED_LINES: usize = 4;
/// The lines of a panic message that can name its cause.
const PANIC_LINES: usize = 12;

/// An exception that was printed. A stack trace shows that it ended the program.
pub(super) struct Exception {
    problem: Problem,
    has_stack: bool,
    class: Option<FailureClass>,
}

impl<'a> Reader<'a> {
    pub(super) fn script_error(&mut self, index: usize, line: &'a str) -> Option<usize> {
        if line.trim_start().starts_with("thread '") {
            return self.panic(index, line.trim_start());
        }
        if line.trim() == POWERSHELL_HEADER {
            return Some(self.powershell(index));
        }
        if line.starts_with(char::is_whitespace) {
            return self.below_exception(line).then_some(index + 1);
        }
        // The kind and the position of an error that is read with the next line.
        if self
            .lines
            .get(index + 1)
            .is_some_and(|next| next.trim() == POWERSHELL_HEADER)
        {
            return Some(index + 1);
        }
        if line.starts_with("Node.js v") {
            self.end_exception();
            return Some(index + 1);
        }
        if let Some(next) = self.quoted_source(index, line) {
            return Some(next);
        }
        let problem = exception(line, self.place.is_some())?;
        self.end_exception();
        let quoted = self.place.take();
        // Node quotes its own code above an error that it raises for a script.
        let place = quoted.filter(|(path, _)| !path.starts_with("node:"));
        self.exception = Some(Exception {
            class: message_class(line),
            has_stack: quoted.is_some() || line.starts_with(UNHANDLED),
            problem: Problem {
                path: place.map(|(path, _)| path.to_string()),
                line: place.map(|(_, line)| line),
                ..problem
            },
        });
        Some(index + 1)
    }

    /// Stack frames, and the cause or the code that Node prints with them.
    fn below_exception(&mut self, line: &'a str) -> bool {
        let trimmed = line.trim_start();
        if let Some(frame) = trimmed.strip_prefix("File \"") {
            // Python prints the innermost frame last.
            self.end_exception();
            if let Some((path, rest)) = frame.split_once("\", line ")
                && !path.starts_with("<frozen ")
            {
                let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
                self.place = rest[..digits].parse().ok().map(|line| (path, line));
            }
            return true;
        }
        let Some(exception) = &mut self.exception else {
            return false;
        };
        if let Some(frame) = trimmed.strip_prefix("at ") {
            exception.has_stack = true;
            if exception.problem.path.is_none()
                && let Some((path, line)) = frame_place(frame)
            {
                exception.problem.path = Some(path.to_string());
                exception.problem.line = Some(line);
            }
            return true;
        }
        if exception.class.is_none()
            && ["[cause]: ", "code: '"]
                .iter()
                .any(|label| trimmed.starts_with(label))
        {
            exception.class = message_class(trimmed);
            return true;
        }
        false
    }

    pub(super) fn end_exception(&mut self) {
        let Some(exception) = self.exception.take() else {
            return;
        };
        let Exception { problem, class, .. } = exception;
        // `Error: reason` is also how many programs refuse a request.
        let is_refusal = problem.code.is_none();
        match class {
            Some(class) if exception.has_stack => self.findings.add_uncaught(class, problem),
            Some(class) => self.findings.add(class, problem),
            None if exception.has_stack => self
                .findings
                .add_uncaught(FailureClass::ScriptError, problem),
            None if is_refusal => self.findings.add(FailureClass::Unknown, problem),
            None => self.findings.add(FailureClass::ScriptError, problem),
        }
    }

    /// Node starts with `path:line`, the source and a line of `^`.
    fn quoted_source(&mut self, index: usize, line: &'a str) -> Option<usize> {
        let (path, number) = line.rsplit_once(':')?;
        let number = number.parse().ok()?;
        let is_mark =
            |line: &&str| !line.is_empty() && line.trim_start().bytes().all(|b| b == b'^');
        let mark = self.lines[index + 1..]
            .iter()
            .take(QUOTED_LINES)
            .position(is_mark)?;
        self.end_exception();
        self.place = Some((path, number));
        Some(index + 1 + mark + 1)
    }

    fn panic(&mut self, index: usize, line: &str) -> Option<usize> {
        let (thread, rest) = line.strip_prefix("thread '")?.split_once('\'')?;
        if rest.ends_with("has overflowed its stack") {
            self.findings.add_uncaught(
                FailureClass::Crash,
                Problem::of(format!("thread '{thread}' has overflowed its stack")),
            );
            return Some(index + 1);
        }
        let (_, rest) = rest.split_once("panicked at ")?;
        let mut next = index + 1;
        let (place, message) = match rest.strip_prefix('\'').and_then(|r| r.rsplit_once("', ")) {
            // Before Rust 1.73 the message was on the same line.
            Some((message, place)) => (place, message.to_string()),
            None => {
                next += usize::from(self.lines.get(next).is_some_and(|line| line.is_empty()));
                let message = self.lines[next..]
                    .iter()
                    .map(|line| line.trim_start())
                    .take(PANIC_LINES)
                    .take_while(|line| {
                        !["note: ", "stack backtrace:"]
                            .iter()
                            .any(|end| line.starts_with(end))
                            && !line.is_empty()
                    })
                    .collect::<Vec<_>>();
                next += message.len();
                (rest, message.join("\n"))
            }
        };
        let place = path_and_line(place);
        let class = message_class(&message).unwrap_or(FailureClass::Crash);
        let problem = Problem {
            path: place.map(|(path, _)| path.to_string()),
            line: place.map(|(_, line)| line),
            ..Problem::of(message)
        };
        if thread == "rustc" {
            // The compiler crashed, not a program of the project.
            self.findings.add(class, problem);
        } else {
            self.findings.add_uncaught(class, problem);
        }
        Some(next)
    }

    /// The position and the source, a line of `~`, then the message.
    fn powershell(&mut self, index: usize) -> usize {
        let above = index.checked_sub(1).map_or("", |above| self.lines[above]);
        let (label, place) = above.split_once(':').unwrap_or((above, ""));
        let (label, place) = (label.trim(), path_and_line(place.trim()));
        let mut number = None;
        let mut message = None::<String>;
        let mut next = index + 1;
        while let Some((before, text)) = self.lines.get(next).and_then(|line| line.split_once('|'))
            && before.bytes().all(|b| b == b' ' || b.is_ascii_digit())
        {
            next += 1;
            let text = text.trim();
            if let Some(message) = &mut message {
                if !message.is_empty() {
                    message.push(' ');
                }
                message.push_str(text);
            } else if !text.is_empty() && text.bytes().all(|b| b == b'~') {
                message = Some(String::new());
            } else {
                number = number.or_else(|| before.trim().parse().ok());
            }
        }
        if let Some(message) = message.filter(|message| !message.is_empty()) {
            let is_kind = label.ends_with("Exception") || label.ends_with("Error");
            self.findings.add(
                powershell_class(label, &message),
                Problem {
                    code: is_kind.then(|| label.to_string()),
                    path: place.map(|(path, _)| path.to_string()),
                    line: place.map(|(_, line)| line).or(number),
                    ..Problem::of(message)
                },
            );
        }
        next
    }
}

pub(super) fn powershell_class(label: &str, message: &str) -> FailureClass {
    message_class(message).unwrap_or(if WEB_CMDLETS.contains(&label) {
        FailureClass::Network
    } else {
        FailureClass::ScriptError
    })
}

/// .NET prints the exception that ended a program on the same line.
const UNHANDLED: &str = "Unhandled exception. ";

/// `TypeError: message`, `Error [CODE]: message` and `package.Exception: message`.
fn exception(line: &str, has_frame: bool) -> Option<Problem> {
    let line = line.strip_prefix(UNHANDLED).unwrap_or(line);
    let line = line.strip_prefix("Uncaught ").unwrap_or(line);
    let (mut head, mut message) = line
        .split_once(": ")
        .unwrap_or((line.trim_end_matches(':'), ""));
    // Playwright puts the call first: `locator.click: Error: message`.
    if head.contains('.')
        && is_name(head)
        && let Some((inner, rest)) = message.split_once(": ")
        && is_exception_name(inner)
    {
        (head, message) = (inner, rest);
    }
    let (name, code) = match head.split_once(" [") {
        Some((name, code)) => (name, Some(code.strip_suffix(']')?)),
        None => (head, None),
    };
    // Below a stack frame any name is one, with or without a message.
    let is_exception = if has_frame {
        is_name(name)
    } else {
        is_exception_name(name) && !message.is_empty()
    };
    is_exception.then(|| Problem {
        code: code
            .or((name != "Error").then_some(name))
            .map(str::to_string),
        ..Problem::of(if message.is_empty() { name } else { message })
    })
}

fn is_name(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
}

fn is_exception_name(text: &str) -> bool {
    ["Error", "Exception", "KeyboardInterrupt", "SystemExit"]
        .iter()
        .any(|end| text.ends_with(end))
        && is_name(text)
}

/// `name (path:3:5)` or `path:3:5`, but not the code of Node itself.
fn frame_place(frame: &str) -> Option<Place<'_>> {
    let place = match frame.rsplit_once('(') {
        Some((_, place)) => place.trim_end_matches(')'),
        None => frame.strip_prefix("async ").unwrap_or(frame),
    };
    path_and_line(place.trim_end_matches(" {"))
        .filter(|(path, _)| !path.starts_with("node:") && !path.starts_with('<'))
}
