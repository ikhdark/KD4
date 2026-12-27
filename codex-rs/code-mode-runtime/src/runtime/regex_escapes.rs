//! Read a regex literal written with the doubled escapes of a quoted string:
//! `/fn run\\(/` for `/fn run\(/`.
//!
//! In 10,669 recorded cells (2026-12-23/24) this slip made 70 cells fail to
//! compile, and 90 more display queries compiled but asked for a backslash the
//! source does not contain. This module only offers the single-escape reading.
//! The loader uses it for a module V8 already rejected, and line displays use
//! it only to add matches, so neither can change a valid program.

/// The single-escape reading of one pattern.
pub(super) struct SingleEscapes {
    pattern: Vec<u16>,
    /// Units read from the original, including a closing `/`.
    consumed: usize,
    /// Each distinct escaped unit, in order of first use.
    escaped: Vec<u16>,
}

impl SingleEscapes {
    /// `\\( as \(, \\. as \.`
    fn describe(&self) -> String {
        self.escaped
            .iter()
            .filter_map(|&unit| char::from_u32(u32::from(unit)))
            .map(|ch| format!(r"\\{ch} as \{ch}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A rejected module's source with one literal read in single escapes.
pub(super) struct RepairedLiteral {
    pub(super) source: Vec<u16>,
    pub(super) description: String,
}

/// Rewrites the literal starting at `offset`. Spaces after its flags replace
/// the removed units, so every later line and column keeps its position.
pub(super) fn repair_literal(source: &[u16], offset: usize) -> Option<RepairedLiteral> {
    let body = offset.checked_add(1)?;
    if source.get(offset) != Some(&unit('/')) {
        return None;
    }
    let single = read_single_escapes(source.get(body..)?, /*delimited*/ true)?;
    let end = body + single.consumed;
    let flags = source[end..]
        .iter()
        .take_while(|&&flag| is_ascii(flag, |byte| byte.is_ascii_alphanumeric()))
        .count();
    let mut repaired = Vec::with_capacity(source.len());
    repaired.extend_from_slice(&source[..body]);
    repaired.extend_from_slice(&single.pattern);
    repaired.extend_from_slice(&source[end..end + flags]);
    let removed = single.consumed - single.pattern.len();
    repaired.resize(repaired.len() + removed, unit(' '));
    repaired.extend_from_slice(&source[end + flags..]);
    Some(RepairedLiteral {
        source: repaired,
        description: single.describe(),
    })
}

/// Where the literal starts that a doubled `\\/` closed one unit early, leaving
/// its own closing `/` directly before the token V8 rejected at `error`:
/// `[3,/a|^\\//]` fails at the `]`, not at the literal.
pub(super) fn literal_closed_early(source: &[u16], error: usize) -> Option<usize> {
    let body_end = source
        .get(..error)?
        .strip_suffix(&[unit('\\'), unit('\\'), unit('/'), unit('/')])?;
    if body_end.last() == Some(&unit('\\')) {
        return None;
    }
    let line = body_end
        .iter()
        .rposition(|&unit| matches!(unit, 0x0A | 0x0D | 0x2028 | 0x2029))
        .map_or(0, |at| at + 1);
    (line..body_end.len()).rev().find(|&at| {
        // Only where an expression can start; elsewhere `/` divides or is escaped.
        body_end[at] == unit('/')
            && body_end[line..at]
                .iter()
                .rfind(|&&before| before != unit(' '))
                .is_none_or(|&before| is_ascii(before, |byte| b"(,[=:!&|?{;>".contains(&byte)))
    })
}

/// `undoubledRegex(source)`: the single-escape reading, or undefined when the
/// pattern has none. The caller must still compile it with its own flags.
pub(super) fn undoubled_regex_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(source) = v8::Local::<v8::String>::try_from(args.get(0)) else {
        return;
    };
    let Ok(source) = super::value::bounded_string(scope, source, 128 * 1024) else {
        return;
    };
    let units = source.encode_utf16().collect::<Vec<_>>();
    if let Some(single) = read_single_escapes(&units, /*delimited*/ false)
        && let Some(pattern) =
            v8::String::new_from_two_byte(scope, &single.pattern, v8::NewStringType::Normal)
    {
        retval.set(pattern.into());
    }
}

/// Reads up to an unescaped `/` when `delimited`, otherwise the whole slice.
/// Refuses the pattern if any doubled backslash could mean something else.
fn read_single_escapes(units: &[u16], delimited: bool) -> Option<SingleEscapes> {
    const BACKSLASH: u16 = unit('\\');
    let mut pattern = Vec::with_capacity(units.len());
    let mut escaped = Vec::new();
    let mut in_class = false;
    let mut at = 0;
    loop {
        let Some(&current) = units.get(at) else {
            if delimited {
                return None;
            }
            break;
        };
        // A literal cannot span lines; the scan has left the intended pattern.
        if matches!(current, 0x0A | 0x0D | 0x2028 | 0x2029) {
            return None;
        }
        if current == BACKSLASH {
            let run = units[at..]
                .iter()
                .take_while(|&&next| next == BACKSLASH)
                .count();
            let after = units.get(at + run).copied();
            // Inside a class `\\X` already accepts X, so it needs no reading.
            if run == 2 && !in_class {
                let after = after?;
                if !is_doubled_escape(after, units.get(at + 3).copied()) {
                    return None;
                }
                pattern.extend([BACKSLASH, after]);
                if !escaped.contains(&after) {
                    escaped.push(after);
                }
                at += 3;
                continue;
            }
            // An odd run ends in an ordinary escape, which owns the next unit.
            let end = at + run + run % 2;
            pattern.extend_from_slice(units.get(at..end)?);
            at = end;
            continue;
        }
        pattern.push(current);
        at += 1;
        if current == unit('[') {
            in_class = true;
        } else if current == unit(']') {
            in_class = false;
        } else if delimited && current == unit('/') && !in_class {
            break;
        }
    }
    (!escaped.is_empty()).then_some(SingleEscapes {
        pattern,
        consumed: at,
        escaped,
    })
}

/// Outside a class, a doubled backslash before these units is a string-style
/// escape. Letters that begin a word are not: `core\\src` is a Windows path.
/// `\\b` is the exception, because `\\bname` is the ordinary way to write it.
fn is_doubled_escape(escaped: u16, next: Option<u16>) -> bool {
    is_ascii(escaped, |byte| {
        b"^$.*+?()[]{}|/b".contains(&byte)
            || (b"BdDsSwW".contains(&byte)
                && !next.is_some_and(|next| is_ascii(next, |byte| byte.is_ascii_alphabetic())))
    })
}

const fn unit(ch: char) -> u16 {
    ch as u16
}

fn is_ascii(unit: u16, accept: impl Fn(u8) -> bool) -> bool {
    u8::try_from(unit).is_ok_and(|byte| byte.is_ascii() && accept(byte))
}
