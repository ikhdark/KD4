//! Owns the display that decodes long JSON strings into literal regions.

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
