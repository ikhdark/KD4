use std::collections::BTreeMap;
use std::collections::HashSet;

use super::super::metadata::TOOL_SEARCH_RESULT;
use crate::description::identifiers::normalize_code_mode_identifier;
use super::SharedFragments;
use super::is_shared_fragment_candidate;

/// Replaces shapes that occur more than once across `types` with named aliases.
///
/// Returns alias declarations for the caller to emit before its tool contracts.
/// Rank once by recorded usage; check exact lexical sites before substitution.
pub fn hoist_shared_fragments(
    fragments: &[&SharedFragments],
    types: &mut [&mut String],
) -> Vec<String> {
    // Select plausible repetitions from renderer evidence before ever
    // scanning the bundle. Unrecorded shapes can safely stay unhoisted.
    let mut hints: BTreeMap<&str, (Option<&str>, usize)> = BTreeMap::new();
    for fragment in fragments {
        for (hint, rendered) in &fragment.candidates {
            // Repeated numeric bounds can pay for an alias even when short.
            if !is_shared_fragment_candidate(rendered) {
                continue;
            }
            let slot = hints.entry(rendered.as_str()).or_default();
            if slot.0.is_none() {
                slot.0 = hint.as_deref();
            }
            slot.1 += 1;
        }
    }
    let mut candidates = hints
        .into_iter()
        .filter(|(_, (_, count))| *count > 1)
        .map(|(rendered, (hint, count))| (rendered.len().saturating_mul(count - 1), rendered, hint))
        .collect::<Vec<_>>();
    candidates.sort_unstable_by(|(left, left_text, _), (right, right_text, _)| {
        right.cmp(left).then_with(|| left_text.cmp(right_text))
    });
    let mut used: HashSet<String> = HashSet::from([TOOL_SEARCH_RESULT.to_string()]);
    let mut declarations: Vec<(String, String)> = Vec::new();
    const OPTIMIZATION_BYTES: usize = 32 * 1024 * 1024;
    let mut work = OPTIMIZATION_BYTES.max(types.iter().map(|text| text.len()).sum());
    for (_, rendered, hint) in candidates {
        // Charge both counting and replacing. A previous substitution may
        // make a nested candidate unavailable; verify at actual type sites.
        let bytes: usize = types.iter().map(|text| text.len())
            .chain(declarations.iter().map(|(_, body)| body.len())).sum();
        let Some(remaining) = work.checked_sub(bytes.saturating_mul(2)) else {
            break;
        };
        work = remaining;
        let occurrences: usize = types.iter().map(|text| type_fragment_count(text, rendered))
            .chain(declarations.iter().filter(|(_, body)| body != rendered)
                .map(|(_, body)| type_fragment_count(body, rendered))).sum();
        let name = alias_name(hint, declarations.len(), &used);
        let removed = occurrences.saturating_sub(1).saturating_mul(rendered.len());
        let added = (occurrences + 1).saturating_mul(name.len()) + 10;
        if removed <= added {
            continue;
        }
        used.insert(name.clone());
        for text in types.iter_mut() {
            if let Some(replaced) = replace_type_fragment(text, rendered, &name) {
                **text = replaced;
            }
        }
        for (_, body) in &mut declarations {
            if body != rendered && let Some(replaced) = replace_type_fragment(body, rendered, &name) {
                *body = replaced;
            }
        }
        declarations.push((name, rendered.to_owned()));
    }

    declarations
        .into_iter()
        .map(|(name, body)| format!("type {name} = {body};"))
        .collect()
}

// Generated types can contain arbitrary schema descriptions and string literals.
// A repeated shape inside either is data, not a type reference to substitute.
fn type_fragment_count(text: &str, fragment: &str) -> usize {
    let mut count = 0;
    visit_type_fragment_offsets(text, fragment, |_| count += 1);
    count
}

fn type_fragment_offsets(text: &str, fragment: &str) -> Vec<usize> {
    let mut offsets = Vec::new();
    visit_type_fragment_offsets(text, fragment, |offset| offsets.push(offset));
    offsets
}

fn visit_type_fragment_offsets(text: &str, fragment: &str, mut visit: impl FnMut(usize)) {
    let bytes = text.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        let tail = &bytes[offset..];
        if tail.starts_with(b"//") {
            offset += tail
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap_or(tail.len());
        } else if tail.starts_with(b"/*") {
            offset += tail
                .windows(2)
                .position(|pair| pair == b"*/")
                .map_or(tail.len(), |end| end + 2);
        } else if tail.starts_with(fragment.as_bytes())
            && !(fragment.as_bytes().first().is_some_and(|byte| is_identifier_byte(*byte))
                && offset > 0 && is_identifier_byte(bytes[offset - 1]))
            && !(fragment.as_bytes().last().is_some_and(|byte| is_identifier_byte(*byte))
                && bytes.get(offset + fragment.len()).is_some_and(|byte| is_identifier_byte(*byte)))
            // A quoted property name is not a type use, even if the schema also
            // returns that same long string as an enum or constant.
            && !((fragment.starts_with('"') || fragment.bytes().all(is_identifier_byte))
                && {
                    let after = text[offset + fragment.len()..].trim_start();
                    after.starts_with(':') || after.starts_with("?:")
                })
        {
            visit(offset);
            offset += fragment.len();
        } else if matches!(bytes[offset], b'"' | b'\'' | b'`') {
            let quote = bytes[offset];
            offset += 1;
            while offset < bytes.len() {
                if bytes[offset] == b'\\' {
                    offset = (offset + 2).min(bytes.len());
                } else if bytes[offset] == quote {
                    offset += 1;
                    break;
                } else {
                    offset += 1;
                }
            }
        } else {
            offset += 1;
        }
    }
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

fn replace_type_fragment(text: &str, fragment: &str, alias: &str) -> Option<String> {
    let offsets = type_fragment_offsets(text, fragment);
    if offsets.is_empty() {
        return None;
    }
    let mut rendered = String::with_capacity(text.len());
    let mut start = 0;
    for offset in offsets {
        rendered.push_str(&text[start..offset]);
        rendered.push_str(alias);
        start = offset + fragment.len();
    }
    rendered.push_str(&text[start..]);
    Some(rendered)
}

fn alias_name(hint: Option<&str>, index: usize, used: &HashSet<String>) -> String {
    let base = hint
        .map(normalize_code_mode_identifier)
        .filter(|hint| hint.chars().next().is_some_and(char::is_alphabetic))
        .map(|hint| {
            let mut chars = hint.chars();
            let first = chars.next().unwrap_or('T').to_ascii_uppercase();
            format!("CodeMode{first}{}", chars.as_str())
        })
        .unwrap_or_else(|| format!("CodeModeShape{}", index + 1));
    let mut name = base.clone();
    let mut suffix = 2;
    while used.contains(&name) {
        name = format!("{base}{suffix}");
        suffix += 1;
    }
    name
}
