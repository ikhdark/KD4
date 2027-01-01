//! Field names and types seen in nested results, to explain a misread field when a cell fails.
//!
//! V8 names the property that was read on undefined, not the field that was missing. This
//! reports what the results of the cell really contain. It never changes a value or a result.

use codex_protocol::ToolName;
use serde_json::Map;
use serde_json::Value as JsonValue;

use super::RuntimeState;
use super::module_loader::MAIN_MODULE;
use super::stored_functions::RESOURCE_PREFIX;

const MAX_NODES: usize = 50_000;
const MAX_POSITIONS: usize = 128;
const MAX_FIELDS: usize = 64;
const MAX_DEPTH: usize = 8;
/// Loaded values are only parsed after a failure, and only up to this total.
const MAX_LOADED_BYTES: usize = 8 * 1024 * 1024;

const MAX_LISTED_POSITIONS: usize = 2;
const MAX_LISTED_FIELDS: usize = 16;
const MAX_EXPRESSION_BYTES: usize = 120;

const KINDS: [&str; 6] = ["null", "boolean", "number", "string", "array", "object"];
const NULL_KIND: u8 = 1;

const HINT: &str = "\nHint: ";
const FACTS_HEADING: &str = " Results in this cell: ";

enum Origin {
    Tool(ToolName),
    Loaded(String),
}

/// The objects at one place of one origin, such as `rows[].commits[]`.
struct Position {
    origin: usize,
    path: String,
    objects: usize,
    fields: Vec<Field>,
    /// A field was not recorded, so a missing name proves nothing.
    truncated: bool,
}

struct Field {
    name: String,
    present: usize,
    /// One bit for each of `KINDS`.
    kinds: u8,
    object: Option<usize>,
    items: Option<usize>,
}

#[derive(Default)]
pub(super) struct ResultShapes {
    origins: Vec<(Origin, [Option<usize>; 2])>,
    positions: Vec<Position>,
    nodes: usize,
    /// Some objects were not visited.
    exhausted: bool,
}

fn kind(value: &JsonValue) -> usize {
    match value {
        JsonValue::Null => 0,
        JsonValue::Bool(_) => 1,
        JsonValue::Number(_) => 2,
        JsonValue::String(_) => 3,
        JsonValue::Array(_) => 4,
        JsonValue::Object(_) => 5,
    }
}

impl ResultShapes {
    pub(super) fn observe(&mut self, tool: &ToolName, result: &JsonValue) {
        if !(result.is_object() || result.is_array()) {
            return;
        }
        if self.exhausted {
            return;
        }
        let origin = self.origins.iter()
            .position(|(origin, _)| matches!(origin, Origin::Tool(known) if known == tool));
        let origin = origin.unwrap_or_else(|| {
            self.origins.push((Origin::Tool(tool.clone()), [None; 2]));
            self.origins.len() - 1
        });
        self.root(origin, result);
    }

    fn root(&mut self, origin: usize, value: &JsonValue) {
        let (slot, objects): (usize, Vec<&Map<String, JsonValue>>) = match value {
            JsonValue::Object(fields) => (0, vec![fields]),
            JsonValue::Array(items) => (1, items.iter().filter_map(JsonValue::as_object).collect()),
            _ => return,
        };
        if objects.is_empty() {
            return;
        }
        let at = self.origins[origin].1[slot]
            .or_else(|| self.position(origin, if slot == 0 { String::new() } else { "[]".into() }));
        self.origins[origin].1[slot] = at;
        if let Some(at) = at {
            for fields in objects {
                self.object(at, fields, 0);
            }
        }
    }

    fn position(&mut self, origin: usize, path: String) -> Option<usize> {
        (self.positions.len() < MAX_POSITIONS).then(|| {
            self.positions.push(Position { origin, path, objects: 0, fields: Vec::new(), truncated: false });
            self.positions.len() - 1
        })
    }

    fn object(&mut self, at: usize, fields: &Map<String, JsonValue>, depth: usize) {
        // Count an object only when all its fields can be counted.
        if self.exhausted || self.nodes + fields.len() > MAX_NODES {
            self.exhausted = true;
            return;
        }
        self.nodes += fields.len().max(1);
        self.positions[at].objects += 1;
        for (name, value) in fields {
            let known = self.positions[at].fields.iter().position(|field| field.name == *name);
            let index = match known {
                Some(index) => index,
                None if self.positions[at].fields.len() < MAX_FIELDS => {
                    self.positions[at].fields.push(Field {
                        name: name.clone(), present: 0, kinds: 0, object: None, items: None,
                    });
                    self.positions[at].fields.len() - 1
                }
                None => {
                    self.positions[at].truncated = true;
                    continue;
                }
            };
            let field = &mut self.positions[at].fields[index];
            field.present += 1;
            field.kinds |= 1 << kind(value);
            if depth < MAX_DEPTH {
                self.nested(at, index, value, depth + 1);
            }
        }
    }

    fn nested(&mut self, parent: usize, field: usize, value: &JsonValue, depth: usize) {
        let (items, objects): (bool, Box<dyn Iterator<Item = &Map<String, JsonValue>>>) = match value {
            JsonValue::Object(fields) => (false, Box::new(std::iter::once(fields))),
            JsonValue::Array(rows) => (true, Box::new(rows.iter().filter_map(JsonValue::as_object))),
            _ => return,
        };
        for fields in objects {
            let owner = &self.positions[parent].fields[field];
            let at = match if items { owner.items } else { owner.object } {
                Some(at) => at,
                None => {
                    let Position { origin, path, .. } = &self.positions[parent];
                    let origin = *origin;
                    let separator = if path.is_empty() { "" } else { "." };
                    let suffix = if items { "[]" } else { "" };
                    let path = format!("{path}{separator}{}{suffix}", owner.name);
                    let Some(at) = self.position(origin, path) else { return };
                    let owner = &mut self.positions[parent].fields[field];
                    *(if items { &mut owner.items } else { &mut owner.object }) = Some(at);
                    at
                }
            };
            self.object(at, fields, depth);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Empty {
    Undefined,
    Null,
}

impl Empty {
    fn as_str(self) -> &'static str {
        match self {
            Self::Undefined => "undefined",
            Self::Null => "null",
        }
    }
}

/// What V8 reports: a property read on undefined or null, or a call of something else than a function.
struct Misread<'a> {
    member: &'a str,
    /// None when the receiver exists but lacks the method.
    empty: Option<Empty>,
}

fn misread(message: &str) -> Option<Misread<'_>> {
    let message = message.strip_prefix("TypeError: ")?;
    for empty in [Empty::Undefined, Empty::Null] {
        if let Some(rest) = message.strip_prefix("Cannot read properties of ")
            && let Some(rest) = rest.strip_prefix(empty.as_str())
        {
            let member = rest.strip_prefix(" (reading '")?.strip_suffix("')")?;
            return Some(Misread { member, empty: Some(empty) });
        }
    }
    let (_, member) = message.strip_suffix(" is not a function")?.rsplit_once('.')?;
    Some(Misread { member, empty: None })
}

/// The innermost frame, when it is the cell or a stored function: resource, line and column.
fn innermost_frame(error: &str) -> Option<(&str, usize, usize)> {
    let frame = error.lines().nth(1)?.trim_start().strip_prefix("at ")?;
    let location = match frame.strip_suffix(')') {
        Some(frame) => frame.rsplit_once('(')?.1,
        None => frame.strip_prefix("async ").unwrap_or(frame),
    };
    let mut parts = location.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    Some((parts.next()?, line, column))
}

/// The member expression left of the reported position, split into the field it
/// ends with and the name of the value that field was read from.
struct Receiver<'a> {
    expression: String,
    field: Option<&'a str>,
    parent: Option<&'a str>,
    /// The field was read from a plain variable, whose own origin is unknown.
    from_variable: bool,
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || !byte.is_ascii()
}

fn receiver<'a>(source: &'a str, line: usize, column: usize, member: &str) -> Option<Receiver<'a>> {
    let line = source.split('\n').nth(line.checked_sub(1)?)?;
    // V8 counts UTF-16 units from one.
    let mut units = column.checked_sub(1)?;
    let mut at = 0;
    for character in line.chars() {
        if units == 0 {
            break;
        }
        units = units.checked_sub(character.len_utf16())?;
        at += character.len_utf8();
    }
    let (before, after) = (line.get(..at)?, line.get(at..)?);
    // V8 points at the member, at the dot before it or at the bracket of an index.
    let dotted = after.strip_prefix("?.").or_else(|| after.strip_prefix('.'));
    let text = if after.starts_with(member) {
        before.strip_suffix("?.").or_else(|| before.strip_suffix('.'))?
    } else if after.starts_with('[') {
        before.strip_suffix("?.").unwrap_or(before)
    } else if dotted.is_some_and(|rest| rest.starts_with(member) || rest.starts_with('[')) {
        before
    } else {
        return None;
    };
    let bytes = text.as_bytes();
    let mut start = bytes.len();
    // Names from right to left, each with whether an index or a call follows it.
    let mut names = Vec::<(&str, bool, bool)>::new();
    loop {
        let (mut indexed, mut called) = (false, false);
        while let Some(close @ (b')' | b']')) = start.checked_sub(1).map(|last| bytes[last]) {
            let open = if close == b')' { b'(' } else { b'[' };
            let mut depth = 0usize;
            loop {
                start = start.checked_sub(1)?;
                if bytes[start] == close {
                    depth += 1;
                } else if bytes[start] == open {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            indexed |= close == b']';
            called |= close == b')';
        }
        let end = start;
        while start > 0 && is_identifier_byte(bytes[start - 1]) {
            start -= 1;
        }
        names.push((&text[start..end], indexed, called));
        // `...rows` spreads the value; its dots do not read a member.
        let connector = if text[..start].ends_with("...") {
            break;
        } else if text[..start].ends_with("?.") {
            2
        } else if text[..start].ends_with('.') {
            1
        } else {
            break;
        };
        start -= connector;
    }
    let field = match names.as_slice() {
        [(name, false, false), _, ..] if !name.is_empty() => Some(*name),
        _ => None,
    };
    // `.at(-1)` and the like select an element, so look past them for the array.
    let parent = names.iter().skip(1).find(|(_, _, called)| !called)
        .map(|(name, _, _)| *name)
        .filter(|name| !name.is_empty());
    let from_variable = matches!(names.as_slice(), [_, (_, false, false)]);
    let expression = match (&text[start..], names.first()?) {
        ("", _) => return None,
        (whole, _) if whole.len() <= MAX_EXPRESSION_BYTES => whole.to_owned(),
        (_, ("", ..)) => return None,
        (_, (name, _, true)) => format!("(...).{name}(...)"),
        (_, (name, true, _)) => format!("(...).{name}[...]"),
        (_, (name, ..)) => format!("(...).{name}"),
    };
    Some(Receiver { expression, field, parent, from_variable })
}

fn kinds_text(kinds: u8) -> String {
    KINDS.iter().enumerate()
        .filter(|(bit, _)| kinds & (1 << bit) != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(" or ")
}

fn last_name(path: &str) -> &str {
    path.trim_end_matches("[]").rsplit('.').next().unwrap_or_default()
}

fn place(shapes: &ResultShapes, position: &Position, state: &RuntimeState) -> String {
    let origin = match &shapes.origins[position.origin].0 {
        Origin::Tool(name) => state.enabled_tools.called_name(name),
        Origin::Loaded(key) => format!("load({key:?})"),
    };
    if position.path.is_empty() { origin } else { format!("{origin} {}", position.path) }
}

/// How directly a fact explains the misread. Lower explains more.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Relevance {
    /// The object named in the expression can lack the field, or has another type there.
    Named,
    /// The object named in the expression never has the field.
    Absent,
    /// Other objects with this field. Common names repeat, so these yield to the rest.
    Elsewhere,
}

fn describe(
    shapes: &ResultShapes, state: &RuntimeState, misread: &Misread<'_>, receiver: &Receiver<'_>,
) -> Vec<(Relevance, String)> {
    let Some(field) = receiver.field else { return Vec::new() };
    let mut facts = Vec::new();
    for position in &shapes.positions {
        let named = receiver.parent == Some(last_name(&position.path));
        let Some(known) = position.fields.iter().find(|known| known.name == field) else {
            // The fields beside a wrong name show the right one.
            if named && misread.empty == Some(Empty::Undefined)
                && !position.fields.is_empty() && !position.truncated && !shapes.exhausted
            {
                let mut names = position.fields.iter().take(MAX_LISTED_FIELDS)
                    .map(|known| known.name.as_str()).collect::<Vec<_>>();
                if position.fields.len() > MAX_LISTED_FIELDS {
                    names.push("...");
                }
                facts.push((Relevance::Absent, 0, format!(
                    "{}: no `{field}`; fields {}", place(shapes, position, state), names.join(", ")
                )));
            }
            continue;
        };
        // Only objects that can produce the reported value explain it.
        let explains = match misread.empty {
            Some(Empty::Undefined) => known.present < position.objects,
            Some(Empty::Null) => known.kinds & NULL_KIND != 0,
            None => named || receiver.from_variable,
        };
        if !explains {
            continue;
        }
        let presence = if known.present < position.objects {
            format!(", present on {} of {} objects", known.present, position.objects)
        } else {
            String::new()
        };
        facts.push((
            if named { Relevance::Named } else { Relevance::Elsewhere },
            known.present,
            format!("{}: `{field}` is {}{presence}", place(shapes, position, state), kinds_text(known.kinds)),
        ));
    }
    facts.sort_by_key(|(relevance, present, _)| (*relevance, std::cmp::Reverse(*present)));
    facts.into_iter().map(|(relevance, _, fact)| (relevance, fact)).collect()
}

/// One line for a cell that failed on a misread field. None when there is nothing certain to add.
pub(super) fn explain(state: &RuntimeState, error: &str) -> Option<String> {
    let misread = misread(error.lines().next()?)?;
    let (resource, line, column) = innermost_frame(error)?;
    let stored;
    let source = if resource == MAIN_MODULE {
        state.edit_source.as_deref()?
    } else {
        stored = state.stored_values.get(resource.strip_prefix(RESOURCE_PREFIX)?)?.function_source()?;
        &stored
    };
    let receiver = receiver(source, line, column, misread.member)?;
    let mut facts = describe(&state.result_shapes, state, &misread, &receiver);
    facts.extend(describe(&loaded_shapes(state), state, &misread, &receiver));
    facts.sort_by_key(|(relevance, _)| *relevance);
    if facts.iter().any(|(relevance, _)| *relevance != Relevance::Elsewhere) {
        facts.retain(|(relevance, _)| *relevance != Relevance::Elsewhere);
    }
    facts.truncate(MAX_LISTED_POSITIONS);
    let facts = facts.into_iter().map(|(_, fact)| fact).collect::<Vec<_>>().join("; ");
    let expression = &receiver.expression;
    let cause = match misread.empty {
        Some(empty) => format!("`{expression}` was {}.", empty.as_str()),
        // V8 already names the expression. Only the real type of the field is news.
        None if facts.is_empty() => return None,
        None => format!("`{expression}` has no method `{}`.", misread.member),
    };
    Some(if facts.is_empty() {
        format!("{HINT}{cause}")
    } else {
        format!("{HINT}{cause}{FACTS_HEADING}{facts}.")
    })
}
/// Values this cell loaded from earlier cells. Most misread results were stored first.
fn loaded_shapes(state: &RuntimeState) -> ResultShapes {
    let mut shapes = ResultShapes::default();
    let mut remaining = MAX_LOADED_BYTES;
    let mut keys = state.stored_value_reads.iter().flatten().collect::<Vec<_>>();
    keys.sort_unstable();
    for key in keys {
        let Some(json) = state.stored_values.get(key).and_then(|stored| stored.serialized.as_deref()) else {
            continue;
        };
        let Some(left) = remaining.checked_sub(json.get().len()) else { continue };
        remaining = left;
        if let Ok(value) = serde_json::from_str::<JsonValue>(json.get()) {
            shapes.origins.push((Origin::Loaded(key.clone()), [None; 2]));
            shapes.root(shapes.origins.len() - 1, &value);
        }
    }
    shapes
}
