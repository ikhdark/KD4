//! Reversible displays for successful single-text exec results. Each decoder
//! sees only the packet just made, never arbitrary history as encoded input.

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

pub(super) mod line_ranges {
    // Consecutive source coordinates: keep a literal block and an inclusive range.
    // Do not manufacture intervening lines across gaps or changed separators.
    const MARK: &str = "@@ consecutive lines ";

    pub(super) fn split(s: &str, keep_space: bool) -> Option<(usize, &str, &str)> {
        let cut = s.find(|c: char| !c.is_ascii_digit())?;
        if cut == 0 || cut > 9 || s.starts_with('0') {
            return None;
        }
        let n = s[..cut].parse().ok()?;
        let tail = &s[cut..];
        // With a bare colon gutter, a following space is source indentation.
        // Retain the original colon-space interpretation as a competing layout.
        if keep_space
            && let Some(body) = tail.strip_prefix(':')
        {
            return Some((n, ":", body));
        }
        let sep = [": ", ":", " ", "\t", "|"]
            .into_iter()
            .find(|p| tail.starts_with(p))?;
        Some((n, sep, &tail[sep.len()..]))
    }
    pub fn project(s: &str, mut offer: impl FnMut(Option<String>)) {
        let mut mixed = false;
        offer(packet(s, false, &mut mixed));
        if mixed {
            offer(packet(s, true, &mut mixed));
        }
    }

    fn packet(s: &str, keep_space: bool, mixed: &mut bool) -> Option<String> {
        if s.contains(MARK) {
            return None;
        }
        let mut lines = s.split_inclusive('\n').peekable();
        let mut out = String::new();
        let mut changed = false;
        while let Some(l) = lines.next() {
            let prefix = if l.starts_with('#') { "#" } else { "" };
            let Some((start, sep, body)) = split(&l[prefix.len()..], keep_space) else {
                out.push_str(l);
                continue;
            };
            let mut block = vec![body];
            while let Some((n, p, b)) = lines.peek().and_then(|l| split(l.strip_prefix(prefix)?, keep_space)) {
                if b.is_empty() || n != start + block.len() {
                    break;
                }
                if p != sep {
                    *mixed |= matches!((sep, p), (":", ": ") | (": ", ":"));
                    break;
                }
                block.push(b);
                lines.next();
            }
            if block.len() >= 12 {
                changed = true;
                out.push_str(&format!(
                    "{MARK}{start}..{}; prefix = {prefix}number + {sep:?}\n",
                    start + block.len() - 1
                ));
                out.extend(block);
            } else {
                for (i, b) in block.iter().enumerate() {
                    out.push_str(&format!("{prefix}{}{sep}{b}", start + i))
                }
            }
        }
        changed.then_some(out)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut lines = s.split_inclusive('\n');
        let mut out = String::new();
        while let Some(l) = lines.next() {
            let Some(meta) = l.strip_prefix(MARK) else {
                out.push_str(l);
                continue;
            };
            let (range, rest) = meta.split_once("; prefix = ")?;
            let (prefix, quote) = rest.split_once("number + ")?;
            if !matches!(prefix, "" | "#") {
                return None;
            }
            let (a, b) = range.split_once("..")?;
            let sep: String = serde_json::from_str(quote).ok()?;
            for n in a.parse::<usize>().ok()?..=b.parse().ok()? {
                out.push_str(&format!("{prefix}{n}{sep}{}", lines.next()?))
            }
        }
        Some(out)
    }
}

pub(super) mod hit_sections {
    // Group adjacent path:line: rows even when the script printed raw stdout
    // rather than a command receipt. No sorting or separator normalization.
    const KEY: &str = "@@ prepend to next ";
    fn row(l: &str) -> Option<(&str, &str)> {
        let start = if l.as_bytes().get(1) == Some(&b':') {
            2
        } else {
            0
        };
        let index = start + l.get(start..)?.find(':')? + 1;
        let (path, rest) = l.split_at(index);
        let n = rest.split_once(':')?.0;
        (path.len() >= 8
            && path.contains(['\\', '/'])
            && !path.contains(['\r', '\n', '\t', '"'])
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some((path, rest))
    }
    pub fn project(s: &str) -> Option<String> {
        if s.contains(KEY) {
            return None;
        }
        let mut lines = s.split_inclusive('\n').peekable();
        let mut out = String::new();
        let mut used = false;
        while let Some(line) = lines.next() {
            let Some((p, rest)) = row(line) else {
                out.push_str(line);
                continue;
            };
            let mut hits = vec![rest];
            while let Some((q, b)) = lines.peek().and_then(|l| row(l)) {
                if q != p {
                    break;
                }
                hits.push(b);
                lines.next();
            }
            if hits.len() >= 3 {
                used = true;
                out.push_str(&format!("{KEY}{} lines: {p}\n", hits.len()));
                out.extend(hits);
            } else {
                for h in hits {
                    out.push_str(p);
                    out.push_str(h)
                }
            }
        }
        used.then_some(out)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut out = String::new();
        let mut it = s.split_inclusive('\n');
        while let Some(line) = it.next() {
            if let Some(meta) = line.strip_prefix(KEY) {
                let (n, p) = meta.strip_suffix('\n')?.split_once(" lines: ")?;
                for _ in 0..n.parse::<usize>().ok()? {
                    out.push_str(p);
                    out.push_str(it.next()?)
                }
            } else {
                out.push_str(line)
            }
        }
        Some(out)
    }
}

pub(super) mod literal_windows {
    // Keep exact JSON syntax outside long string tokens. Use a collision-free
    // literal region for decoded multiline data, never parse that data as JSON.
    const HEAD: &str = "JSON display: replace each ⟦raw⟧…⟦end⟧ by its JSON-quoted string.\n";
    const OPEN: &str = "⟦raw⟧";
    const CLOSE: &str = "⟦end⟧";
    fn field(l: &str) -> Option<String> {
        if !l.starts_with(['[', '{']) || !l.contains("\\n") {
            return None;
        }
        let _: serde_json::Value = serde_json::from_str(l).ok()?;
        let mut copy = 0;
        let mut out = String::new();
        let mut start = None;
        let mut escape = false;
        for (pos, c) in l.char_indices() {
            if escape {
                escape = false;
                continue;
            }
            if c == '\\' && start.is_some() {
                escape = true;
                continue;
            }
            if c != '"' {
                continue;
            }
            let Some(a) = start.take() else {
                start = Some(pos);
                continue;
            };
            let token = &l[a..=pos];
            if token.len() < 256 || token.matches("\\n").count() < 12 {
                continue;
            }
            let decoded: String = serde_json::from_str(token).ok()?;
            if decoded.contains(OPEN)
                || decoded.contains(CLOSE)
                || serde_json::to_string(&decoded).ok()? != token
            {
                continue;
            }
            if decoded.len() + OPEN.len() + CLOSE.len() >= token.len() {
                continue;
            }
            out.push_str(&l[copy..a]);
            out.push_str(OPEN);
            out.push_str(&decoded);
            out.push_str(CLOSE);
            copy = pos + 1;
        }
        if copy == 0 {
            return None;
        }
        out.push_str(&l[copy..]);
        Some(out)
    }
    pub fn project(s: &str) -> Option<String> {
        if s.contains(OPEN) || s.contains(CLOSE) {
            return None;
        }
        let mut out = String::from(HEAD);
        let mut changed = false;
        for l in s.split_inclusive('\n') {
            if let Some(new) = field(l) {
                out.push_str(&new);
                changed = true
            } else {
                out.push_str(l)
            }
        }
        changed.then_some(out)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut rest = s.strip_prefix(HEAD)?;
        let mut out = String::new();
        while let Some((prefix, quoted)) = rest.split_once(OPEN) {
            let (plain, next) = quoted.split_once(CLOSE)?;
            out.push_str(prefix);
            out.push_str(&serde_json::to_string(plain).ok()?);
            rest = next;
        }
        out.push_str(rest);
        Some(out)
    }
}

pub(super) mod directory_stems {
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

pub(super) mod path_backrefs {
    // Address complete repeated filenames (including nonadjacent occurrences).
    // Keep the first literal spelling and assign its label in place, preserving order.
    use std::collections::BTreeMap;
    const HEAD: &str = "Paths: ⟦n=full path⟧ defines that exact literal here; ⟦n⟧ repeats it.\n";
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
    pub fn project(s: &str) -> Option<String> {
        if s.contains(['⟦', '⟧']) {
            return None;
        }
        let mut counts = BTreeMap::new();
        for p in paths(s) {
            *counts.entry(p).or_insert(0usize) += 1
        }
        let mut out = String::from(HEAD);
        let mut rest = s;
        let mut ids = BTreeMap::new();
        for path in paths(s) {
            let (pre, after) = rest.split_once(path)?;
            out.push_str(pre);
            rest = after;
            let n = counts[path];
            if n < 3 || path.len() * (n - 1) < n * 10 + 32 {
                out.push_str(path);
                continue;
            }
            if let Some(id) = ids.get(path) {
                out.push_str(&format!("⟦{id}⟧"))
            } else {
                let id = ids.len() + 1;
                ids.insert(path, id);
                out.push_str(&format!("⟦{id}={path}⟧"))
            }
        }
        if ids.is_empty() || ids.len() > 64 {
            return None;
        }
        out.push_str(rest);
        Some(out)
    }
    pub fn restore(s: &str) -> Option<String> {
        let mut owners = BTreeMap::new();
        let mut rest = s.strip_prefix(HEAD)?;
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
}

pub(super) mod visible_spans {
    // Share exact complete lines inside a larger mixed result. A direct reference
    // always targets a literal output already visible before this item, never a chain.
    use super::super::Owner;
    use std::collections::HashMap;
    const OPEN: &str = "⟦exact output ";
    const CLOSE: &str = "⟧";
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
                "{OPEN}{} lines {}..{} inclusive{CLOSE}\n",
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
            let (meta, after) = tail.split_once(" inclusive⟧\n")?;
            let (id, range) = meta.split_once(" lines ")?;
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
}

pub(super) mod window_bridge {
    // Share numbered windows even when a visible owner or a new window is JSON-escaped.
    // A match is exact after stripping only a verified consecutive decimal gutter.
    use super::super::Owner;
    use std::collections::HashMap;
    const OPEN: &str = "⟦renumber ";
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
        if let Some((n, sep, body)) = super::line_ranges::split(&l[prefix.len()..], keep_space) {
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
                out.push_str(&format!("{OPEN}{} output rows {}..{} inclusive, replace consecutive [prefix,first,separator] {} with {} (0=none)⟧\n",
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
            let (meta, after) = tail.split_once(" (0=none)⟧\n")?;
            let (id, detail) = meta.split_once(" output rows ")?;
            let (_, text) = owners.iter().find(|(k, _)| *k == id)?;
            let (range, gutters) =
                detail.split_once(" inclusive, replace consecutive [prefix,first,separator] ")?;
            let (a, b) = range.split_once("..")?;
            let (old, new) = gutters.split_once(" with ")?;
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
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(l)
            && serde_json::to_string(&v).is_ok_and(|json| json == l.trim_end_matches(['\r', '\n']))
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
}
