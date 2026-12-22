//! Reversible displays for successful single-text exec results. Each decoder
//! sees only the packet just made, never arbitrary history as encoded input.

pub(super) fn lossless_json_line(line: &str) -> Option<serde_json::Value> {
    super::super::retain_lossless_json(
        line.trim_end_matches(['\r', '\n']),
        serde_json::from_str(line).ok()?,
    )
}

pub(super) fn numbered_line(s: &str, keep_space: bool) -> Option<(usize, &str, &str)> {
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

pub(super) mod line_ranges {
    // Consecutive source coordinates: keep a literal block and an inclusive range.
    // Do not manufacture intervening lines across gaps or changed separators.
    pub(crate) const MIN_ROWS: usize = 12;
    const MARK: &str = "@@ consecutive lines ";
    const PREFIX: &str = " prefix ";
    const NUMBER: &str = "n+";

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
            let Some((start, sep, body)) = super::numbered_line(&l[prefix.len()..], keep_space)
            else {
                out.push_str(l);
                continue;
            };
            let mut block = vec![body];
            while let Some((n, p, b)) = lines
                .peek()
                .and_then(|l| super::numbered_line(l.strip_prefix(prefix)?, keep_space))
            {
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
            if block.len() >= MIN_ROWS {
                changed = true;
                out.push_str(&format!(
                    "{MARK}{start}..{}{PREFIX}{prefix}{NUMBER}{sep:?}\n",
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
            let (range, rest) = meta.split_once(PREFIX)?;
            let (prefix, quote) = rest.split_once(NUMBER)?;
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

pub(super) fn adjacent_hits<'a>(
    line: &'a str,
    lines: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
    min_path_bytes: usize,
) -> Option<(&'a str, Vec<&'a str>)> {
    fn row(l: &str, min_path_bytes: usize) -> Option<(&str, &str)> {
        let start = if l.as_bytes().get(1) == Some(&b':') {
            2
        } else {
            0
        };
        let index = start + l.get(start..)?.find(':')? + 1;
        let (path, rest) = l.split_at(index);
        let n = rest.split_once(':')?.0;
        (path.len() >= min_path_bytes
            && path.contains(['\\', '/'])
            && !path.contains(['\r', '\n', '\t', '"'])
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some((path, rest))
    }

    let (path, rest) = row(line, min_path_bytes)?;
    let mut hits = vec![rest];
    while let Some((next_path, body)) = lines.peek().and_then(|l| row(l, min_path_bytes)) {
        if next_path != path {
            break;
        }
        hits.push(body);
        lines.next();
    }
    Some((path, hits))
}

pub(super) mod hit_sections {
    // Group adjacent path:line: rows even when the script printed raw stdout
    // rather than a command receipt. No sorting or separator normalization.
    const KEY: &str = "@@ prepend to next ";
    const LINES: &str = " lines: ";
    pub fn project(s: &str) -> Option<String> {
        if s.contains(KEY) {
            return None;
        }
        let mut lines = s.split_inclusive('\n').peekable();
        let mut out = String::new();
        let mut used = false;
        while let Some(line) = lines.next() {
            let Some((p, hits)) = super::adjacent_hits(line, &mut lines, 8) else {
                out.push_str(line);
                continue;
            };
            if hits.len() >= 3 {
                used = true;
                out.push_str(&format!("{KEY}{}{LINES}{p}\n", hits.len()));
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
                let (n, p) = meta.strip_suffix('\n')?.split_once(LINES)?;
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

pub(super) mod literal_backrefs {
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
}

pub(super) mod visible_spans {
    // Share exact complete lines inside a larger mixed result. A direct reference
    // always targets a literal output already visible before this item, never a chain.
    use super::super::Owner;
    use std::collections::HashMap;
    const OPEN: &str = "⟦exact output ";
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
                "{OPEN}{} lines {}..{}{CLOSE}",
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
                out.push_str(&format!("{OPEN}{} output rows {}..{}{REPLACE}{} with {}{CLOSE}",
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
            let (id, detail) = meta.split_once(" output rows ")?;
            let (_, text) = owners.iter().find(|(k, _)| *k == id)?;
            let (range, gutters) = detail.split_once(REPLACE)?;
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
}
