//! Lexical CMD grouping only. Callers decide which ambiguous constructs to
//! reject and which additional delimiters their particular analysis recognizes.
use std::iter::Peekable;
use std::str::Chars;

pub enum Action {
    Literal,
    Separator,
    Boundary,
    Redirect,
    Skip,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Plain,
    Quoted,
    Escaped,
}

pub fn split(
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

pub fn cmd_switch_inline_script(arg: &str) -> Option<&str> {
    ["/c", "/k"].iter().find_map(|switch| {
        arg.get(..switch.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(switch))
            .then(|| arg[switch.len()..].trim_start())
            .filter(|script| !script.is_empty())
    })
}

pub fn skip_cmd_redirection_target(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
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

/// Only for refusal/possible-build analysis. Conditions and loops never
/// establish a literal invocation or its execution environment.
pub fn conditional_body<'a>(program: &str, args: &'a [String]) -> Option<&'a [String]> {
    if program.eq_ignore_ascii_case("do") || program.eq_ignore_ascii_case("else") {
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
