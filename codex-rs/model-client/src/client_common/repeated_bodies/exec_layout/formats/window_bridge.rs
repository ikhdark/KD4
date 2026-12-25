//! Owns the display that shares numbered windows across raw output or escaped output.

// Share numbered windows even when a visible owner or a new window is JSON-escaped.
// A match is exact after stripping only a verified consecutive decimal gutter.
use super::super::Owner;
use std::collections::HashMap;
const OPEN: &str = "⟦renumber ";
const ROWS: &str = " output rows ";
const WITH: &str = " with ";
const REPLACE: &str = " inclusive, replace consecutive [prefix,first,separator] ";
const CLOSE: &str = " (0=none)⟧\n";
#[derive(Clone, Copy)]
struct Line<'a> {
    prefix: &'a str,
    n: usize,
    sep: &'a str,
    body: &'a str,
}
fn row(l: &str, keep_space: bool) -> Line<'_> {
    let prefix = if l.starts_with('#') { "#" } else { "" };
    // A colon-only gutter keeps indentation literal even when the next
    // source line is unindented. The complete packet must round-trip.
    if let Some((n, sep, body)) = super::numbered_line(&l[prefix.len()..], keep_space) {
        return Line { prefix, n, sep, body };
    }
    Line { prefix: "", n: 0, sep: "", body: l }
}
fn seq(a: Line<'_>, b: Line<'_>, offset: usize) -> bool {
    a.prefix == b.prefix && a.sep == b.sep && (a.n == 0 || b.n == a.n + offset)
}
fn window(s: &str, owners: &[Owner<'_>], quoted: bool, keep_space: bool) -> Option<String> {
    if owners.is_empty() || s.contains(OPEN) {
        return None;
    }
    if s.len() < 256 || !s.contains('\n') {
        return None;
    }
    let parse = |line| row(line, keep_space);
    let rows: Vec<_> = s.split_inclusive('\n').map(parse).collect();
    let src: Vec<Vec<_>> = owners
        .iter()
        .map(|(_, t)| t.split_inclusive('\n').map(parse).collect())
        .collect();
    let mut by_body = HashMap::<&str, Vec<(usize, usize)>>::new();
    for (o, lines) in src.iter().enumerate() {
        for (j, l) in lines.iter().enumerate() {
            if l.body.len() >= 8 {
                by_body.entry(l.body).or_default().push((o, j))
            }
        }
    }
    let mut out = String::new();
    let mut changed = false;
    let mut i = 0;
    while i < rows.len() {
        let current = rows[i];
        let mut best = (0, 0, 0, 0);
        if let Some(hits) = by_body.get(current.body) {
            for &(o, j) in hits.iter().rev().take(16) {
                let first = src[o][j];
                if !quoted
                    && !owners[o].0.contains('#')
                    && first.prefix == current.prefix
                    && first.sep == current.sep
                    && first.n == current.n
                {
                    continue;
                }
                let mut n = 0;
                let mut bytes = 0;
                while i + n < rows.len() && j + n < src[o].len() {
                    let a = rows[i + n];
                    let b = src[o][j + n];
                    if a.body != b.body || !seq(current, a, n) || !seq(first, b, n) {
                        break;
                    }
                    bytes += a.body.len();
                    n += 1;
                }
                if bytes > best.0 {
                    best = (bytes, n, o, j)
                }
            }
        }
        let (size, n, o, j) = best;
        if size >= 256 && n >= 3 {
            let first = src[o][j];
            out.push_str(&format!("{OPEN}{}{ROWS}{}..{}{REPLACE}{}{WITH}{}{CLOSE}",
                owners[o].0, j + 1, j + n, serde_json::json!([first.prefix, first.n, first.sep]),
                serde_json::json!([current.prefix, current.n, current.sep])));
            i += n;
            changed = true;
        } else {
            if current.n > 0 {
                out.push_str(current.prefix);
                out.push_str(&current.n.to_string());
                out.push_str(current.sep)
            }
            out.push_str(current.body);
            i += 1
        }
    }
    changed.then_some(out)
}
fn expand(s: &str, owners: &[Owner<'_>]) -> Option<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some((pre, tail)) = rest.split_once(OPEN) {
        out.push_str(pre);
        let (meta, after) = tail.split_once(CLOSE)?;
        let (id, detail) = meta.split_once(ROWS)?;
        let (_, text) = owners.iter().find(|(k, _)| *k == id)?;
        let (range, gutters) = detail.split_once(REPLACE)?;
        let (a, b) = range.split_once("..")?;
        let (old, new) = gutters.split_once(WITH)?;
        let (before, old, from): (String, usize, String) = serde_json::from_str(old).ok()?;
        let (after_prefix, new, to): (String, usize, String) = serde_json::from_str(new).ok()?;
        let rows: Vec<_> = text.split_inclusive('\n').collect();
        for (offset, l) in rows
            .get(a.parse::<usize>().ok()?.checked_sub(1)?..b.parse::<usize>().ok()?)?
            .iter()
            .enumerate()
        {
            let body = if old > 0 {
                l.strip_prefix(&format!("{before}{}{from}", old + offset))?
            } else {
                l
            };
            if new > 0 {
                out.push_str(&format!("{after_prefix}{}{to}", new + offset))
            }
            out.push_str(body);
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

// Index multiline string values, never keys. Include a
// literal JSON pointer and a one-based output line so the owner is identifiable.
fn strings(v: &serde_json::Value, path: &str, out: &mut Vec<(String, String)>) {
    if let Some(t) = v.as_str() {
        if t.len() >= 256 && t.contains('\n') {
            out.push((path.to_owned(), t.to_owned()))
        }
    } else if let Some(a) = v.as_array() {
        for (i, item) in a.iter().enumerate() {
            strings(item, &format!("{path}/{i}"), out)
        }
    } else if let Some(o) = v.as_object() {
        for (key, item) in o {
            if !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
            {
                continue;
            }
            strings(item, &format!("{path}/{key}"), out)
        }
    }
}
fn fields(l: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if l.starts_with(['[', '{'])
        && l.contains("\\n")
        && let Some(v) = super::lossless_json_line(l)
    {
        strings(&v, "", &mut out)
    }
    out
}
fn catalog(owners: &[Owner<'_>]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for &(id, text) in owners {
        if id.contains('#') {
            continue;
        }
        out.push((id.to_owned(), text.to_owned()));
        for (i, l) in text.lines().enumerate() {
            for (path, t) in fields(l) {
                out.push((format!("{id}#line{}:{path}", i + 1), t))
            }
        }
    }
    out
}
const QUOTE: &str = "⟦JSON quote after expansion⟧";
const END: &str = "⟦end quote⟧";
pub fn project(s: &str, owners: &[Owner<'_>]) -> Option<String> {
    // Preserve the usual colon-space interpretation. Retry with literal
    // indentation only if it didn't locate a window.
    packet(s, owners, false).or_else(|| {
        if s.contains(": ") || owners.iter().any(|(_, t)| t.contains(": ")) {
            packet(s, owners, true)
        } else {
            None
        }
    })
}
fn packet(s: &str, owners: &[Owner<'_>], keep_space: bool) -> Option<String> {
    if owners.is_empty() || s.contains(['⟦', '⟧']) {
        return None;
    }
    let catalog = catalog(owners);
    let idx: Vec<Owner> = catalog
        .iter()
        .map(|(k, t)| (k.as_str(), t.as_str()))
        .collect();
    let mut out = String::new();
    let mut changed = false;
    // Bound rebuilding work when one receipt contains many long JSON strings.
    let mut windows = 0usize;
    let mut start = 0;
    let mut cursor = 0;
    for l in s.split_inclusive('\n') {
        let vals = fields(l);
        if !vals.is_empty() {
            if let Some(new) = window(&s[start..cursor], &idx, false, keep_space) {
                out.push_str(&new);
                changed = true
            } else {
                out.push_str(&s[start..cursor])
            }
            let mut rest = l;
            for (_, decoded) in vals {
                windows += 1;
                if windows > 16 {
                    return None;
                }
                if decoded.contains(['⟦', '⟧']) {
                    continue;
                }
                let raw = serde_json::to_string(&decoded).ok()?;
                let (before, after) = rest.split_once(&raw)?;
                out.push_str(before);
                if let Some(new) = window(&decoded, &idx, true, keep_space)
                    && new.len() + QUOTE.len() + END.len() < raw.len()
                {
                    out.push_str(QUOTE);
                    out.push_str(&new);
                    out.push_str(END);
                    changed = true
                } else {
                    out.push_str(&raw)
                }
                rest = after;
            }
            out.push_str(rest);
            start = cursor + l.len();
        }
        cursor += l.len();
    }
    if let Some(new) = window(&s[start..], &idx, false, keep_space) {
        out.push_str(&new);
        changed = true
    } else {
        out.push_str(&s[start..])
    }
    changed.then_some(out)
}
pub fn restore(s: &str, owners: &[Owner<'_>]) -> Option<String> {
    let catalog = catalog(owners);
    let idx: Vec<Owner> = catalog
        .iter()
        .map(|(k, t)| (k.as_str(), t.as_str()))
        .collect();
    let mut rest = s;
    let mut out = String::new();
    while let Some((left, right)) = rest.split_once(QUOTE) {
        let (body, tail) = right.split_once(END)?;
        out.push_str(&expand(left, &idx)?);
        out.push_str(&serde_json::to_string(&expand(body, &idx)?).ok()?);
        rest = tail;
    }
    out.push_str(&expand(rest, &idx)?);
    Some(out)
}
