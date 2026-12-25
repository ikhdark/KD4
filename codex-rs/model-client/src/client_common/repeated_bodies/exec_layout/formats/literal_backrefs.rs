//! Owns the display that labels repeated paths or identifiers.

// Address complete repeated paths or IDs (including nonadjacent occurrences).
// Keep the first literal spelling and assign its label in place, preserving order.
use std::collections::BTreeMap;
const PATHS: &str = "Paths: ⟦n=full path⟧ defines that exact literal here; ⟦n⟧ repeats it.\n";
const IDS: &str = "IDs: ⟦n=ID⟧ defines that literal here; expand ⟦n⟧ before use.\n";
const MIN_OCCURRENCES: usize = 3;

pub fn project_ids(s: &str) -> Option<String> {
    // A hyphenated UUID contains four dashes. Nested calls also repeat
    // the same 32 hex digits after call_ in each child operation.
    let calls = s.contains("call_");
    if !calls && s.match_indices('-').take(4 * MIN_OCCURRENCES).count() < 4 * MIN_OCCURRENCES {
        return None;
    }
    let ids = s
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_'))
        .filter_map(|word| {
            let id = word.strip_prefix("exec-").unwrap_or(word);
            if id.len() == 36 && uuid::Uuid::try_parse(id).is_ok() {
                return Some(id);
            }
            // Accept both call_<hex> and the nested <cell>-call_<hex> form.
            // Underscores are part of a word, not boundaries inside unrelated names.
            let tail = match word.split_once('-') {
                Some((cell, tail)) if cell.parse::<u64>().is_ok() => tail,
                Some(_) => return None,
                None => word,
            };
            let hex = tail.strip_prefix("call_")?;
            (hex.len() == 32 && uuid::Uuid::try_parse(hex).is_ok()).then_some(hex)
        });
    project(s, IDS, ids)
}

pub fn project_paths(s: &str) -> Option<String> {
    project(s, PATHS, paths(s))
}

fn paths(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric() && !"_-./\\".contains(c))
        .filter(|w| {
            w.len() >= 16
                && w.len() <= 512
                && w.contains(['/', '\\'])
                && w.rsplit(['/', '\\']).next().is_some_and(|file| {
                    file.rsplit_once('.').is_some_and(|(stem, ext)| {
                        !stem.is_empty() && (1..=10).contains(&ext.len())
                    })
                })
        })
}
// Both scanners yield subslices. Keep the actual occurrence even if
// an earlier, longer token contains the same spelling.
fn before<'a>(s: &'a str, literal: &str) -> Option<&'a str> {
    s.get(..literal.as_ptr().addr().checked_sub(s.as_ptr().addr())?)
}

fn project<'a>(
    s: &'a str,
    header: &str,
    literals: impl Iterator<Item = &'a str>,
) -> Option<String> {
    if s.contains(['⟦', '⟧']) {
        return None;
    }
    let mut counts = BTreeMap::new();
    let mut spans = Vec::new();
    for literal in literals {
        *counts.entry(literal).or_insert(0usize) += 1;
        spans.push(literal);
    }
    counts
        .retain(|literal, n| *n >= MIN_OCCURRENCES && literal.len() * (*n - 1) >= *n * 10 + 32);
    if counts.is_empty() || counts.len() > 64 {
        return None;
    }
    let mut out = String::from(header);
    let mut cursor = 0;
    let mut ids = BTreeMap::new();
    for literal in spans {
        if !counts.contains_key(literal) {
            continue;
        }
        let prefix = before(s, literal)?;
        out.push_str(prefix.get(cursor..)?);
        cursor = prefix.len() + literal.len();
        if let Some(id) = ids.get(literal) {
            out.push_str(&format!("⟦{id}⟧"))
        } else {
            let id = ids.len() + 1;
            ids.insert(literal, id);
            out.push_str(&format!("⟦{id}={literal}⟧"))
        }
    }
    out.push_str(s.get(cursor..)?);
    Some(out)
}
pub fn restore(s: &str) -> Option<String> {
    let mut owners = BTreeMap::new();
    let mut rest = s.strip_prefix(PATHS).or_else(|| s.strip_prefix(IDS))?;
    let mut out = String::new();
    while let Some((pre, tail)) = rest.split_once('⟦') {
        let (key, after) = tail.split_once('⟧')?;
        out.push_str(pre);
        if let Some((id, p)) = key.split_once('=') {
            if owners.insert(id, p).is_some() {
                return None;
            }
            out.push_str(p);
        } else {
            out.push_str(owners.get(key)?)
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}
