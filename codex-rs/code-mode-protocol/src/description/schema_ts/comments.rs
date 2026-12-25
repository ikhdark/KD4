//! Owns the safe rendering of schema descriptions as block comments.

pub(super) fn bounded_block_comment_len(value: &str, limit: usize) -> Result<usize, ()> {
    let remaining = limit
        .checked_sub("/*  */".len())
        .and_then(|remaining| remaining.checked_sub(value.len()))
        .ok_or(())?;
    // Newlines change to a single ASCII byte. Only escaping */ adds bytes,
    // and the two-byte delimiter cannot overlap itself.
    let remaining = value
        .match_indices("*/")
        .try_fold(remaining, |remaining, _| remaining.checked_sub(1))
        .ok_or(())?;
    Ok(limit - remaining)
}

pub(super) fn strip_description_prefix<'a>(rendered: &'a str, description: &str) -> Option<&'a str> {
    let mut content = rendered.strip_prefix("/* ")?.chars();
    for expected in sanitized_comment_chars(description.trim()) {
        if content.next() != Some(expected) {
            return None;
        }
    }
    content.as_str().strip_prefix(" */ ")
}

pub(super) fn sanitize_comment(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    output.extend(sanitized_comment_chars(value));
    output
}

// Keep schema-controlled text within one generated block comment.
fn sanitized_comment_chars(value: &str) -> impl Iterator<Item = char> + '_ {
    let mut previous = None;
    value.chars().flat_map(move |ch| {
        let escape = (previous == Some('*') && ch == '/').then_some(' ');
        previous = Some(ch);
        let ch = if matches!(ch, '\n' | '\r') { ' ' } else { ch };
        escape.into_iter().chain(std::iter::once(ch))
    })
}
