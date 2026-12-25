//! Owns the display that refers to complete lines already visible.

// Share exact complete lines inside a larger mixed result. A direct reference
// always targets a literal output already visible before this item, never a chain.
use super::super::Owner;
use std::collections::HashMap;
const OPEN: &str = "⟦exact output ";
const LINES: &str = " lines ";
const CLOSE: &str = " inclusive⟧\n";
pub fn project(s: &str, owners: &[Owner<'_>]) -> Option<String> {
    if owners.is_empty() || s.contains(OPEN) {
        return None;
    }
    let rows: Vec<_> = s.split_inclusive('\n').collect();
    let sources: Vec<Vec<_>> = owners
        .iter()
        .map(|(_, t)| t.split_inclusive('\n').collect())
        .collect();
    let mut index = HashMap::<&str, Vec<(usize, usize)>>::new();
    for (o, v) in sources.iter().enumerate() {
        for (i, &l) in v.iter().enumerate() {
            if l.len() >= 8 {
                index.entry(l).or_default().push((o, i));
            }
        }
    }
    let mut i = 0;
    let mut out = String::new();
    let mut changed = false;
    while i < rows.len() {
        let mut best = (0, 0, 0, 0);
        if let Some(hits) = index.get(rows[i]) {
            for &(o, start) in hits.iter().rev().take(12) {
                let mut len = 0;
                let mut bytes = 0;
                while i + len < rows.len()
                    && sources[o].get(start + len) == Some(&rows[i + len])
                {
                    bytes += rows[i + len].len();
                    len += 1;
                }
                if bytes > best.0 {
                    best = (bytes, len, o, start)
                }
            }
        }
        let (size, n, o, start) = best;
        if size < 256 {
            out.push_str(rows[i]);
            i += 1;
            continue;
        }
        out.push_str(&format!(
            "{OPEN}{}{LINES}{}..{}{CLOSE}",
            owners[o].0,
            start + 1,
            start + n
        ));
        changed = true;
        i += n;
    }
    changed.then_some(out)
}
pub fn restore(s: &str, owners: &[Owner<'_>]) -> Option<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some((pre, tail)) = rest.split_once(OPEN) {
        out.push_str(pre);
        let (meta, after) = tail.split_once(CLOSE)?;
        let (id, range) = meta.split_once(LINES)?;
        let (_, text) = owners.iter().find(|(k, _)| *k == id)?;
        let (a, b) = range.split_once("..")?;
        let rows: Vec<_> = text.split_inclusive('\n').collect();
        out.extend(
            rows.get(a.parse::<usize>().ok()?.checked_sub(1)?..b.parse::<usize>().ok()?)?
                .iter()
                .copied(),
        );
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}
