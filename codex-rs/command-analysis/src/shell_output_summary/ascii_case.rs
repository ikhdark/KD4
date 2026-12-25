//! Owns ASCII case-insensitive text search.

pub(super) fn contains_word_ascii_case(line: &str, word: &str) -> bool {
    line.split(|character: char| {
        !character.is_alphanumeric() && character != '_' && character != '-'
    })
    .any(|candidate| candidate.eq_ignore_ascii_case(word))
}

pub(in crate::shell_output_summary) fn starts_with_ascii_case(line: &str, prefix: &str) -> bool {
    strip_prefix_ascii_case(line, prefix).is_some()
}

pub(super) fn strip_prefix_ascii_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.as_bytes()
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix.as_bytes()))
        .then(|| &line[prefix.len()..])
}

pub(super) fn contains_ascii_case(line: &str, needle: &str) -> bool {
    find_ascii_case(line, needle).is_some()
}

pub(super) fn find_ascii_case(line: &str, needle: &str) -> Option<usize> {
    find_ascii_case_bytes(line.as_bytes(), needle.as_bytes())
}

pub fn find_ascii_case_bytes(line: &[u8], needle: &[u8]) -> Option<usize> {
    let (&first, _) = needle.split_first()?;
    if needle.len() > line.len() {
        return None;
    }
    // Keep short keyword probes allocation-free; KMP bounds long near-matches
    // without folding or copying the (potentially multi-MiB) source buffer.
    if needle.len() >= 32 {
        let needle: Vec<_> = needle.iter().map(u8::to_ascii_lowercase).collect();
        let mut prefix = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = prefix[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        matched = 0;
        for (index, byte) in line.iter().enumerate() {
            let byte = byte.to_ascii_lowercase();
            while matched > 0 && byte != needle[matched] {
                matched = prefix[matched - 1];
            }
            if byte == needle[matched] {
                matched += 1;
                if matched == needle.len() {
                    return Some(index + 1 - matched);
                }
            }
        }
        return None;
    }
    memchr::memchr2_iter(first.to_ascii_lowercase(), first.to_ascii_uppercase(), line).find(
        |&index| {
            line.get(index..index + needle.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(needle))
        },
    )
}
