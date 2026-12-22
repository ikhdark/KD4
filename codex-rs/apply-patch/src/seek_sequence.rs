/// Attempt to find the sequence of `pattern` lines within `lines` beginning at or after `start`.
/// Returns the unique starting index or `None` if not found, rejecting multiple
/// matches at the strongest matching tier. Matches use
/// decreasing strictness: exact match, then ignoring trailing whitespace, then ignoring leading
/// and trailing whitespace, then normalizing Unicode punctuation and whitespace.
/// When `eof` is true, the match must end at end-of-file
/// and must still begin at or after `start`.
/// When `anchored` is true, `start` follows an earlier match in the same file
/// hunk, so the first match at or after it is the intended location, as with
/// sequentially applied diff hunks.
///
/// Special cases handled defensively:
///  • Empty `pattern` → matches at `start` (or EOF), unless `start` is past EOF
///  • `pattern.len() > lines.len()` → returns `None` (cannot match, avoids
///    out‑of‑bounds panic that occurred pre‑2025‑04‑12)
pub(crate) fn seek_sequence(
    lines: &[impl AsRef<str>],
    pattern: &[String],
    start: usize,
    eof: bool,
    anchored: bool,
) -> Result<Option<usize>, AmbiguousMatch> {
    if pattern.is_empty() {
        return Ok((start <= lines.len()).then_some(if eof { lines.len() } else { start }));
    }

    // When the pattern is longer than the available input there is no possible
    // match. Early‑return to avoid the out‑of‑bounds slice that would occur in
    // the search loops below (previously caused a panic when
    // `pattern.len() > lines.len()`).
    let Some(last_start) = lines.len().checked_sub(pattern.len()) else {
        return Ok(None);
    };
    if start > last_start {
        return Ok(None);
    }
    let search_start = if eof { last_start } else { start };

    for strictness in TIERS {
        let limit = if anchored { 1 } else { 2 };
        match tier_matches(lines, pattern, search_start, last_start, strictness, limit).as_slice() {
            [] => {}
            [only] => return Ok(Some(*only)),
            [first, second, ..] => {
                return Err(AmbiguousMatch {
                    first_line: first + 1,
                    second_line: second + 1,
                    strictness,
                });
            }
        }
    }

    Ok(None)
}

/// Zero-based starts of up to `limit` matches, in file order, at the tier that
/// `seek_sequence` reported as ambiguous for the same arguments.
pub(crate) fn ambiguous_candidates(
    lines: &[impl AsRef<str>],
    pattern: &[String],
    start: usize,
    eof: bool,
    ambiguity: &AmbiguousMatch,
    limit: usize,
) -> Vec<usize> {
    let Some(last_start) = lines.len().checked_sub(pattern.len()) else {
        return Vec::new();
    };
    if pattern.is_empty() || start > last_start {
        return Vec::new();
    }
    let search_start = if eof { last_start } else { start };
    tier_matches(
        lines,
        pattern,
        search_start,
        last_start,
        ambiguity.strictness,
        limit,
    )
}

/// Zero-based starts of up to `limit` matches anywhere in `lines` at the most
/// permissive tier. Every stricter tier matches a subset of these starts, so a
/// single start leaves no tier or search start able to select another site.
pub(crate) fn candidate_starts_at_any_tier(
    lines: &[impl AsRef<str>],
    pattern: &[String],
    limit: usize,
) -> Vec<usize> {
    match lines.len().checked_sub(pattern.len()) {
        Some(last_start) if !pattern.is_empty() => {
            tier_matches(lines, pattern, 0, last_start, TIERS[TIERS.len() - 1], limit)
        }
        _ => Vec::new(),
    }
}

/// Matching tiers in decreasing strictness: exact match, then ignoring trailing
/// whitespace, then ignoring leading and trailing whitespace, then normalizing
/// Unicode punctuation and whitespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MatchTier {
    Exact,
    TrailingWhitespace,
    Whitespace,
    UnicodeNormalized,
}

const TIERS: [MatchTier; 4] = [
    MatchTier::Exact,
    MatchTier::TrailingWhitespace,
    MatchTier::Whitespace,
    MatchTier::UnicodeNormalized,
];

impl std::fmt::Display for MatchTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Exact => "exact",
            Self::TrailingWhitespace => "trailing-whitespace",
            Self::Whitespace => "whitespace",
            Self::UnicodeNormalized => "Unicode-normalized",
        })
    }
}

// ------------------------------------------------------------------
// Final, most permissive pass – attempt to match after *normalising*
// common Unicode punctuation to their ASCII equivalents so that diffs
// authored with plain ASCII characters can still be applied to source
// files that contain typographic dashes / quotes, etc.
// ------------------------------------------------------------------
fn normalise(s: &str) -> impl Iterator<Item = char> + '_ {
    s.trim().chars().map(|c| match c {
        // Various dash / hyphen code-points → ASCII '-'
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        // Fancy single quotes → '\''
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        // Fancy double quotes → '"'
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        // Non-breaking space and other odd spaces → normal space
        '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2004}' | '\u{2005}' | '\u{2006}'
        | '\u{2007}' | '\u{2008}' | '\u{2009}' | '\u{200A}' | '\u{202F}' | '\u{205F}'
        | '\u{3000}' => ' ',
        other => other,
    })
}

/// Zero-based starts in `search_start..=last_start` where `pattern` matches at
/// one tier, stopping after `limit` matches.
fn tier_matches(
    lines: &[impl AsRef<str>],
    pattern: &[String],
    search_start: usize,
    last_start: usize,
    strictness: MatchTier,
    limit: usize,
) -> Vec<usize> {
    match strictness {
        MatchTier::TrailingWhitespace => {
            let pattern = pattern.iter().map(|line| line.trim_end()).collect::<Vec<_>>();
            bounded_matches(lines, &pattern, search_start, last_start, limit, |line, expected| {
                line.trim_end() == *expected
            })
        }
        MatchTier::Whitespace => {
            let pattern = pattern.iter().map(|line| line.trim()).collect::<Vec<_>>();
            bounded_matches(lines, &pattern, search_start, last_start, limit, |line, expected| {
                line.trim() == *expected
            })
        }
        MatchTier::UnicodeNormalized => {
            let pattern = pattern
                .iter()
                .map(|line| normalise(line).collect::<String>())
                .collect::<Vec<_>>();
            bounded_matches(lines, &pattern, search_start, last_start, limit, |line, expected| {
                normalise(line).eq(expected.chars())
            })
        }
        MatchTier::Exact => bounded_matches(lines, pattern, search_start, last_start, limit, |line, expected| {
            line == expected.as_str()
        }),
    }
}

fn bounded_matches<P: Eq>(
    lines: &[impl AsRef<str>],
    pattern: &[P],
    search_start: usize,
    last_start: usize,
    limit: usize,
    equal: impl Fn(&str, &P) -> bool,
) -> Vec<usize> {
    let mut found = Vec::new();
    let mut record = |index| {
        found.push(index);
        found.len() >= limit.max(1)
    };
    // The direct pass is cheaper for short patterns and at EOF, and its
    // overlapping comparisons are bounded when either dimension is small.
    if pattern.len() <= 4 || last_start - search_start < 4 {
        for index in search_start..=last_start {
            if lines[index..index + pattern.len()]
                .iter()
                .zip(pattern)
                .all(|(line, expected)| equal(line.as_ref(), expected))
                && record(index)
            {
                break;
            }
        }
        return found;
    }

    // Knuth-Morris-Pratt over the selected tier's equivalence relation. Share
    // overlapping candidate prefixes, and resume from the longest proper
    // prefix on a hit so the next match can overlap it.
    let mut fallback = vec![0; pattern.len()];
    let mut prefix = 0;
    for index in 1..pattern.len() {
        loop {
            if pattern[index] == pattern[prefix] {
                prefix += 1;
                break;
            }
            if prefix == 0 {
                break;
            }
            prefix = fallback[prefix - 1];
        }
        fallback[index] = prefix;
    }
    let mut matched = 0;
    for (offset, line) in lines[search_start..last_start + pattern.len()]
        .iter()
        .enumerate()
    {
        loop {
            if equal(line.as_ref(), &pattern[matched]) {
                matched += 1;
                break;
            }
            if matched == 0 {
                break;
            }
            matched = fallback[matched - 1];
        }
        if matched == pattern.len() {
            if record(search_start + offset + 1 - pattern.len()) {
                break;
            }
            matched = fallback[matched - 1];
        }
    }
    found
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Ambiguous {strictness} match at lines {first_line} and {second_line}; add more context to select one location"
)]
pub(crate) struct AmbiguousMatch {
    pub(crate) first_line: usize,
    pub(crate) second_line: usize,
    pub(crate) strictness: MatchTier,
}
