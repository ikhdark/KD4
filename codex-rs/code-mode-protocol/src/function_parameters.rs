//! The parameter list of a JavaScript function, for listings of stored functions.

/// A longer list is not worth its place in a listing.
const MAX_HEAD_BYTES: usize = 120;

/// Returns `(code, args = [])` for source that starts with an arrow function or a
/// function expression. The source may continue past the function. None for any other text.
pub fn function_parameters(source: &str) -> Option<String> {
    let source = source.trim_start();
    let declared = source.strip_prefix("async").map_or(source, str::trim_start);
    let keyword = declared.starts_with("function");
    let bytes = &source.as_bytes()[..source.len().min(MAX_HEAD_BYTES)];
    let mut depth = 0usize;
    let mut quote = None;
    let mut at = 0;
    let head = loop {
        let byte = *bytes.get(at)?;
        match (quote, byte) {
            (Some(_), b'\\') => at += 1,
            (Some(open), _) => {
                if byte == open {
                    quote = None;
                }
            }
            (None, b'"' | b'\'' | b'`') if depth > 0 => quote = Some(byte),
            (None, b'{') if depth == 0 => break keyword.then(|| &source[..at])?,
            (None, b'=') if depth == 0 => {
                break (bytes.get(at + 1) == Some(&b'>') && !keyword).then(|| &source[..at])?;
            }
            (None, b'(' | b'[' | b'{') => depth += 1,
            (None, b')' | b']' | b'}') => depth = depth.checked_sub(1)?,
            (None, _) if depth == 0
                && !(byte.is_ascii_alphanumeric() || byte.is_ascii_whitespace()
                    || matches!(byte, b'_' | b'$' | b'*') || !byte.is_ascii()) => return None,
            _ => {}
        }
        at += 1;
    };
    let head = head.trim_end();
    match head.find('(') {
        // A listing is one line, however the definition was laid out.
        Some(open) => Some(head[open..].split_whitespace().collect::<Vec<_>>().join(" ")),
        // `x => ...` or `async x => ...`
        None => head
            .split_whitespace()
            .next_back()
            .map(|parameter| format!("({parameter})")),
    }
}
