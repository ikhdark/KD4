//! Owns the display that folds consecutive source lines into one range.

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
