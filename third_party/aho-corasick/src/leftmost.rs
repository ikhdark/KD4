//! Bounded reverse tiles for leftmost iteration after expensive lookahead.

use alloc::vec::Vec;

use crate::{
    automaton::{Automaton, StateID},
    nfa::noncontiguous::NFA,
    util::{
        primitives::PatternID,
        search::{Anchored, Input, Match, MatchKind},
    },
};

/// A reverse automaton used internally by built-in leftmost iterators.
#[doc(hidden)]
#[derive(Debug)]
pub struct ReverseMatcher {
    aut: NFA,
    // LeftmostFirst uses the lowest pattern ID among inherited outputs.
    // LeftmostLongest already has the longest output first.
    first: Option<Vec<PatternID>>,
    start: StateID,
}

impl ReverseMatcher {
    pub(crate) fn new<'p>(
        reversed: &mut dyn Iterator<Item = &'p [u8]>,
        kind: MatchKind,
        ascii_case_insensitive: bool,
    ) -> Option<ReverseMatcher> {
        // A reverse trie can require more representable states than the
        // forward one. Do not make a valid forward build fail in that case.
        let aut = NFA::builder()
            .ascii_case_insensitive(ascii_case_insensitive)
            .prefilter(false)
            .build(reversed)
            .ok()?;
        let first = if kind.is_leftmost_first() {
            Some(aut.match_outputs().earliest())
        } else {
            None
        };
        let start = aut.start_state(Anchored::No).unwrap();
        Some(ReverseMatcher { aut, first, start })
    }

    pub(crate) fn memory_usage(&self) -> usize {
        core::mem::size_of::<ReverseMatcher>()
            + self.aut.memory_usage()
            + self.first.as_ref().map_or(0, |v| {
                v.capacity() * core::mem::size_of::<PatternID>()
            })
    }

    fn record(&self, output: &mut Vec<Match>, sid: StateID, at: usize) {
        if self.aut.is_match(sid) {
            let pid = match self.first {
                Some(ref first) => self.aut.earliest_pattern(sid, first),
                None => self.aut.match_pattern(sid, 0),
            };
            output.push(Match::new(pid, at..at + self.aut.pattern_len(pid)));
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct ReverseWindows {
    // One winner per start offset, consumed in the original left-to-right
    // order by popping from this descending vector.
    winners: Vec<Match>,
    through: Option<usize>,
    #[cfg(test)]
    pub(crate) scanned: usize,
}

impl ReverseWindows {
    pub(crate) fn search(
        &mut self,
        matcher: &ReverseMatcher,
        input: &Input<'_>,
    ) -> Option<Match> {
        if input.is_done() {
            return None;
        }
        let mut from = input.start();
        let end = input.end();
        let length = matcher.aut.max_pattern_len();
        debug_assert!(length > 0);
        loop {
            while let Some(&mat) = self.winners.last() {
                if mat.start() >= from {
                    if !input.get_anchored().is_anchored()
                        || mat.start() == input.start()
                    {
                        return Some(mat);
                    }
                    return None;
                }
                self.winners.pop();
            }
            if let Some(through) = self.through {
                if through >= from {
                    if input.get_anchored().is_anchored() || through == end {
                        return None;
                    }
                    from = through + 1;
                }
            }
            let through = end.min(from.saturating_add(length - 1));
            let read_end = end.min(through.saturating_add(length));
            self.through = Some(through);
            let mut sid = matcher.start;
            if read_end == through {
                matcher.record(&mut self.winners, sid, read_end);
            }
            #[cfg(test)]
            {
                self.scanned += read_end - from;
            }
            for at in (from..read_end).rev() {
                sid = matcher.aut.next_state(
                    Anchored::No,
                    sid,
                    input.haystack()[at],
                );
                if at <= through {
                    matcher.record(&mut self.winners, sid, at);
                }
            }
        }
    }
}
