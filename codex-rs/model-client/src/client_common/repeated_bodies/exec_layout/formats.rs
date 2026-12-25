//! Reversible displays for successful single-text exec results. Each decoder
//! sees only the packet just made, never arbitrary history as encoded input.

pub(super) mod directory_stems;
pub(super) mod hit_sections;
pub(super) mod line_ranges;
pub(super) mod literal_backrefs;
pub(super) mod literal_windows;
pub(super) mod visible_spans;
pub(super) mod window_bridge;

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
