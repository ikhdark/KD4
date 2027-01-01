//! Reads the names in Rust macro arguments, which the parser leaves as plain tokens.

use tree_sitter::Node;

use super::super::Approximation;
use super::super::builder::Builder;
use super::super::builder::Value;
use super::super::graph::PlaceId;
use super::super::graph::Slot;
use super::super::graph::Use;
use super::super::graph::Write;
use super::super::jumps::Jump;
use super::super::invocation::Invocation;
use super::super::methods;
use super::super::methods::MethodEffect;
use super::super::syntax::Lines;
use super::super::syntax::child_of_kind;
use super::super::syntax::field;
use super::super::syntax::line;
use super::values;

/// Macros that are not functions of a project.
const BUILTIN: &[&str] = &[
    "addr_of", "anyhow", "assert", "assert_eq", "assert_matches", "assert_ne", "bail", "cfg", "concat", "dbg", "debug",
    "debug_assert", "debug_assert_eq", "debug_assert_ne", "ensure", "env", "eprint", "eprintln", "error", "event",
    "format", "format_args", "include_bytes", "include_str", "info", "join", "json", "matches", "panic", "pin", "print",
    "println", "select", "span", "stringify", "todo", "trace", "try_join", "unimplemented", "unreachable", "vec", "warn",
    "write", "writeln",
];

/// Found in the tokens of one macro call.
#[derive(Default)]
struct Tokens {
    /// One value per argument, split at top-level commas.
    arguments: Vec<Value>,
    written: Vec<(u16, PlaceId)>,
    /// Keywords that leave the code around the macro.
    breaks: bool,
    continues: bool,
    returns: bool,
}

pub(super) fn invocation<'s>(b: &mut Builder<'s>, node: Node<'_>) -> Value {
    let Some(path) = field(node, "macro") else { return Value::default() };
    let name = if path.kind() == "scoped_identifier" { field(path, "name").unwrap_or(path) } else { path };
    let list = child_of_kind(node, "token_tree");
    let mut found = Tokens::default();
    if let Some(list) = list {
        found.arguments.push(Value::default());
        scan(b, list, true, &mut found);
    }
    let text = b.text(name);
    if matches!(text, "write" | "writeln")
        && let Some(target) = found.arguments.first().and_then(|value| value.uses.first())
    {
        found.written.push((0, target.place));
    }
    let leaves = [found.breaks, found.continues, found.returns];
    let lines = b.call_lines(name, node, list);
    for value in &mut found.arguments {
        *value = by_line(b, std::mem::take(value), lines);
    }
    let has_names = found.arguments.iter().any(|value| !value.uses.is_empty());
    let result = match text {
        "bail" => {
            let value = joined(found.arguments);
            b.leave_with(value, true);
            Value::default()
        }
        _ => {
            let mut call = Invocation::new(node);
            call.name = Some(name);
            call.argument_list = list;
            call.qualifier = field(path, "path").map(|path| b.text(path).into());
            call.builtin = BUILTIN.contains(&text);
            call.arguments = found.arguments;
            call.writes = found.written.into_iter()
                .map(|(index, place)| Write { slot: Slot::Argument(index), place, explicit: true }).collect();
            let value = call.emit(b);
            if text == "ensure" {
                b.graph.error_exits.push((b.last_node(), line(name)));
            }
            value
        }
    };
    // Formatting macros read exactly the names they mention.
    if has_names && !matches!(text, "format" | "println" | "eprintln" | "print" | "eprint" | "write" | "writeln" | "vec" | "assert" | "assert_eq" | "panic") {
        b.assume(Approximation::MacroArgumentsTakenAsRead);
    }
    if matches!(text, "panic" | "unreachable" | "todo" | "unimplemented") {
        values::diverge(b);
        return Value::default();
    }
    jumps(b, &result, leaves);
    result
}

fn joined(values: Vec<Value>) -> Value {
    let mut all = Value::default();
    for value in values {
        all.join(value);
    }
    all
}

/// Give names on later lines of a long macro call their own steps.
fn by_line(b: &mut Builder<'_>, value: Value, lines: Lines) -> Value {
    if !lines.split || value.uses.iter().all(|read| read.line == lines.start) {
        return value;
    }
    let mut all = Value::default();
    let mut rest = &value.uses[..];
    while let Some(first) = rest.first() {
        let count = rest.iter().take_while(|read| read.line == first.line).count();
        let (same, later) = rest.split_at(count);
        let part = Value { uses: same.to_vec(), ..Value::default() };
        let at = Lines { start: first.line, end: first.line, split: true };
        all.join(if first.line == lines.start { part } else { b.step_value(part, at) });
        rest = later;
    }
    all
}

/// Walk the tokens of `tree`; only the outermost tree separates arguments.
fn scan<'s>(b: &mut Builder<'s>, tree: Node<'_>, outermost: bool, found: &mut Tokens) {
    let mut cursor = tree.walk();
    let tokens: Vec<Node<'_>> = tree.named_children(&mut cursor).collect();
    let mut end = tree.start_byte() + 1;
    let mut lent = false;
    let mut index = 0;
    while let Some(&token) = tokens.get(index) {
        index += 1;
        let gap = between(b, end, token.start_byte());
        end = token.end_byte();
        note_jumps(gap, found);
        if outermost {
            found.arguments.extend(gap.bytes().filter(|&byte| byte == b',').map(|_| Value::default()));
        }
        match token.kind() {
            "token_tree" => {
                let inner = b.nested(token, |b| {
                    scan(b, token, false, found);
                    Value::default()
                });
                // Too deep to walk: the names came back as one value.
                push(found, inner.uses);
            }
            "mutable_specifier" => {
                lent = gap.trim_end().ends_with('&');
                continue;
            }
            "string_literal" | "raw_string_literal" => captures(b, token, found),
            "identifier" | "self" => {
                let next = between(b, end, tokens.get(index).map_or(tree.end_byte(), Node::start_byte));
                let is_path = gap.ends_with("::") || next.starts_with("::") || next.starts_with('!');
                let var = if is_path || gap.ends_with('.') && !gap.ends_with("..") { None } else { b.resolve(b.text(token)) };
                let Some(var) = var else {
                    lent = false;
                    if !gap.ends_with('.') && !next.starts_with('!') {
                        let constant = values::name(b, b.text(token), line(token));
                        if !is_path {
                            push(found, constant.uses);
                        }
                    }
                    continue;
                };
                let mut value = values::variable(b, var, line(token));
                let mut method = None;
                while let Some(&member) = tokens.get(index)
                    && between(b, end, member.start_byte()).trim() == "."
                    && matches!(member.kind(), "identifier" | "integer_literal")
                {
                    let called = tokens.get(index + 1)
                        .is_some_and(|next| next.kind() == "token_tree" && next.start_byte() == member.end_byte());
                    if called {
                        method = Some(b.text(member));
                        break;
                    }
                    value = values::field_of(b, value, b.text(member), line(member));
                    end = member.end_byte();
                    index += 1;
                }
                let follow = between(b, end, tokens.get(index).map_or(tree.end_byte(), Node::start_byte)).trim_start();
                let assigned = follow.starts_with('=') && !follow.starts_with("==") && !follow.starts_with("=>")
                    || ["+=", "-=", "*=", "/=", "|=", "&="].iter().any(|operator| follow.starts_with(operator));
                let writes = lent || assigned || method.is_some_and(|method| methods::rust(method) == MethodEffect::Writes);
                if writes && let Some(place) = value.place {
                    found.written.push((found.arguments.len().saturating_sub(1) as u16, place));
                }
                push(found, value.uses);
            }
            _ => {}
        }
        lent = false;
    }
    note_jumps(between(b, end, tree.end_byte()), found);
    if outermost && found.arguments.last().is_some_and(|value| value.uses.is_empty())
        && between(b, end, tree.end_byte()).contains(',')
    {
        found.arguments.pop();
    }
}

fn note_jumps(gap: &str, found: &mut Tokens) {
    for word in gap.split(|letter: char| !letter.is_alphanumeric() && letter != '_') {
        found.breaks |= word == "break";
        found.continues |= word == "continue";
        found.returns |= word == "return";
    }
}

/// Code inside the macro, as in `select!`, may leave the loop or function around it.
fn jumps(b: &mut Builder<'_>, value: &Value, [breaks, continues, returns]: [bool; 3]) {
    let after = b.current.clone();
    for (written, repeats) in [(breaks, false), (continues, true)] {
        if let Some(target) = b.breakable(None, repeats).filter(|_| written) {
            b.jump(if repeats { Jump::Continue(target) } else { Jump::Break(target) });
            b.current.clone_from(&after);
        }
    }
    if returns {
        b.leave_with(value.clone(), true);
        b.current = after;
    }
}

fn between<'s>(b: &Builder<'s>, start: usize, end: usize) -> &'s str {
    b.source.get(start..end).unwrap_or_default()
}

fn push(found: &mut Tokens, uses: Vec<Use>) {
    if found.arguments.is_empty() {
        found.arguments.push(Value::default());
    }
    if let Some(argument) = found.arguments.last_mut() {
        argument.uses.extend(uses);
    }
}

/// `{name}` and `{name:?}` in a format string read `name`.
fn captures(b: &mut Builder<'_>, literal: Node<'_>, found: &mut Tokens) {
    let text = b.text(literal);
    let bytes = text.as_bytes();
    let mut at = line(literal);
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        index += 1;
        match byte {
            b'\n' => at += 1,
            b'{' if bytes.get(index) == Some(&b'{') => index += 1,
            b'{' => {
                let length = bytes[index..].iter().take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_').count();
                let name = text.get(index..index + length).unwrap_or_default();
                if matches!(bytes.get(index + length), Some(b'}' | b':'))
                    && let Some(var) = b.resolve(name)
                {
                    let value = values::variable(b, var, at);
                    push(found, value.uses);
                }
                // `{value:width$}` also reads the names in front of each `$`.
                let end = bytes[index..].iter().position(|&byte| byte == b'}').map_or(bytes.len(), |end| index + end);
                let options = text.get(index + length..end).unwrap_or_default();
                for part in options.split('$').rev().skip(1) {
                    let start = part.char_indices().rev()
                        .take_while(|&(_, letter)| letter.is_alphanumeric() || letter == '_')
                        .last().map_or(part.len(), |(start, _)| start);
                    if let Some(var) = b.resolve(&part[start..]) {
                        let value = values::variable(b, var, at);
                        push(found, value.uses);
                    }
                }
                index = end;
            }
            _ => {}
        }
    }
}
