//! PowerShell errors in both of their views, and the stacks that scripts print themselves.

use super::Found;
use super::StackFrame;
use super::StackTrace;
use super::frame;
use super::location;
use super::position;
use crate::runtime::source_path;

const MAX_MESSAGE_LINES: usize = 10;

pub(super) fn read(lines: &[&str], at: usize) -> Option<Found> {
    concise_view(lines, at)
        .or_else(|| normal_view(lines, at))
        .or_else(|| script_stack(lines, at))
}

/// PowerShell 7: `Name: path:3`, then `Line |`, the source, a marker and the message behind bars.
fn concise_view(lines: &[&str], at: usize) -> Option<Found> {
    if lines.get(at)?.trim_end() != "Line |" {
        return None;
    }
    let (name, place) = lines.get(at.checked_sub(1)?)?.split_once(": ")?;
    let (path, line, _) = location(place.trim())?;
    let mut message = Vec::new();
    let mut next = at + 1;
    for line in lines.iter().skip(next) {
        let (number, text) = line
            .split_once('|')
            .filter(|(number, _)| position(number.trim()).is_some() || number.trim().is_empty())
            .unwrap_or(("end", ""));
        if number == "end" {
            break;
        }
        next += 1;
        let text = text.trim();
        if number.trim().is_empty() && !text.trim_matches('~').is_empty() {
            message.push(text);
        }
    }
    let message = Some(format!("{name}: {}", message.join(" ")));
    Some(Found {
        trace: StackTrace {
            message,
            frames: frame(None, path, line, None).into_iter().collect(),
        },
        next,
    })
}

/// Windows PowerShell: the message, `At path:3 char:5` and the source behind plus signs. Only
/// errors of the parser print the message last.
fn normal_view(lines: &[&str], at: usize) -> Option<Found> {
    let (place, column) = lines
        .get(at)?
        .strip_prefix("At ")?
        .trim_end()
        .rsplit_once(" char:")?;
    let (path, line, _) = location(place).filter(|(path, ..)| source_path::is_absolute(path))?;
    let frames = frame(None, path, line, position(column))
        .into_iter()
        .collect();
    let source = lines
        .iter()
        .skip(at + 1)
        .take_while(|line| line.starts_with('+'))
        .count();
    let next = at + 1 + source;
    let after = lines
        .get(next)
        .filter(|line| !line.is_empty() && !line.starts_with(char::is_whitespace));
    if let Some(message) = after {
        let trace = StackTrace {
            message: Some(message.trim_end().to_owned()),
            frames,
        };
        return Some(Found {
            trace,
            next: next + 1,
        });
    }
    // Lines that the host wrapped keep the space at which it broke them.
    let mut start = at;
    while start > at.saturating_sub(MAX_MESSAGE_LINES)
        && !lines[start - 1].trim().is_empty()
        && (start == at || lines[start - 1].ends_with(' '))
    {
        start -= 1;
    }
    let message =
        Some(lines[start..at].concat().trim().to_owned()).filter(|message| !message.is_empty());
    Some(Found {
        trace: StackTrace { message, frames },
        next,
    })
}

/// `$_.ScriptStackTrace`: `at Name, path: line 3` for each call.
fn script_stack(lines: &[&str], at: usize) -> Option<Found> {
    script_call(lines.get(at)?)?;
    let calls: Vec<_> = lines
        .iter()
        .skip(at)
        .map_while(|line| script_call(line))
        .collect();
    let next = at + calls.len();
    let above = at
        .checked_sub(1)
        .and_then(|above| lines.get(above))
        .map(|line| line.trim());
    let message = above.filter(|line| !line.is_empty()).map(str::to_owned);
    Some(Found {
        trace: StackTrace {
            message,
            frames: calls.into_iter().flatten().collect(),
        },
        next,
    })
}

/// The inner `None` is a call from the prompt or from a string, which has no file.
fn script_call(line: &str) -> Option<Option<StackFrame>> {
    let line = line.trim();
    // `Format-List` and the detailed view put the name of the property first.
    let line = match line.split_once(':') {
        Some((property, value)) if property.trim_end() == "ScriptStackTrace" => value.trim_start(),
        _ => line,
    };
    let (function, place) = line.strip_prefix("at ")?.split_once(", ")?;
    let (path, line) = place.rsplit_once(": line ")?;
    // The block of a pipeline function that was running, as in `Name<Process>`.
    let function = match function.split_once('<') {
        Some((name, _)) if !name.is_empty() => name,
        _ => function,
    };
    Some(frame(Some(function), path, line.parse().ok()?, None))
}
