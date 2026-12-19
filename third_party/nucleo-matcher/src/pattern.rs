//! This module provides a slightly higher level API for matching strings.

use std::borrow::Cow;
use std::cmp::Reverse;

use crate::score::{narrow_score, WideScore};
use crate::{chars, Matcher, Utf32Str};

use crate::Utf32String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
/// How to treat a case mismatch between two characters.
pub enum CaseMatching {
    /// Characters never match their case folded version (`a != A`).
    #[cfg_attr(not(feature = "unicode-casefold"), default)]
    Respect,
    /// Characters always match their case folded version (`a == A`).
    #[cfg(feature = "unicode-casefold")]
    Ignore,
    /// Acts like [`Ignore`](CaseMatching::Ignore) if all characters in a pattern atom are
    /// lowercase and like [`Respect`](CaseMatching::Respect) otherwise.
    #[default]
    #[cfg(feature = "unicode-casefold")]
    Smart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
/// How to handle unicode normalization,
pub enum Normalization {
    /// Characters never match their normalized version (`a != ä`).
    #[cfg_attr(not(feature = "unicode-normalization"), default)]
    Never,
    /// Acts like [`Never`](Normalization::Never) if any character in a pattern atom
    /// would need to be normalized. Otherwise normalization occurs (`a == ä` but `ä != a`).
    #[default]
    #[cfg(feature = "unicode-normalization")]
    Smart,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[non_exhaustive]
/// The kind of matching algorithm to run for an atom.
pub enum AtomKind {
    /// Fuzzy matching where the needle must match any haystack characters
    /// (match can contain gaps). This atom kind is used by default if no
    /// special syntax is used. There is no negated fuzzy matching (too
    /// many false positives).
    ///
    /// See also [`Matcher::fuzzy_match`](crate::Matcher::fuzzy_match).
    Fuzzy,
    /// The needle must match a contiguous sequence of haystack characters
    /// without gaps.  This atom kind is parsed from the following syntax:
    /// `'foo` and `!foo` (negated).
    ///
    /// See also [`Matcher::substring_match`](crate::Matcher::substring_match).
    Substring,
    /// The needle must match all leading haystack characters without gaps or
    /// prefix. This atom kind is parsed from the following syntax: `^foo` and
    /// `!^foo` (negated).
    ///
    /// See also [`Matcher::prefix_match`](crate::Matcher::prefix_match).
    Prefix,
    /// The needle must match all trailing haystack characters without gaps or
    /// postfix. This atom kind is parsed from the following syntax: `foo$` and
    /// `!foo$` (negated).
    ///
    /// See also [`Matcher::postfix_match`](crate::Matcher::postfix_match).
    Postfix,
    /// The needle must match all haystack characters without gaps or prefix.
    /// This atom kind is parsed from the following syntax: `^foo$` and `!^foo$`
    /// (negated).
    ///
    /// See also [`Matcher::exact_match`](crate::Matcher::exact_match).
    Exact,
}

/// A single pattern component that is matched with a single [`Matcher`] function
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Atom {
    /// Whether this pattern atom is a negative match.
    /// A negative pattern atom will prevent haystacks matching it from
    /// being matchend. It does not contribute to scoring/indices
    pub negative: bool,
    /// The kind of match that this pattern performs
    pub kind: AtomKind,
    needle: Utf32String,
    ignore_case: bool,
    normalize: bool,
}

struct AtomSyntax<'a> {
    needle: &'a str,
    kind: AtomKind,
    negative: bool,
    append_dollar: bool,
}

fn unescape_whitespace(needle: &str) -> Cow<'_, str> {
    let mut decoded = String::new();
    let mut start = 0;
    for (index, _) in needle.match_indices('\\') {
        if needle[index + 1..].starts_with(char::is_whitespace) {
            decoded.push_str(&needle[start..index]);
            start = index + 1;
        }
    }
    if start == 0 {
        Cow::Borrowed(needle)
    } else {
        decoded.push_str(&needle[start..]);
        Cow::Owned(decoded)
    }
}

impl Atom {
    /// Creates a single [`Atom`] from a string by performing unicode
    /// normalization and case folding (if necessary). Optionally unescape
    /// backslash-escaped whitespace as in a multi-atom pattern.
    pub fn new(
        needle: &str,
        case: CaseMatching,
        normalize: Normalization,
        kind: AtomKind,
        escape_whitespace: bool,
    ) -> Atom {
        Atom::new_inner(needle, case, normalize, kind, escape_whitespace, false)
    }

    fn new_inner(
        needle: &str,
        case: CaseMatching,
        normalization: Normalization,
        kind: AtomKind,
        escape_whitespace: bool,
        append_dollar: bool,
    ) -> Atom {
        let mut ignore_case;
        let mut normalize;
        #[cfg(feature = "unicode-normalization")]
        {
            normalize = matches!(normalization, Normalization::Smart);
        }
        #[cfg(not(feature = "unicode-normalization"))]
        {
            normalize = false;
        }
        let mut needle = if escape_whitespace {
            unescape_whitespace(needle)
        } else {
            Cow::Borrowed(needle)
        };
        // Decode the entire literal before segmenting, just like the haystack.
        if append_dollar {
            needle.to_mut().push('$');
        }
        let needle = if crate::utf32_str::has_ascii_graphemes(&needle) {
            let mut needle = needle.into_owned();

            match case {
                #[cfg(feature = "unicode-casefold")]
                CaseMatching::Ignore => {
                    ignore_case = true;
                    needle.make_ascii_lowercase()
                }
                #[cfg(feature = "unicode-casefold")]
                CaseMatching::Smart => {
                    ignore_case = !needle.bytes().any(|b| b.is_ascii_uppercase())
                }
                CaseMatching::Respect => ignore_case = false,
            }
            Utf32String::Ascii(needle.into_boxed_str())
        } else {
            let mut needle_ = Vec::with_capacity(needle.len());
            #[cfg(feature = "unicode-casefold")]
            {
                ignore_case = matches!(case, CaseMatching::Ignore | CaseMatching::Smart);
            }
            #[cfg(not(feature = "unicode-casefold"))]
            {
                ignore_case = false;
            }
            let chars = chars::graphemes(&needle).map(|mut c| {
                match case {
                    #[cfg(feature = "unicode-casefold")]
                    CaseMatching::Ignore => c = chars::to_lower_case(c),
                    #[cfg(feature = "unicode-casefold")]
                    CaseMatching::Smart => {
                        ignore_case = ignore_case && !chars::is_upper_case(c);
                    }
                    CaseMatching::Respect => (),
                }
                c
            });
            needle_.extend(chars);
            #[cfg(feature = "unicode-normalization")]
            {
                normalize = normalize
                    && needle_
                        .iter()
                        .all(|&c| chars::normalize_for_match(c, ignore_case) == c);
            }
            // Grapheme projection and folding can leave an entirely ASCII
            // needle. The ASCII haystack fast paths reject Unicode needles.
            if needle_.iter().all(char::is_ascii) {
                Utf32String::Ascii(needle_.into_iter().collect::<String>().into_boxed_str())
            } else {
                Utf32String::Unicode(needle_.into_boxed_slice())
            }
        };
        Atom {
            kind,
            needle,
            negative: false,
            ignore_case,
            normalize,
        }
    }

    fn is_narrowed_by(&self, next: &Self) -> bool {
        if self == next {
            return true;
        }
        if self.negative
            || next.negative
            || self.kind != next.kind
            || self.ignore_case != next.ignore_case
            || self.normalize != next.normalize
            || !matches!(
                self.kind,
                AtomKind::Fuzzy | AtomKind::Substring | AtomKind::Prefix
            )
        {
            return false;
        }
        match (self.needle_text(), next.needle_text()) {
            (Utf32Str::Ascii(old), Utf32Str::Ascii(new)) => new.starts_with(old),
            (Utf32Str::Unicode(old), Utf32Str::Unicode(new)) => new.starts_with(old),
            _ => false,
        }
    }

    /// Parse a pattern atom from a string. Some special trailing and leading
    /// characters can be used to control the atom kind. See [`AtomKind`] for
    /// details.
    pub fn parse(raw: &str, case: CaseMatching, normalize: Normalization) -> Atom {
        let AtomSyntax {
            needle,
            kind,
            negative,
            append_dollar,
        } = Self::parse_syntax(raw);
        let mut pattern = Atom::new_inner(needle, case, normalize, kind, true, append_dollar);
        pattern.negative = negative;
        pattern
    }

    fn parse_syntax(raw: &str) -> AtomSyntax<'_> {
        let mut atom = raw;
        let invert = match atom.as_bytes() {
            [b'!', ..] => {
                atom = &atom[1..];
                true
            }
            [b'\\', b'!', ..] => {
                atom = &atom[1..];
                false
            }
            _ => false,
        };

        let mut kind = match atom.as_bytes() {
            [b'^', ..] => {
                atom = &atom[1..];
                AtomKind::Prefix
            }
            [b'\'', ..] => {
                atom = &atom[1..];
                AtomKind::Substring
            }
            [b'\\', b'^' | b'\'', ..] => {
                atom = &atom[1..];
                AtomKind::Fuzzy
            }
            _ => AtomKind::Fuzzy,
        };

        let mut append_dollar = false;
        match atom.as_bytes() {
            [.., b'\\', b'$'] => {
                append_dollar = true;
                atom = &atom[..atom.len() - 2]
            }
            [.., b'$'] => {
                kind = if kind == AtomKind::Fuzzy {
                    AtomKind::Postfix
                } else {
                    AtomKind::Exact
                };
                atom = &atom[..atom.len() - 1]
            }
            _ => (),
        }

        if invert && kind == AtomKind::Fuzzy {
            kind = AtomKind::Substring
        }

        AtomSyntax {
            needle: atom,
            kind,
            negative: invert,
            append_dollar,
        }
    }

    /// Matches this pattern against `haystack` (using the allocation and configuration
    /// from `matcher`) and calculates a ranking score. See the [`Matcher`].
    /// Documentation for more details.
    ///
    /// *Note:*  The `ignore_case` setting is overwritten to match the casing of
    /// each pattern atom.
    pub fn score(&self, haystack: Utf32Str<'_>, matcher: &mut Matcher) -> Option<u16> {
        self.score_wide::<false>(haystack, matcher, &mut Vec::new())
            .map(narrow_score)
    }

    /// Matches this pattern against `haystack` (using the allocation and
    /// configuration from `matcher`), calculates a ranking score and the match
    /// indices. See the [`Matcher`]. Documentation for more
    /// details.
    ///
    /// *Note:*  The `ignore_case` setting is overwritten to match the casing of
    /// each pattern atom.
    ///
    /// *Note:*  The `indices` vector is not cleared by this function.
    pub fn indices(
        &self,
        haystack: Utf32Str<'_>,
        matcher: &mut Matcher,
        indices: &mut Vec<u32>,
    ) -> Option<u16> {
        self.score_wide::<true>(haystack, matcher, indices)
            .map(narrow_score)
    }

    fn score_wide<const INDICES: bool>(
        &self,
        haystack: Utf32Str<'_>,
        matcher: &mut Matcher,
        indices: &mut Vec<u32>,
    ) -> Option<WideScore> {
        matcher.config.ignore_case = self.ignore_case;
        matcher.config.normalize = self.normalize;
        if self.negative {
            self.match_wide::<false>(haystack, matcher, indices)
                .is_none()
                .then_some(0)
        } else {
            self.match_wide::<INDICES>(haystack, matcher, indices)
        }
    }

    fn match_wide<const INDICES: bool>(
        &self,
        haystack: Utf32Str<'_>,
        matcher: &mut Matcher,
        indices: &mut Vec<u32>,
    ) -> Option<WideScore> {
        let needle = self.needle.slice(..);
        match self.kind {
            AtomKind::Exact => matcher.exact_with_score::<INDICES>(haystack, needle, indices),
            AtomKind::Fuzzy => matcher.fuzzy_matcher_impl::<INDICES>(haystack, needle, indices),
            AtomKind::Substring => {
                matcher.substring_match_impl::<INDICES>(haystack, needle, indices)
            }
            AtomKind::Prefix => matcher.prefix_with_score::<INDICES>(haystack, needle, indices),
            AtomKind::Postfix => matcher.postfix_with_score::<INDICES>(haystack, needle, indices),
        }
    }

    /// Returns the needle text that is passed to the matcher. All indices
    /// produced by the `indices` functions produce char indices used to index
    /// this text
    pub fn needle_text(&self) -> Utf32Str<'_> {
        self.needle.slice(..)
    }
    /// Convenience function to easily match (and sort) a (relatively small)
    /// list of inputs.
    ///
    /// *Note* This function is not recommended for building a full fuzzy
    /// matching application that can match large numbers of matches (like all
    /// files in a directory) as all matching is done on the current thread,
    /// effectively blocking the UI. For such applications the high level
    /// `nucleo` crate can be used instead.
    pub fn match_list<T: AsRef<str>>(
        &self,
        items: impl IntoIterator<Item = T>,
        matcher: &mut Matcher,
    ) -> Vec<(T, u16)> {
        if self.needle.is_empty() {
            return items.into_iter().map(|item| (item, 0)).collect();
        }
        let mut buf = Vec::new();
        let mut items: Vec<_> = items
            .into_iter()
            .filter_map(|item| {
                self.score_wide::<false>(
                    Utf32Str::new(item.as_ref(), &mut buf),
                    matcher,
                    &mut Vec::new(),
                )
                .map(|score| (item, score))
            })
            .collect();
        items.sort_by_key(|(_, score)| Reverse(*score));
        items
            .into_iter()
            .map(|(item, score)| (item, narrow_score(score)))
            .collect()
    }
}

fn pattern_atoms(pattern: &str) -> impl Iterator<Item = &str> + '_ {
    let mut saw_backslash = false;
    pattern.split(move |c| {
        saw_backslash = match c {
            c if c.is_whitespace() && !saw_backslash => return true,
            '\\' => true,
            _ => false,
        };
        false
    })
}

#[derive(Debug, Default)]
/// A text pattern made up of (potentially multiple) [atoms](crate::pattern::Atom).
#[non_exhaustive]
pub struct Pattern {
    /// The individual pattern (words) in this pattern
    pub atoms: Vec<Atom>,
}

impl Pattern {
    /// Creates a pattern where each word is matched individually (whitespaces
    /// can be escaped with `\`). Otherwise no parsing is performed (so `$`, `!`,
    /// `'` and `^` don't receive special treatment). If you want to match the entire
    /// pattern as a single needle use a single [`Atom`] instead.
    pub fn new(
        pattern: &str,
        case_matching: CaseMatching,
        normalize: Normalization,
        kind: AtomKind,
    ) -> Pattern {
        let atoms = pattern_atoms(pattern)
            .filter_map(|pat| {
                let pat = Atom::new(pat, case_matching, normalize, kind, true);
                (!pat.needle.is_empty()).then_some(pat)
            })
            .collect();
        Pattern { atoms }
    }
    /// Creates a pattern where each word is matched individually (whitespaces
    /// can be escaped with `\`). And `$`, `!`, `'` and `^` at word boundaries will
    /// cause different matching behaviour (see [`AtomKind`]). These can be
    /// escaped with backslash.
    pub fn parse(pattern: &str, case_matching: CaseMatching, normalize: Normalization) -> Pattern {
        let atoms = Self::parsed_atoms(pattern, case_matching, normalize).collect();
        Pattern { atoms }
    }

    /// Returns the decoded spelling of a single positive fuzzy atom, before
    /// case folding, normalization and grapheme approximation.
    #[doc(hidden)]
    pub fn single_literal_text(pattern: &str) -> Option<String> {
        let mut literal = None;
        for token in pattern_atoms(pattern) {
            let atom = Atom::parse_syntax(token);
            if atom.needle.is_empty() && !atom.append_dollar {
                continue;
            }
            if literal.is_some() || atom.negative || atom.kind != AtomKind::Fuzzy {
                return None;
            }
            let mut text = unescape_whitespace(atom.needle).into_owned();
            if atom.append_dollar {
                text.push('$');
            }
            literal = Some(text);
        }
        literal
    }

    fn parsed_atoms(
        pattern: &str,
        case_matching: CaseMatching,
        normalize: Normalization,
    ) -> impl Iterator<Item = Atom> + '_ {
        pattern_atoms(pattern).filter_map(move |pat| {
            let pat = Atom::parse(pat, case_matching, normalize);
            (!pat.needle.is_empty()).then_some(pat)
        })
    }

    /// Convenience function to easily match (and sort) a (relatively small)
    /// list of inputs.
    ///
    /// *Note* This function is not recommended for building a full fuzzy
    /// matching application that can match large numbers of matches (like all
    /// files in a directory) as all matching is done on the current thread,
    /// effectively blocking the UI. For such applications the high level
    /// `nucleo` crate can be used instead.
    pub fn match_list<T: AsRef<str>>(
        &self,
        items: impl IntoIterator<Item = T>,
        matcher: &mut Matcher,
    ) -> Vec<(T, u32)> {
        if self.atoms.is_empty() {
            return items.into_iter().map(|item| (item, 0)).collect();
        }
        let mut buf = Vec::new();
        let mut items: Vec<_> = items
            .into_iter()
            .filter_map(|item| {
                self.score(Utf32Str::new(item.as_ref(), &mut buf), matcher)
                    .map(|score| (item, score))
            })
            .collect();
        items.sort_by_key(|(_, score)| Reverse(*score));
        items
    }

    /// Matches this pattern against `haystack` (using the allocation and configuration
    /// from `matcher`) and calculates a ranking score. See the [`Matcher`]
    /// documentation for more details.
    ///
    /// *Note:*  The `ignore_case` setting is overwritten to match the casing of
    /// each pattern atom.
    ///
    /// Atom scores are summed before capping the result at `u32::MAX`.
    pub fn score(&self, haystack: Utf32Str<'_>, matcher: &mut Matcher) -> Option<u32> {
        if self.atoms.is_empty() {
            return Some(0);
        }
        let mut score: WideScore = 0;
        for pattern in &self.atoms {
            let atom_score = pattern.score_wide::<false>(haystack, matcher, &mut Vec::new())?;
            score = score.saturating_add(atom_score);
        }
        Some(u32::try_from(score).unwrap_or(u32::MAX))
    }

    /// Matches this pattern against `haystack` (using the allocation and
    /// configuration from `matcher`), calculates a ranking score and the match
    /// indices. See the [`Matcher`] documentation for more
    /// details.
    ///
    /// *Note:*  The `ignore_case` setting is overwritten to match the casing of
    /// each pattern atom.
    ///
    /// *Note:*  The indices for each pattern are calculated individually
    /// and simply appended to the `indices` vector and not deduplicated/sorted.
    /// This allows associating the match indices to their source pattern. If
    /// required (like for highlighting) unique/sorted indices can be obtained
    /// as follows:
    ///
    /// ```
    /// # let mut indices: Vec<u32> = Vec::new();
    /// indices.sort_unstable();
    /// indices.dedup();
    /// ```
    ///
    /// Atom scores are summed before capping the result at `u32::MAX`.
    pub fn indices(
        &self,
        haystack: Utf32Str<'_>,
        matcher: &mut Matcher,
        indices: &mut Vec<u32>,
    ) -> Option<u32> {
        if self.atoms.is_empty() {
            return Some(0);
        }
        let mut score: WideScore = 0;
        for pattern in &self.atoms {
            score = score.saturating_add(pattern.score_wide::<true>(haystack, matcher, indices)?);
        }
        Some(u32::try_from(score).unwrap_or(u32::MAX))
    }

    /// Refreshes this pattern by reparsing it from a string. This is mostly
    /// equivalent to just constructing a new pattern using [`Pattern::parse`]
    /// but is slightly more efficient by reusing some allocations
    pub fn reparse(
        &mut self,
        pattern: &str,
        case_matching: CaseMatching,
        normalize: Normalization,
    ) {
        self.atoms.clear();
        self.atoms
            .extend(Self::parsed_atoms(pattern, case_matching, normalize));
    }

    /// Reparse an appended query and return whether its old candidates can be reused.
    ///
    /// All old atoms before the last must be unchanged. The last positive atom
    /// must either remain unchanged or retain its previous matching constraint.
    #[doc(hidden)]
    pub fn reparse_append(
        &mut self,
        pattern: &str,
        case_matching: CaseMatching,
        normalize: Normalization,
    ) -> bool {
        let old_len = self.atoms.len();
        let mut narrows = self.atoms.last().map_or(true, |last| !last.negative);
        let mut new_len = 0;
        for atom in Self::parsed_atoms(pattern, case_matching, normalize) {
            if let Some(old) = self.atoms.get_mut(new_len) {
                narrows &= if new_len + 1 == old_len {
                    old.is_narrowed_by(&atom)
                } else {
                    *old == atom
                };
                *old = atom;
            } else {
                self.atoms.push(atom);
            }
            new_len += 1;
        }
        self.atoms.truncate(new_len);
        narrows && new_len >= old_len
    }
}

impl Clone for Pattern {
    fn clone(&self) -> Self {
        Self {
            atoms: self.atoms.clone(),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        self.atoms.clone_from(&source.atoms);
    }
}
