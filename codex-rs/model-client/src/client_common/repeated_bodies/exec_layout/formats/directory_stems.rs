//! Owns the display that shares common directory stems.

// Select common directory stems across different files. Match exact bytes,
// including relative prefixes, drive spelling, and doubled JSON backslashes.
use std::collections::{BTreeMap, BTreeSet};
const KEY: &str = "§";
const HEAD: &str = "Literal directory substitutions (JSON strings; expand §n§): ";
fn part(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_-.:/\\".contains(c)
}
pub fn project(s: &str) -> Option<String> {
    if s.contains(KEY) {
        return None;
    }
    let mut dirs: BTreeMap<&str, (usize, BTreeSet<&str>)> = BTreeMap::new();
    for word in s
        .split(|c| !part(c))
        .filter(|w| (16..=512).contains(&w.len()))
    {
        for (idx, _) in word.match_indices(['/', '\\']) {
            let end = idx + 1;
            if end < 14 || end == word.len() || word[end..].starts_with('\\') {
                continue;
            }
            let (dir, remainder) = word.split_at(end);
            let a = dirs.entry(dir).or_default();
            a.0 += 1;
            a.1.insert(remainder.split([':', '/', '\\']).next()?);
        }
    }
    let mut ranked: Vec<_> = dirs
        .into_iter()
        .filter(|(_, (n, k))| *n >= 4 && k.len() >= 2)
        .map(|(d, (n, _))| ((d.len() - 5) * (n - 1), d))
        .collect();
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let mut body = s.to_owned();
    let mut keys = Vec::new();
    for (_, d) in ranked.into_iter().take(48) {
        let n = body.matches(d).count();
        if n < 4 || (d.len() - 5) * n <= d.len() + 12 {
            continue;
        }
        keys.push(d);
        body = body.replace(d, &format!("§{}§", keys.len()));
        if keys.len() == 9 {
            break;
        }
    }
    if keys.is_empty() {
        return None;
    }
    let table: Vec<_> = keys
        .into_iter()
        .enumerate()
        .map(|(i, d)| (i + 1, d))
        .collect();
    Some(format!(
        "{HEAD}{}\n{body}",
        serde_json::to_string(&table).ok()?
    ))
}
pub fn restore(s: &str) -> Option<String> {
    let (header, body) = s.strip_prefix(HEAD)?.split_once('\n')?;
    let pairs: Vec<(usize, String)> = serde_json::from_str(header).ok()?;
    let mut restored = body.to_owned();
    for (i, d) in pairs {
        restored = restored.replace(&format!("§{i}§"), &d)
    }
    Some(restored)
}
