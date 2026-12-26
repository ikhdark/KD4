//! Large subjects: use required literals only to exclude impossible starts.
//! Only the existing byte regex may report a match, never the prefilter.
use aho_corasick::AhoCorasick;
use aho_corasick::MatchKind;
use regex_syntax::hir::Class;
use regex_syntax::hir::Hir;
use regex_syntax::hir::HirKind;
use regex_syntax::hir::literal::ExtractKind;
use regex_syntax::hir::literal::Extractor;
use regex_syntax::hir::literal::Seq;
use tokio_util::sync::CancellationToken;

use super::ARTIFACT_REGEX_MAX_SEARCH_BYTES;
use super::RECOVERY_SELECTION_CANCELLED;
use super::selection_cancelled;

pub(super) struct Candidates {
    matcher: AhoCorasick,
    window: Window,
    remaining: usize,
    candidates: usize,
}

enum Window {
    Prefix(usize),
    Interior { separator: Separator, limit: usize },
}

#[derive(Clone, Copy)]
enum Separator {
    Lf,
    NonSpace,
}

impl Separator {
    fn counts(self, byte: u8) -> bool {
        match self {
            Self::Lf => byte == b'\n',
            Self::NonSpace => !matches!(byte, b'\t'..=b'\r' | b' '),
        }
    }

    // Upper bound on separator bytes consumed by any one match. An
    // unbounded repeat is safe only if its body consumes none of them.
    fn bound(self, hir: &Hir) -> Option<usize> {
        match hir.kind() {
            HirKind::Literal(lit) => Some(lit.0.iter().filter(|&&b| self.counts(b)).count()),
            HirKind::Class(Class::Bytes(set)) => Some(usize::from(
                set.iter()
                    .any(|r| (r.start()..=r.end()).any(|b| self.counts(b))),
            )),
            HirKind::Class(Class::Unicode(set)) => match self {
                Self::Lf => Some(usize::from(
                    set.iter().any(|r| (r.start()..=r.end()).contains(&'\n')),
                )),
                Self::NonSpace => hir.properties().maximum_len(),
            },
            HirKind::Repetition(rep) => match self.bound(&rep.sub)? {
                0 => Some(0),
                n => n.checked_mul(rep.max? as usize),
            },
            // Summing also overestimates alternations safely.
            _ => hir
                .kind()
                .subs()
                .iter()
                .try_fold(0usize, |n, h| n.checked_add(self.bound(h)?)),
        }
    }
}

fn literals(hir: &Hir, kind: ExtractKind) -> Option<Seq> {
    // Leave room for a second arm when combining interior suffixes.
    // Prefixes used on their own retain the full extraction budget.
    let mut extractor = Extractor::new();
    if matches!(kind, ExtractKind::Suffix) {
        extractor.limit_total(128);
    }
    let seq = extractor.kind(kind).extract(hir);
    (seq.min_literal_len()? > 0).then_some(seq)
}

// Any mandatory concatenand can identify a candidate, but an alternation
// must cover every arm. Never use a partial set to infer a negative result.
fn required(hir: &Hir) -> Option<Seq> {
    if let HirKind::Alternation(arms) = hir.kind() {
        let mut union = Seq::empty();
        for arm in arms {
            union.union(&mut required(arm)?);
            if union.len()? > 256 {
                return None;
            }
        }
        return Some(union);
    }
    let mut best = literals(hir, ExtractKind::Prefix);
    let parts = match hir.kind() {
        HirKind::Concat(parts) => &parts[..],
        _ => &[],
    };
    for seq in parts
        .iter()
        .filter_map(required)
        .chain(literals(hir, ExtractKind::Suffix))
    {
        if seq.min_literal_len() > best.as_ref().and_then(Seq::min_literal_len) {
            best = Some(seq);
        }
    }
    best
}

// A case-insensitive byte literal becomes a sequence of [Aa] classes.
// Expanding the Cartesian product can exhaust the extractor or shorten
// every branch to a common prefix. Keep one spelling per branch instead.
// Only admit a fixed ASCII prefix in every arm. The original regex still
// decides whether the hit matches, including any optional suffix.
fn ascii_prefix_matcher(hir: &Hir) -> Option<AhoCorasick> {
    let arms = match hir.kind() {
        HirKind::Alternation(arms) => arms.as_slice(),
        _ => std::slice::from_ref(hir),
    };
    if arms.len() > 256 {
        return None;
    }
    let mut needles = Vec::with_capacity(arms.len());
    let mut remaining = 16 * 1024_usize;
    for arm in arms {
        let parts = match arm.kind() {
            HirKind::Concat(parts) => parts.as_slice(),
            _ => std::slice::from_ref(arm),
        };
        let mut prefix = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            match part.kind() {
                HirKind::Literal(lit) if !lit.0.iter().any(u8::is_ascii_alphabetic) => {
                    prefix.extend_from_slice(&lit.0);
                }
                HirKind::Class(Class::Bytes(set)) => {
                    let [upper, lower] = set.ranges() else {
                        return None;
                    };
                    if upper.start() != upper.end()
                        || lower.start() != lower.end()
                        || !upper.start().is_ascii_uppercase()
                        || upper.start().to_ascii_lowercase() != lower.start()
                    {
                        return None;
                    }
                    prefix.push(lower.start());
                }
                HirKind::Repetition(rep)
                    if index + 1 == parts.len() && rep.min == 0 && rep.max == Some(1) => break,
                _ => return None,
            }
        }
        if prefix.len() < 3 {
            return None;
        }
        remaining = remaining.checked_sub(prefix.len())?;
        needles.push(prefix);
    }
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::LeftmostFirst)
        .build(needles)
        .ok()
}

impl Candidates {
    pub(super) fn new(query: &str, case_insensitive: bool) -> Result<Option<Self>, regex_syntax::Error> {
        let hir = regex_syntax::ParserBuilder::new()
            .utf8(false)
            .unicode(false)
            .case_insensitive(case_insensitive)
            .nest_limit(64)
            .build()
            .parse(query)?;
        Ok(Self::from_hir(hir, case_insensitive))
    }

    fn from_hir(hir: Hir, case_insensitive: bool) -> Option<Self> {
        if case_insensitive
            && let Some(width) = hir.properties().maximum_len()
            && let Some(matcher) = ascii_prefix_matcher(&hir)
        {
            return Some(Self::with_matcher(matcher, Window::Prefix(width)));
        }
        let (window, seq) = if let Some(width) = hir.properties().maximum_len()
            && let Some(seq) = literals(&hir, ExtractKind::Prefix)
        {
            (Window::Prefix(width), seq)
        } else {
            let window =
                [Separator::Lf, Separator::NonSpace]
                    .into_iter()
                    .find_map(|separator| {
                        separator
                            .bound(&hir)
                            .map(|limit| Window::Interior { separator, limit })
                    })?;
            (window, required(&hir)?)
        };
        let needles = seq.literals()?;
        if needles.len() > 256
            || needles.iter().map(|s| s.as_bytes().len()).sum::<usize>() > 16 * 1024
        {
            return None;
        }
        let matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostFirst)
            .build(needles.iter().map(regex_syntax::hir::literal::Literal::as_bytes))
            .ok()?;
        Some(Self::with_matcher(matcher, window))
    }

    fn with_matcher(matcher: AhoCorasick, window: Window) -> Self {
        Self {
            matcher,
            window,
            remaining: ARTIFACT_REGEX_MAX_SEARCH_BYTES,
            candidates: 4096,
        }
    }

    pub(super) fn find(
        &mut self,
        regex: &regex::bytes::Regex,
        bytes: &[u8],
        mut cursor: usize,
        cancellation: Option<&CancellationToken>,
    ) -> Result<Option<(usize, usize)>, &'static str> {
        const LIMIT: &str = concat!(
            "regex candidate budget exceeded; retry only with a supported regex equivalent to the original query at the same start_byte. ",
            "Otherwise evaluate the original query using ",
            crate::selector::search::exact_selection_hint!(),
        );
        let origin = cursor;
        while cursor < bytes.len() {
            if selection_cancelled(cancellation) {
                return Err(RECOVERY_SELECTION_CANCELLED);
            }
            // Overlap bytes, not candidate starts. A shorter alternative in
            // the overlap cannot outrank a longer one crossing the boundary.
            let end = (cursor + 64 * 1024).min(bytes.len());
            let read_end = (end + self.matcher.max_pattern_len() - 1).min(bytes.len());
            let Some(hit) = self.matcher.find(&bytes[cursor..read_end]) else {
                cursor = end;
                continue;
            };
            let at = cursor + hit.start();
            if at >= end {
                cursor = end;
                continue;
            }
            self.candidates = self.candidates.checked_sub(1).ok_or(LIMIT)?;
            let (start, stop, next) = match self.window {
                Window::Prefix(width) => (at, at.saturating_add(width).min(bytes.len()), at + 1),
                Window::Interior { separator, limit } => {
                    // No match containing this hit can cross the (limit+1)th
                    // separator on either side. Never truncate a verification.
                    let low = at.saturating_sub(self.remaining).max(origin);
                    let high = (at + self.remaining).min(bytes.len());
                    let before = (low..at)
                        .rev()
                        .filter(|&i| separator.counts(bytes[i]))
                        .nth(limit);
                    let after = (at..high)
                        .filter(|&i| separator.counts(bytes[i]))
                        .nth(limit);
                    if (before.is_none() && low > origin) || (after.is_none() && high < bytes.len())
                    {
                        return Err(LIMIT);
                    }
                    let start = before.map_or(origin, |p| p + 1);
                    let stop = after.unwrap_or(bytes.len());
                    // With no crossings the whole segment is settled. Otherwise
                    // later starts may need more right context; revisit overlaps.
                    (
                        start,
                        stop,
                        if limit == 0 { stop.max(at + 1) } else { at + 1 },
                    )
                }
            };
            // Keep absolute anchors, CRLF and Unicode word boundaries intact.
            // Charge the entire window, including context, even on early hits.
            let left = start.saturating_sub(4);
            let right = (stop + 4).min(bytes.len());
            self.remaining = self.remaining.checked_sub(right - left).ok_or(LIMIT)?;
            if let Some(m) = regex.find_at(&bytes[left..right], start - left) {
                let found = left + m.start();
                if found < next {
                    return Ok(Some((found, left + m.end())));
                }
            }
            cursor = next;
        }
        Ok(None)
    }
}
