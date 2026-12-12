use memchr::memmem;
use memchr::{Memchr, Memchr2};

use crate::chars::{AsciiChar, Char, CharClass};
use crate::score::{BONUS_FIRST_CHAR_MULTIPLIER, SCORE_MATCH, WideScore};
use crate::Matcher;

fn overlapping_starts<'a>(haystack: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let finder = memmem::Finder::new(needle);
    let mut next_start = 0;
    std::iter::from_fn(move || {
        let start = next_start + finder.find(&haystack[next_start..])?;
        // A match may also be the prefix of another, better-scoring match.
        next_start = start + 1;
        Some(start)
    })
}

impl Matcher {
    #[inline]
    fn substring_start_score(&self, prev: CharClass, class: CharClass, start: usize) -> WideScore {
        WideScore::from(SCORE_MATCH)
            + WideScore::from(BONUS_FIRST_CHAR_MULTIPLIER)
                * WideScore::from(self.config.bonus_for(prev, class))
            + self.config.prefix_bonus(start)
    }

    pub(crate) fn substring_match_1_ascii<const INDICES: bool>(
        &mut self,
        haystack: &[u8],
        c: u8,
        indices: &mut Vec<u32>,
    ) -> Option<WideScore> {
        let mut max_score = 0;
        let mut max_pos = 0;
        let max_possible = self.config.max_substring_score(1);
        if self.config.ignore_case && c >= b'a' && c <= b'z' {
            for i in Memchr2::new(c, c - 32, haystack) {
                let prev_char_class = i
                    .checked_sub(1)
                    .map(|i| AsciiChar(haystack[i]).char_class(&self.config))
                    .unwrap_or(self.config.initial_char_class);
                let char_class = AsciiChar(haystack[i]).char_class(&self.config);
                let score = self.substring_start_score(prev_char_class, char_class, i);
                if score > max_score {
                    max_pos = i as u32;
                    max_score = score;
                    if score == max_possible {
                        break;
                    }
                }
            }
        } else {
            let char_class = AsciiChar(c).char_class(&self.config);
            for i in Memchr::new(c, haystack) {
                let prev_char_class = i
                    .checked_sub(1)
                    .map(|i| AsciiChar(haystack[i]).char_class(&self.config))
                    .unwrap_or(self.config.initial_char_class);
                let score = self.substring_start_score(prev_char_class, char_class, i);
                if score > max_score {
                    max_pos = i as u32;
                    max_score = score;
                    if score == max_possible {
                        break;
                    }
                }
            }
        }
        if max_score == 0 {
            return None;
        }

        if INDICES {
            indices.push(max_pos);
        }
        Some(max_score)
    }

    fn substring_match_ascii_with_prefilter(
        &mut self,
        haystack: &[u8],
        needle: &[u8],
        prefilter_len: usize,
        prefilter: impl Iterator<Item = usize>,
    ) -> (WideScore, usize) {
        let needle_without_prefilter = &needle[prefilter_len..];
        let max_possible = self.config.max_substring_score(needle.len());
        let mut max_score = 0;
        let mut max_pos = 0;
        let mut unused = Vec::new();
        for i in prefilter {
            if haystack[i + prefilter_len..i + needle.len()]
                .iter()
                .map(|&c| AsciiChar(c).normalize(&self.config).0)
                .eq(needle_without_prefilter.iter().copied())
            {
                // Case-folded occurrences can have different interior bonuses.
                let score = self.calculate_score::<false, _, _>(
                    AsciiChar::cast(haystack),
                    AsciiChar::cast(needle),
                    i,
                    i + needle.len(),
                    &mut unused,
                );
                if score > max_score {
                    max_pos = i;
                    max_score = score;
                    if score == max_possible {
                        break;
                    }
                }
            }
        }
        (max_score, max_pos)
    }

    pub(crate) fn substring_match_ascii<const INDICES: bool>(
        &mut self,
        haystack: &[u8],
        needle: &[u8],
        indices: &mut Vec<u32>,
    ) -> Option<WideScore> {
        let mut max_score = 0;
        let mut max_pos = 0;
        if self.config.ignore_case {
            match needle.iter().position(|&c| c >= b'a' && c <= b'z') {
                // start with char do case insensitive search
                Some(0) => {
                    (max_score, max_pos) = self.substring_match_ascii_with_prefilter(
                        haystack,
                        needle,
                        1,
                        Memchr2::new(
                            needle[0],
                            needle[0] - 32,
                            &haystack[..haystack.len() - needle.len() + 1],
                        ),
                    );
                    if max_score == 0 {
                        return None;
                    }
                }
                Some(1) => {
                    (max_score, max_pos) = self.substring_match_ascii_with_prefilter(
                        haystack,
                        needle,
                        1,
                        Memchr::new(needle[0], &haystack[..haystack.len() - needle.len() + 1]),
                    );
                    if max_score == 0 {
                        return None;
                    }
                }
                Some(len) => {
                    let search = &haystack[..haystack.len() - needle.len() + len];
                    let starts = overlapping_starts(search, &needle[..len]);
                    (max_score, max_pos) =
                        self.substring_match_ascii_with_prefilter(haystack, needle, len, starts);
                    if max_score == 0 {
                        return None;
                    }
                }
                // in case we don't have any letter in the needle
                // we can treat the search as case sensitive and use memmem directly which is way faster
                None => (),
            }
        }

        if max_score == 0 {
            let char_class = AsciiChar(needle[0]).char_class(&self.config);
            // Identical spelling fixes all interior classes. Without a
            // position bonus the full score increases with the start bonus.
            let prefer_prefix = self.config.prefer_prefix;
            let max_possible = self
                .config
                .max_substring_score(if prefer_prefix { needle.len() } else { 1 });
            let mut unused = Vec::new();
            for i in overlapping_starts(haystack, needle) {
                let score = if prefer_prefix {
                    self.calculate_score::<false, _, _>(
                        AsciiChar::cast(haystack),
                        AsciiChar::cast(needle),
                        i,
                        i + needle.len(),
                        &mut unused,
                    )
                } else {
                    let prev_char_class = i
                        .checked_sub(1)
                        .map(|i| AsciiChar(haystack[i]).char_class(&self.config))
                        .unwrap_or(self.config.initial_char_class);
                    self.substring_start_score(prev_char_class, char_class, i)
                };
                if score > max_score {
                    max_pos = i;
                    max_score = score;
                    if score == max_possible {
                        break;
                    }
                }
            }
            if max_score == 0 {
                return None;
            }
            if !prefer_prefix {
                max_score = self.calculate_score::<false, _, _>(
                    AsciiChar::cast(haystack),
                    AsciiChar::cast(needle),
                    max_pos,
                    max_pos + needle.len(),
                    &mut unused,
                );
            }
        }
        if INDICES {
            indices.extend((max_pos..max_pos + needle.len()).map(|i| i as u32));
        }
        Some(max_score)
    }

    pub(crate) fn substring_match_1_non_ascii<const INDICES: bool>(
        &mut self,
        haystack: &[char],
        needle: char,
        start: usize,
        indices: &mut Vec<u32>,
    ) -> WideScore {
        let mut max_score = 0;
        let mut max_pos = 0;
        let max_possible = self.config.max_substring_score(1);
        let mut prev_class = start
            .checked_sub(1)
            .map(|i| haystack[i].char_class(&self.config))
            .unwrap_or(self.config.initial_char_class);
        for (i, &c) in haystack[start..].iter().enumerate() {
            let (c, char_class) = c.char_class_and_normalize(&self.config);
            let prev_class = std::mem::replace(&mut prev_class, char_class);
            if c != needle {
                continue;
            }
            let score = self.substring_start_score(prev_class, char_class, start + i);
            if score > max_score {
                max_pos = i as u32;
                max_score = score;
                if score == max_possible {
                    break;
                }
            }
        }

        if INDICES {
            indices.push(max_pos + start as u32);
        }
        max_score
    }

    pub(crate) fn substring_match_non_ascii<const INDICES: bool, N>(
        &mut self,
        haystack: &[char],
        needle: &[N],
        start: usize,
        indices: &mut Vec<u32>,
    ) -> Option<WideScore>
    where
        N: Char,
        char: PartialEq<N>,
    {
        let mut max_score = 0;
        let mut max_pos = 0;
        let max_possible = self.config.max_substring_score(needle.len());
        let mut unused = Vec::new();
        let end = haystack.len() - needle.len();
        for i in start..=end {
            if haystack[i].normalize(&self.config) == needle[0]
                && haystack[i + 1..i + needle.len()]
                    .iter()
                    .map(|c| c.normalize(&self.config))
                    .eq(needle[1..].iter().copied())
            {
                let score = self.calculate_score::<false, _, _>(
                    haystack,
                    needle,
                    i,
                    i + needle.len(),
                    &mut unused,
                );
                if score > max_score {
                    max_pos = i;
                    max_score = score;
                    if score == max_possible {
                        break;
                    }
                }
            }
        }
        if max_score == 0 {
            return None;
        }
        if INDICES {
            indices.extend((max_pos..max_pos + needle.len()).map(|i| i as u32));
        }
        Some(max_score)
    }
}
