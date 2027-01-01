//! Rust panics and the numbered backtraces of the standard library.

use super::Found;
use super::StackFrame;
use super::StackTrace;
use super::frame;
use super::indentation;
use super::location;
use crate::runtime::source_path;

const HEADER: &str = "stack backtrace:";
const NOTE: &str = "note: run with `RUST_BACKTRACE";
/// How far past a panic its message may run before the backtrace or the note.
const MAX_MESSAGE_LINES: usize = 40;

pub(super) fn read(lines: &[&str], at: usize) -> Option<Found> {
    let line = lines.get(at)?.trim();
    if line.eq_ignore_ascii_case(HEADER) {
        // Error reports print `Error: ...`, their causes and then a backtrace.
        let message = lines[at.saturating_sub(MAX_MESSAGE_LINES)..at].iter().rev();
        let message = message
            .map(|line| line.trim())
            .find(|line| line.starts_with("Error: "))
            .map(str::to_owned);
        let (frames, next) = backtrace(lines, at + 1);
        return Some(Found {
            trace: StackTrace { message, frames },
            next,
        });
    }
    let place = panic_place(line)?;
    let (message, origin, next) = match place.strip_suffix(':').and_then(origin) {
        Some(origin) => {
            let (message, next) = message(lines, at + 1);
            (message, origin, next)
        }
        None => quoted_message(lines, at, place)?,
    };
    let header = lines.get(next).filter(|line| line.trim() == HEADER);
    let (mut frames, next) = if header.is_some() {
        backtrace(lines, next + 1)
    } else {
        (Vec::new(), next)
    };
    // The backtrace names the function, and only the panic itself has the column.
    let place = source_path::key(&origin.path);
    let known = frames.iter_mut().find(|frame| {
        let path = source_path::key(&frame.path);
        frame.line == origin.line && (path == place || path.ends_with(&format!("/{place}")))
    });
    if let Some(known) = known {
        known.column = origin.column;
    } else if frames.is_empty() || !in_standard_library(&origin.path) {
        frames.insert(0, origin);
    }
    Some(Found {
        trace: StackTrace { message, frames },
        next,
    })
}

/// What follows `thread 'name' panicked at `; newer versions put a thread id after the name.
fn panic_place(line: &str) -> Option<&str> {
    let (_, thread) = line.split_once("thread '")?;
    Some(thread.split_once(" panicked at ")?.1)
}

fn origin(place: &str) -> Option<StackFrame> {
    let (path, line, column) = location(place)?;
    frame(None, path, line, Some(column?))
}

/// The lines up to the backtrace or the note, which is where the next line starts. A second
/// panic of a process has neither, and then its message ends at the first blank line.
fn message(lines: &[&str], from: usize) -> (Option<String>, usize) {
    let rest = lines.iter().skip(from).take(MAX_MESSAGE_LINES);
    let ends = |line: &str| line == HEADER || line.starts_with(NOTE);
    let mut end = None;
    for (index, line) in rest.clone().enumerate() {
        if panic_place(line).is_some() {
            break;
        }
        if ends(line.trim()) {
            end = Some(index);
            break;
        }
    }
    let blank = || {
        rest.clone()
            .position(|line| line.trim().is_empty() || panic_place(line).is_some())
    };
    let length = end.or_else(blank).unwrap_or(rest.len());
    let text = lines[from.min(lines.len())..]
        .iter()
        .take(length)
        .map(|line| line.trim_end())
        .collect::<Vec<_>>();
    let text = text.join("\n").trim().to_owned();
    (Some(text).filter(|text| !text.is_empty()), from + length)
}

/// Before Rust 1.73 the message came first: `'message', src/main.rs:1:2`.
fn quoted_message(
    lines: &[&str],
    at: usize,
    place: &str,
) -> Option<(Option<String>, StackFrame, usize)> {
    let mut text = place.to_owned();
    for next in at + 1..=at + MAX_MESSAGE_LINES {
        if let Some((message, place)) = text.rsplit_once(", ")
            && let Some(origin) = origin(place.trim())
        {
            let message = message.strip_prefix('\'').unwrap_or(message);
            let message = message.strip_suffix('\'').unwrap_or(message).to_owned();
            return Some((Some(message), origin, next));
        }
        text.push('\n');
        text.push_str(lines.get(next)?);
    }
    None
}

/// `  12: path::to::function` and then `      at src\a.rs:10:5`, if the location is known.
fn backtrace(lines: &[&str], from: usize) -> (Vec<StackFrame>, usize) {
    let mut frames = Vec::new();
    let mut function = None;
    let mut next = from;
    for line in lines.iter().skip(from) {
        let text = line.trim();
        let numbered = text
            .split_once(':')
            .filter(|(number, _)| number.parse::<u32>().is_ok());
        if text.is_empty() || (numbered.is_none() && indentation(line) == 0) {
            break;
        }
        next += 1;
        if let Some(place) = text.strip_prefix("at ") {
            if let Some((path, line, column)) = location(place)
                && !in_standard_library(path)
            {
                let path = path
                    .strip_prefix(".\\")
                    .or_else(|| path.strip_prefix("./"))
                    .unwrap_or(path);
                frames.extend(frame(function, path, line, column));
            }
        } else {
            // Functions inlined into a frame follow it without a number.
            function = Some(function_name(
                numbered.map_or(text, |(_, name)| name.trim()),
            ));
        }
    }
    (frames, next)
}

/// Without the address of a full backtrace and the hash of a legacy symbol.
fn function_name(text: &str) -> &str {
    let name = match text.split_once(" - ") {
        Some((address, name)) if address.starts_with("0x") => name,
        _ => text,
    };
    match name.rsplit_once("::h") {
        Some((name, hash))
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            name
        }
        _ => name,
    }
}

/// The Rust library, and the C runtime that calls `main` on Windows.
fn in_standard_library(path: &str) -> bool {
    let path = source_path::key(path);
    path.starts_with("/rustc/")
        || ["/lib/rustlib/src/rust/library/", "/vctools/crt/"]
            .iter()
            .any(|inside| path.contains(inside))
}
