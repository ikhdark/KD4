//! Owns the display that groups adjacent search hits by path.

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
