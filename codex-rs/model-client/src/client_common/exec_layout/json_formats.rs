//! Reversible JSON displays for numbered blocks and search hits.

fn json_blocks(
    s: &str,
    heading: &str,
    gather: fn(&serde_json::Value, &mut Vec<(String, String)>),
) -> Option<String> {
    let mut out = String::from(heading);
    let mut changed = false;
    for line in s.split_inclusive('\n') {
        let mut rest = line;
        if line.starts_with(['[', '{'])
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(line)
            && serde_json::to_string(&v).is_ok_and(|json| json == line.trim_end_matches(['\r', '\n']))
        {
            let mut parts = Vec::new();
            gather(&v, &mut parts);
            for (raw, new) in parts {
                let (before, after) = rest.split_once(&raw)?;
                out.push_str(before);
                out.push_str(&new);
                rest = after;
                changed = true;
            }
        }
        out.push_str(rest);
    }
    changed.then_some(out)
}

pub(super) mod numbered_json {
    // Consolidate numbered text, lists and pair arrays behind one typed block.
    // The row address is literal for sparse blocks and implicit only for a dense run.
    use serde_json::{Value, json};
    const HEAD: &str = "JSON blocks ⟦[type,first,separator]⟧…⟦/⟧: lines in order. first=n means consecutive from n; null means explicit n|. Rebuild pairs, string list, or LF-joined text.\n";
    const END: &str = "⟦/⟧";
    fn parse(l: &str) -> Option<(u64, &str, &str)> {
        let cut = l.find(|c: char| !c.is_ascii_digit())?;
        if !(1..=9).contains(&cut) || l.starts_with('0') {
            return None;
        }
        let rest = &l[cut..];
        let sep = [":", " ", "|", "\t"]
            .into_iter()
            .find(|p| rest.starts_with(p))?;
        Some((l[..cut].parse().ok()?, sep, &rest[sep.len()..]))
    }
    fn block(v: &Value) -> Option<String> {
        let mut rows = Vec::new();
        let mut sep = "";
        let kind = if let Some(text) = v.as_str() {
            if text.len() < 256 || !text.contains('\n') {
                return None;
            }
            for l in text.split('\n') {
                let (n, p, b) = parse(l)?;
                if !sep.is_empty() && sep != p {
                    return None;
                }
                sep = p;
                rows.push((n, b));
            }
            "text"
        } else {
            let a = v.as_array()?;
            if a.len() < 6 {
                return None;
            }
            if a[0].is_string() {
                for item in a {
                    let (n, p, b) = parse(item.as_str()?)?;
                    if !sep.is_empty() && sep != p {
                        return None;
                    }
                    sep = p;
                    rows.push((n, b));
                }
                "list"
            } else {
                for item in a {
                    let pair = item.as_array()?;
                    if pair.len() != 2 {
                        return None;
                    }
                    rows.push((pair[0].as_u64()?, pair[1].as_str()?));
                }
                "pairs"
            }
        };
        if rows.len() < 6
            || rows
                .iter()
                .any(|(n, b)| *n > 9_007_199_254_740_991 || b.contains(['⟦', '⟧', '\n']))
        {
            return None;
        }
        let dense = rows.windows(2).all(|p| p[1].0 == p[0].0 + 1);
        let start = dense.then_some(rows[0].0);
        let mut display = format!("⟦{}⟧\n", json!([kind, start, sep]));
        for (n, body) in rows {
            if !dense {
                display.push_str(&format!("{n}|"))
            }
            display.push_str(body);
            display.push('\n');
        }
        display.push_str(END);
        Some(display)
    }
    fn gather(v: &Value, parts: &mut Vec<(String, String)>) {
        if let Some(b) = block(v) {
            let src = v.to_string();
            if b.len() < src.len() {
                parts.push((src, b));
                return;
            }
        }
        if let Some(rows) = v.as_array() {
            for row in rows {
                gather(row, parts)
            }
        }
        if let Some(obj) = v.as_object() {
            for val in obj.values() {
                gather(val, parts)
            }
        }
    }
    pub fn project(s: &str) -> Option<String> {
        if s.contains(['⟦', '⟧']) {
            return None;
        }
        super::json_blocks(s, HEAD, gather)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut rest = s.strip_prefix(HEAD)?;
        let mut out = String::new();
        while let Some((pre, tail)) = rest.split_once('⟦') {
            out.push_str(pre);
            let (header, body) = tail.split_once("⟧\n")?;
            let (kind, start, sep): (String, Option<u64>, String) =
                serde_json::from_str(header).ok()?;
            let (pairs, after) = body.split_once(END)?;
            let mut rows = Vec::new();
            let mut lines = Vec::new();
            for (idx, line) in pairs.strip_suffix('\n')?.split('\n').enumerate() {
                let (n, body) = if let Some(n) = start {
                    (n + idx as u64, line)
                } else {
                    let (n, b) = line.split_once('|')?;
                    (n.parse::<u64>().ok()?, b)
                };
                if kind == "pairs" {
                    rows.push((n, body))
                } else {
                    lines.push(format!("{n}{sep}{body}"))
                }
            }
            let raw = match kind.as_str() {
                "pairs" => serde_json::to_string(&rows),
                "list" => serde_json::to_string(&lines),
                "text" => serde_json::to_string(&lines.join("\n")),
                _ => return None,
            }
            .ok()?;
            out.push_str(&raw);
            rest = after;
        }
        out.push_str(rest);
        Some(out)
    }
}

pub(super) mod json_hits {
    // Group adjacent search hits inside JSON strings.
    // Keep paths, sparse coordinates and terminators.
    use serde_json::Value;
    const HEAD: &str = "JSON display: ⟦hits⟧…⟦/⟧ is one LF-joined string. @file N: P means prefix the next N records with P. Final LF only when last row is empty.\n";
    const START: &str = "⟦hits⟧\n";
    const END: &str = "\n⟦/⟧";
    const FILE: &str = "@file ";
    fn path(l: &str) -> Option<(&str, &str)> {
        let i = if l.as_bytes().get(1) == Some(&b':') {
            2
        } else {
            0
        };
        let end = i + l.get(i..)?.find(':')? + 1;
        let (p, r) = l.split_at(end);
        let (n, _) = r.split_once(':')?;
        (p.len() >= 6
            && !p.contains(['\r', '\t', '"'])
            && p.contains(['\\', '/'])
            && !n.is_empty()
            && n.bytes().all(|c| c.is_ascii_digit()))
        .then_some((p, r))
    }
    fn stream(s: &str) -> Option<String> {
        if s.len() < 256 || !s.contains('\n') || s.contains(['⟦', '⟧']) || s.contains(FILE) {
            return None;
        }
        let mut lines = s.split('\n').peekable();
        let mut body = Vec::new();
        let mut compressed = false;
        while let Some(l) = lines.next() {
            let Some((p, v)) = path(l) else {
                body.push(l.to_owned());
                continue;
            };
            let mut hits = vec![v];
            while let Some((q, w)) = lines.peek().and_then(|l| path(l)) {
                if p != q {
                    break;
                }
                hits.push(w);
                lines.next();
            }
            if hits.len() >= 2 {
                compressed = true;
                body.push(format!("{FILE}{}: {p}", hits.len()));
                body.extend(hits.into_iter().map(String::from));
            } else {
                body.push(l.to_owned())
            }
        }
        compressed.then(|| format!("{START}{}{END}", body.join("\n")))
    }
    fn gather(v: &Value, parts: &mut Vec<(String, String)>) {
        if let Some(s) = v.as_str()
            && let Some(b) = stream(s)
        {
            parts.push((v.to_string(), b))
        }
        if let Some(rows) = v.as_array() {
            for row in rows {
                gather(row, parts)
            }
        }
        if let Some(obj) = v.as_object() {
            for val in obj.values() {
                gather(val, parts)
            }
        }
    }
    pub fn project(s: &str) -> Option<String> {
        if s.contains(['⟦', '⟧']) {
            return None;
        }
        super::json_blocks(s, HEAD, gather)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut rest = s.strip_prefix(HEAD)?;
        let mut out = String::new();
        while let Some((pre, tail)) = rest.split_once(START) {
            out.push_str(pre);
            let (body, after) = tail.split_once(END)?;
            let mut rows = Vec::new();
            let mut lines = body.split('\n');
            while let Some(l) = lines.next() {
                if let Some(meta) = l.strip_prefix(FILE) {
                    let (n, p) = meta.split_once(": ")?;
                    for _ in 0..n.parse::<usize>().ok()? {
                        rows.push(format!("{p}{}", lines.next()?))
                    }
                } else {
                    rows.push(l.to_owned())
                }
            }
            out.push_str(&serde_json::to_string(&rows.join("\n")).ok()?);
            rest = after;
        }
        out.push_str(rest);
        Some(out)
    }
}
