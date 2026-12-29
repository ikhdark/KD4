//! Which commands a script starts, by the calls that its text shows.

use super::ScriptLanguage;
use super::ScriptLoads;
use super::bindings::Binding;
use super::bindings::Names;
use super::bindings::is_word;
use super::expression::Text;
use super::expression::Value;
use crate::cmd_lexer;
use crate::launch::is_network_client;
use std::ops::Range;

/// What the module that starts programs, and its functions, are called in a script.
#[derive(Default)]
pub(super) struct Starters {
    names: Vec<Binding>,
    /// Where the script gives them these names.
    places: Vec<Range<usize>>,
    /// Where a member follows the module itself, as in `require('child_process').spawn`.
    members: Vec<usize>,
}

/// What Python's `subprocess` holds beside functions.
const IS_DATA: &[&str] = &[
    "CREATE_NO_WINDOW", "CalledProcessError", "CompletedProcess", "DEVNULL", "PIPE", "STDOUT", "SubprocessError",
    "TimeoutExpired", "list2cmdline",
];

impl Starters {
    pub(super) fn bind(&mut self, names: impl IntoIterator<Item = Binding>, place: Range<usize>) {
        self.names.extend(names);
        self.places.push(place);
    }

    /// The module itself stands before `end`, with a member behind it.
    pub(super) fn add_member(&mut self, end: usize) {
        self.members.push(end);
    }

    pub(super) fn read(&self, text: Text<'_>, names: &Names<'_>, loads: &mut ScriptLoads) {
        for end in &self.members {
            read_member(text, *end, loads);
        }
        let mut calls = self.names.iter()
            .flat_map(|name| names.uses(&name.local, &self.places).map(|at| (at + name.local.len(), name.part.as_deref())))
            .collect::<Vec<_>>();
        calls.sort_unstable();
        calls.dedup();
        for (end, part) in calls {
            match part {
                None => read_member(text, end, loads),
                Some(function) if !IS_DATA.contains(&function) => read_call(text, function, end, loads),
                Some(_) => {}
            }
        }
    }
}

/// The member of the module whose name ends at `end`.
fn read_member(text: Text<'_>, end: usize, loads: &mut ScriptLoads) {
    let Some(rest) = text.code[end..].trim_start().strip_prefix('.').map(str::trim_start) else {
        loads.open = true;
        return;
    };
    let name = &rest[..rest.find(|next| !is_word(next)).unwrap_or(rest.len())];
    if !IS_DATA.contains(&name) {
        read_call(text, name, text.code.len() - rest.len() + name.len(), loads);
    }
}

/// The call of a function whose name ends at `end`.
pub(super) fn read_call(text: Text<'_>, function: &str, end: usize, loads: &mut ScriptLoads) {
    let commands = text.code[end..].trim_start().strip_prefix('(').and_then(|arguments| {
        started_commands(text, function, text.list(text.code.len() - arguments.len()).0)
    });
    // A program that is computed hides what runs.
    loads.open |= commands.as_ref().is_none_or(|commands| commands.iter().any(Option::is_none));
    for command in commands.into_iter().flatten().flatten() {
        loads.connects |= command.first().is_some_and(|program| is_network_client(program));
        if !loads.starts.contains(&command) {
            loads.starts.push(command);
        }
    }
}

/// The commands that a call starts, each of them nothing where its program is computed.
fn started_commands(text: Text<'_>, function: &str, arguments: Vec<Range<usize>>) -> Option<Vec<Option<Vec<String>>>> {
    let first = arguments.first()?.clone();
    let words = match (text.language, function) {
        (ScriptLanguage::JavaScript, "exec" | "execSync") => return line_commands(&text.value(first)),
        (ScriptLanguage::JavaScript, "execFile" | "execFileSync" | "spawn" | "spawnSync" | "fork") => {
            let mut words = vec![text.value(first)];
            // The options can follow the program at once.
            if let Some(second) = arguments.get(1).filter(|second| !text.code[(*second).clone()].trim_start().starts_with('{')) {
                words.extend(text.elements(second.clone()));
            }
            words
        }
        (ScriptLanguage::Python, "Popen" | "call" | "check_call" | "check_output" | "run") => {
            let code = &text.code[first.clone()];
            let named = code.trim_start().strip_prefix("args").and_then(|rest| rest.trim_start().strip_prefix('='));
            text.elements(named.map_or(first.start, |rest| first.end - rest.len())..first.end)
        }
        (ScriptLanguage::Python, "getoutput" | "getstatusoutput" | "popen" | "system") => {
            return line_commands(&text.value(first));
        }
        _ => return None,
    };
    match words.as_slice() {
        // A whole line, for the shell or for Windows itself.
        [line] if function != "fork" => line_commands(line),
        [program, ..] if !program.is_literal() => Some(vec![None]),
        words => {
            let interpreter = (function == "fork").then(|| "node".to_owned());
            Some(vec![Some(interpreter.into_iter().chain(words.iter().map(Value::plain)).collect())])
        }
    }
}

fn line_commands(line: &Value) -> Option<Vec<Option<Vec<String>>>> {
    let commands = cmd_lexer::possible_commands(&line.line())?;
    let commands = commands.into_iter().filter(|command| !command.is_empty()).map(Value::command).collect::<Vec<_>>();
    (!commands.is_empty()).then_some(commands)
}
