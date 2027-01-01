//! Splits CMD lines into commands. A caller asks for the plain commands of a line that hides
//! nothing, for those that can be seen in it, or decides itself what its characters mean.
use std::iter::Peekable;
use std::str::Chars;

pub(crate) enum Action {
    Literal,
    Separator,
    Boundary,
    Redirect,
    Skip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Context {
    Plain,
    Quoted,
    Escaped,
}

pub(crate) fn split(
    script: &str,
    classify: impl Fn(char, Context, &mut Peekable<Chars<'_>>) -> Option<Action>,
) -> Option<Vec<Vec<String>>> {
    let mut commands = Vec::new();
    let mut words = Vec::new();
    // Some("") distinguishes an empty quoted argument from no argument.
    let mut word = None::<String>;
    let mut quoted = false;
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            quoted = !quoted;
            word.get_or_insert_with(String::new);
            continue;
        }
        let (ch, context) = match ch {
            _ if quoted => (ch, Context::Quoted),
            '^' => (chars.next()?, Context::Escaped),
            _ => (ch, Context::Plain),
        };
        let action = match ch {
            '&' | '|' | '\r' | '\n' if context == Context::Plain => Action::Boundary,
            ch if context == Context::Plain && ch.is_whitespace() => Action::Separator,
            _ => classify(ch, context, &mut chars)?,
        };
        match action {
            Action::Literal => word.get_or_insert_with(String::new).push(ch),
            Action::Skip => {}
            Action::Boundary | Action::Redirect | Action::Separator => {
                if let Some(value) = word.take()
                    && !(matches!(action, Action::Redirect) && value.bytes().all(|b| b.is_ascii_digit()))
                {
                    words.push(value);
                }
                if matches!(action, Action::Boundary) {
                    if !words.is_empty() {
                        commands.push(std::mem::take(&mut words));
                    }
                    chars.next_if_eq(&ch);
                }
            }
        }
    }
    if quoted {
        return None;
    }
    if let Some(value) = word {
        words.push(value);
    }
    if !words.is_empty() {
        commands.push(words);
    }
    Some(commands)
}

/// The script of `cmd /c`, `/k` or `/r`, which means `/c`: all that follows the switch, joined as
/// Windows joins it. CMD drops the quotes around the whole, unless they only hold the path of a
/// program.
pub fn inline_script(args: &[String]) -> Option<String> {
    let (index, first) =
        args.iter().enumerate().find_map(|(index, arg)| Some((index, after_script_switch(arg)?.trim())))?;
    let words = std::iter::once(first).chain(args[index + 1..].iter().map(String::as_str));
    let script = words.filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ");
    if let Some((body, tail)) = script.strip_prefix('"').and_then(|rest| rest.rsplit_once('"'))
        && (body.contains('"') || tail.is_empty() && !body.to_ascii_lowercase().ends_with(".exe"))
    {
        return Some(format!("{body}{tail}"));
    }
    (!script.is_empty()).then_some(script)
}

/// CMD looks for its switches anywhere in the line, also behind other text or another switch
/// (`/d/c`, `x/c`), and its script can follow without a space (`/cdir`). A slash takes the
/// character after it along, so `//c` is none.
fn after_script_switch(arg: &str) -> Option<&str> {
    let mut rest = arg;
    while let Some((_, tail)) = rest.split_once('/') {
        let mut chars = tail.chars();
        let switch = chars.next()?;
        rest = chars.as_str();
        if matches!(switch.to_ascii_lowercase(), 'c' | 'k' | 'r') {
            return Some(rest);
        }
    }
    None
}

/// The commands of a line whose text shows everything that runs. Expansion, blocks, redirection
/// and CMD's own statements have none.
pub fn plain_commands(script: &str) -> Option<Vec<Vec<String>>> {
    let commands = split(script, |ch, context, _| match (context, ch) {
        (Context::Escaped, '\r' | '\n') => None,
        (Context::Escaped, _) => Some(Action::Literal),
        // Quoting does not stop expansion.
        (_, '%' | '!' | '(' | ')') | (Context::Plain, '<' | '>') => None,
        _ => Some(Action::Literal),
    })?;
    let hides = |program: &String| {
        matches!(program.to_ascii_lowercase().as_str(), "call" | "for" | "if" | "rem" | "set" | "cmd")
            || program.starts_with('@')
    };
    (!commands.iter().any(|argv| argv.first().is_some_and(hides))).then_some(commands)
}

/// The commands that can be seen in a line, also behind a condition or in a block. Neither their
/// arguments nor their environment is proven.
pub fn possible_commands(script: &str) -> Option<Vec<Vec<String>>> {
    let commands = split(script, |ch, context, chars| {
        Some(match (context, ch) {
            (Context::Escaped, '\r' | '\n') => {
                if ch == '\r' {
                    chars.next_if_eq(&'\n');
                }
                Action::Skip
            }
            (Context::Plain, '(' | ')') => Action::Boundary,
            (Context::Plain, '<' | '>') => {
                chars.next_if_eq(&ch);
                skip_redirection_target(chars)?;
                Action::Redirect
            }
            _ => Action::Literal,
        })
    })?;
    Some(commands.into_iter().map(without_condition).collect())
}

/// The command that a CMD `if`, `for` or `call` runs.
fn without_condition(mut argv: Vec<String>) -> Vec<String> {
    if let Some(program) = argv.first_mut() {
        *program = program.trim_start_matches('@').to_owned();
    }
    while let Some(body) = argv
        .split_first()
        .and_then(|(program, args)| conditional_body(program, args))
        .map(<[String]>::to_vec)
    {
        argv = body;
    }
    argv
}

fn skip_redirection_target(chars: &mut Peekable<Chars<'_>>) -> Option<()> {
    while chars.peek().is_some_and(|ch| matches!(*ch, ' ' | '\t')) {
        chars.next();
    }
    // Descriptor duplication, such as `2>&1`, is not a command separator.
    if chars.peek() == Some(&'&') {
        chars.next();
    }
    let mut started = false;
    let mut quoted = false;
    while let Some(&ch) = chars.peek() {
        match ch {
            '"' => quoted = !quoted,
            '^' if !quoted => {
                chars.next();
                chars.next()?;
                started = true;
                continue;
            }
            '&' | '|' | '(' | ')' | '<' | '>' | '\r' | '\n' if !quoted => break,
            ch if ch.is_whitespace() && !quoted => break,
            _ => {}
        }
        chars.next();
        started = true;
    }
    (started && !quoted).then_some(())
}

fn conditional_body<'a>(program: &str, args: &'a [String]) -> Option<&'a [String]> {
    if ["call", "do", "else"].iter().any(|word| program.eq_ignore_ascii_case(word)) {
        return Some(args);
    }
    if !program.eq_ignore_ascii_case("if") { return None; }
    let mut condition = args;
    for optional in ["/i", "not"] {
        if condition.first().is_some_and(|arg| arg.eq_ignore_ascii_case(optional)) {
            condition = &condition[1..];
        }
    }
    let operator = condition.first()?;
    let skip = if operator.contains("==") { 1 }
        else if ["exist", "defined", "errorlevel", "cmdextversion"]
            .iter().any(|value| operator.eq_ignore_ascii_case(value)) { 2 }
        else if condition.get(1).is_some_and(|op|
            ["==", "equ", "neq", "lss", "leq", "gtr", "geq"].iter().any(|v| op.eq_ignore_ascii_case(v))) { 3 }
        else { return None; };
    condition.get(skip..)
}
