/*!
Provides direct access to a DFA implementation of Aho-Corasick.

This is a low-level API that generally only needs to be used in niche
circumstances. When possible, prefer using [`AhoCorasick`](crate::AhoCorasick)
instead of a DFA directly. Using an `DFA` directly is typically only necessary
when one needs access to the [`Automaton`] trait implementation.
*/

use alloc::{sync::Arc, vec, vec::Vec};

use crate::{
    automaton::{Automaton, ReverseMatcher},
    nfa::noncontiguous::{self, MatchOutputs, OutputID},
    util::{
        alphabet::ByteClasses,
        error::{BuildError, MatchError},
        int::{Usize, U32},
        prefilter::Prefilter,
        primitives::{IteratorIndexExt, PatternID, SmallIndex, StateID},
        search::{Anchored, MatchKind, StartKind},
        special::Special,
    },
};

/// A DFA implementation of Aho-Corasick.
///
/// When possible, prefer using [`AhoCorasick`](crate::AhoCorasick) instead of
/// this type directly. Using a `DFA` directly is typically only necessary when
/// one needs access to the [`Automaton`] trait implementation.
///
/// This DFA can only be built by first constructing a [`noncontiguous::NFA`].
/// Both [`DFA::new`] and [`Builder::build`] do this for you automatically, but
/// [`Builder::build_from_noncontiguous`] permits doing it explicitly.
///
/// A DFA provides the best possible search performance (in this crate) via two
/// mechanisms:
///
/// * All states use a dense representation for their transitions.
/// * All failure transitions are pre-computed such that they are never
/// explicitly handled at search time.
///
/// These two facts combined mean that every state transition is performed
/// using a constant number of instructions. However, this comes at
/// great cost. The memory usage of a DFA can be quite exorbitant.
/// It is potentially multiple orders of magnitude greater than a
/// [`contiguous::NFA`](crate::nfa::contiguous::NFA) for example. In exchange,
/// a DFA will typically have better search speed than a `contiguous::NFA`, but
/// not by orders of magnitude.
///
/// Unless you have a small number of patterns or memory usage is not a concern
/// and search performance is critical, a DFA is usually not the best choice.
///
/// Moreover, unlike the NFAs in this crate, it is costly for a DFA to
/// support for anchored and unanchored search configurations. Namely,
/// since failure transitions are pre-computed, supporting both anchored
/// and unanchored searches requires a duplication of the transition table,
/// making the memory usage of such a DFA ever bigger. (The NFAs in this crate
/// unconditionally support both anchored and unanchored searches because there
/// is essentially no added cost for doing so.) It is for this reason that
/// a DFA's support for anchored and unanchored searches can be configured
/// via [`Builder::start_kind`]. By default, a DFA only supports unanchored
/// searches.
///
/// # Example
///
/// This example shows how to build an `DFA` directly and use it to execute
/// [`Automaton::try_find`]:
///
/// ```
/// use aho_corasick::{
///     automaton::Automaton,
///     dfa::DFA,
///     Input, Match,
/// };
///
/// let patterns = &["b", "abc", "abcd"];
/// let haystack = "abcd";
///
/// let nfa = DFA::new(patterns).unwrap();
/// assert_eq!(
///     Some(Match::must(0, 1..2)),
///     nfa.try_find(&Input::new(haystack))?,
/// );
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// It is also possible to implement your own version of `try_find`. See the
/// [`Automaton`] documentation for an example.
#[derive(Clone)]
pub struct DFA {
    /// The DFA transition table. IDs in this table are pre-multiplied. So
    /// instead of the IDs being 0, 1, 2, 3, ..., they are 0*stride, 1*stride,
    /// 2*stride, 3*stride, ...
    trans: Vec<StateID>,
    /// The output ID for each match state, starting at state index 2.
    matches: Vec<OutputID>,
    /// Ordered matches shared with the original automaton.
    outputs: Arc<MatchOutputs>,
    /// The length of each pattern. This is used to compute the start offset
    /// of a match.
    pattern_lens: Vec<SmallIndex>,
    /// A prefilter for accelerating unanchored searches, if one exists.
    prefilter: Option<Prefilter>,
    /// The match semantics built into this DFA.
    match_kind: MatchKind,
    reverse: Option<Arc<ReverseMatcher>>,
    /// The total number of states in this DFA.
    state_len: usize,
    /// The alphabet size, or total number of equivalence classes, for this
    /// DFA. Note that the actual number of transitions in each state is
    /// stride=2^stride2, where stride is the smallest power of 2 greater than
    /// or equal to alphabet_len. We do things this way so that we can use
    /// bitshifting to go from a state ID to an index into 'matches'.
    alphabet_len: usize,
    /// The exponent with a base 2, such that stride=2^stride2. Given a state
    /// index 'i', its state identifier is 'i << stride2'. Given a state
    /// identifier 'sid', its state index is 'sid >> stride2'.
    stride2: usize,
    /// The equivalence classes for this DFA. All transitions are defined on
    /// equivalence classes and not on the 256 distinct byte values.
    byte_classes: ByteClasses,
    /// The length of the shortest pattern in this automaton.
    min_pattern_len: usize,
    /// The length of the longest pattern in this automaton.
    max_pattern_len: usize,
    /// The information required to deduce which states are "special" in this
    /// DFA.
    special: Special,
}

impl DFA {
    /// Create a new Aho-Corasick DFA using the default configuration.
    ///
    /// Use a [`Builder`] if you want to change the configuration.
    pub fn new<I, P>(patterns: I) -> Result<DFA, BuildError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<[u8]>,
    {
        DFA::builder().build(patterns)
    }

    /// A convenience method for returning a new Aho-Corasick DFA builder.
    ///
    /// This usually permits one to just import the `DFA` type.
    pub fn builder() -> Builder {
        Builder::new()
    }
}

impl DFA {
    /// A sentinel state ID indicating that a search should stop once it has
    /// entered this state. When a search stops, it returns a match if one has
    /// been found, otherwise no match. A DFA always has an actual dead state
    /// at this ID.
    ///
    /// N.B. DFAs, unlike NFAs, do not have any notion of a FAIL state.
    /// Namely, the whole point of a DFA is that the FAIL state is completely
    /// compiled away. That is, DFA construction involves pre-computing the
    /// failure transitions everywhere, such that failure transitions are no
    /// longer used at search time. This, combined with its uniformly dense
    /// representation, are the two most important factors in why it's faster
    /// than the NFAs in this crate.
    const DEAD: StateID = StateID::new_unchecked(0);

    #[inline(always)]
    fn output_id(&self, sid: StateID) -> OutputID {
        self.matches[(sid.as_usize() >> self.stride2) - 2]
    }
}

// SAFETY: 'start_state' always returns a valid state ID, 'next_state' always
// returns a valid state ID given a valid state ID. We otherwise claim that
// all other methods are correct as well.
unsafe impl Automaton for DFA {
    #[inline(always)]
    fn start_state(&self, anchored: Anchored) -> Result<StateID, MatchError> {
        // Either of the start state IDs can be DEAD, in which case, support
        // for that type of search is not provided by this DFA. Which start
        // state IDs are inactive depends on the 'StartKind' configuration at
        // DFA construction time.
        match anchored {
            Anchored::No => {
                let start = self.special.start_unanchored_id;
                if start == DFA::DEAD {
                    Err(MatchError::invalid_input_unanchored())
                } else {
                    Ok(start)
                }
            }
            Anchored::Yes => {
                let start = self.special.start_anchored_id;
                if start == DFA::DEAD {
                    Err(MatchError::invalid_input_anchored())
                } else {
                    Ok(start)
                }
            }
        }
    }

    #[inline(always)]
    fn next_state(
        &self,
        _anchored: Anchored,
        sid: StateID,
        byte: u8,
    ) -> StateID {
        let class = self.byte_classes.get(byte);
        self.trans[(sid.as_u32() + u32::from(class)).as_usize()]
    }

    #[inline(always)]
    fn is_special(&self, sid: StateID) -> bool {
        sid <= self.special.max_special_id
    }

    #[inline(always)]
    fn is_dead(&self, sid: StateID) -> bool {
        sid == DFA::DEAD
    }

    #[inline(always)]
    fn is_match(&self, sid: StateID) -> bool {
        !self.is_dead(sid) && sid <= self.special.max_match_id
    }

    #[inline(always)]
    fn is_start(&self, sid: StateID) -> bool {
        !self.is_dead(sid)
            && (sid == self.special.start_unanchored_id
                || sid == self.special.start_anchored_id)
    }

    #[inline(always)]
    fn match_kind(&self) -> MatchKind {
        self.match_kind
    }

    #[inline(always)]
    fn patterns_len(&self) -> usize {
        self.pattern_lens.len()
    }

    #[inline(always)]
    fn pattern_len(&self, pid: PatternID) -> usize {
        self.pattern_lens[pid].as_usize()
    }

    #[inline(always)]
    fn min_pattern_len(&self) -> usize {
        self.min_pattern_len
    }

    #[inline(always)]
    fn max_pattern_len(&self) -> usize {
        self.max_pattern_len
    }

    #[inline(always)]
    fn match_len(&self, sid: StateID) -> usize {
        debug_assert!(self.is_match(sid));
        self.outputs.len(self.output_id(sid)).as_usize()
    }

    #[inline(always)]
    fn match_pattern(&self, sid: StateID, index: usize) -> PatternID {
        debug_assert!(self.is_match(sid));
        self.outputs.pattern(self.output_id(sid), index)
    }

    #[inline(always)]
    fn memory_usage(&self) -> usize {
        use core::mem::size_of;

        (self.trans.len() * size_of::<u32>())
            + (self.matches.capacity() * size_of::<OutputID>())
            + self.outputs.memory_usage()
            + (self.pattern_lens.len() * size_of::<SmallIndex>())
            + self.prefilter.as_ref().map_or(0, |p| p.memory_usage())
            + self.reverse.as_ref().map_or(0, |r| r.memory_usage())
    }

    #[inline(always)]
    fn prefilter(&self) -> Option<&Prefilter> {
        self.prefilter.as_ref()
    }

    fn reverse_matcher(&self) -> Option<&ReverseMatcher> {
        self.reverse.as_deref()
    }
}

impl core::fmt::Debug for DFA {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        use crate::{
            automaton::{fmt_state_indicator, sparse_transitions},
            util::debug::DebugByte,
        };

        writeln!(f, "dfa::DFA(")?;
        for index in 0..self.state_len {
            let sid = StateID::new_unchecked(index << self.stride2);
            // While we do currently include the FAIL state in the transition
            // table (to simplify construction), it is never actually used. It
            // poses problems with the code below because it gets treated as
            // a match state incidentally when it is, of course, not. So we
            // special case it. The fail state is always the first state after
            // the dead state.
            //
            // If the construction is changed to remove the fail state (it
            // probably should be), then this special case should be updated.
            if index == 1 {
                writeln!(f, "F {:06}:", sid.as_usize())?;
                continue;
            }
            fmt_state_indicator(f, self, sid)?;
            write!(f, "{:06}: ", sid.as_usize())?;

            let it = (0..self.byte_classes.alphabet_len()).map(|class| {
                (class.as_u8(), self.trans[sid.as_usize() + class])
            });
            for (i, (start, end, next)) in sparse_transitions(it).enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                if start == end {
                    write!(
                        f,
                        "{:?} => {:?}",
                        DebugByte(start),
                        next.as_usize()
                    )?;
                } else {
                    write!(
                        f,
                        "{:?}-{:?} => {:?}",
                        DebugByte(start),
                        DebugByte(end),
                        next.as_usize()
                    )?;
                }
            }
            write!(f, "\n")?;
            if self.is_match(sid) {
                write!(f, " matches: ")?;
                for (i, pid) in
                    self.outputs.iter(self.output_id(sid)).enumerate()
                {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", pid.as_usize())?;
                }
                write!(f, "\n")?;
            }
        }
        writeln!(f, "match kind: {:?}", self.match_kind)?;
        writeln!(f, "prefilter: {:?}", self.prefilter.is_some())?;
        writeln!(f, "state length: {:?}", self.state_len)?;
        writeln!(f, "pattern length: {:?}", self.patterns_len())?;
        writeln!(f, "shortest pattern length: {:?}", self.min_pattern_len)?;
        writeln!(f, "longest pattern length: {:?}", self.max_pattern_len)?;
        writeln!(f, "alphabet length: {:?}", self.alphabet_len)?;
        writeln!(f, "stride: {:?}", 1 << self.stride2)?;
        writeln!(f, "byte classes: {:?}", self.byte_classes)?;
        writeln!(f, "memory usage: {:?}", self.memory_usage())?;
        writeln!(f, ")")?;
        Ok(())
    }
}

/// A builder for configuring an Aho-Corasick DFA.
///
/// This builder has a subset of the options available to a
/// [`AhoCorasickBuilder`](crate::AhoCorasickBuilder). Of the shared options,
/// their behavior is identical.
#[derive(Clone, Debug)]
pub struct Builder {
    noncontiguous: noncontiguous::Builder,
    start_kind: StartKind,
    byte_classes: bool,
}

impl Default for Builder {
    fn default() -> Builder {
        Builder {
            noncontiguous: noncontiguous::Builder::new(),
            start_kind: StartKind::Unanchored,
            byte_classes: true,
        }
    }
}

impl Builder {
    /// Create a new builder for configuring an Aho-Corasick DFA.
    pub fn new() -> Builder {
        Builder::default()
    }

    /// Build an Aho-Corasick DFA from the given iterator of patterns.
    ///
    /// A builder may be reused to create more DFAs.
    pub fn build<I, P>(&self, patterns: I) -> Result<DFA, BuildError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<[u8]>,
    {
        let nnfa = if self.start_kind == StartKind::Anchored {
            self.noncontiguous.clone().prefilter(false).build(patterns)?
        } else {
            self.noncontiguous.build(patterns)?
        };
        self.build_from_noncontiguous(&nnfa)
    }

    /// Build an Aho-Corasick DFA from the given noncontiguous NFA.
    ///
    /// Note that when this method is used, only the `start_kind` and
    /// `byte_classes` settings on this builder are respected. The other
    /// settings only apply to the initial construction of the Aho-Corasick
    /// automaton. Since using this method requires that initial construction
    /// has already completed, all settings impacting only initial construction
    /// are no longer relevant.
    pub fn build_from_noncontiguous(
        &self,
        nnfa: &noncontiguous::NFA,
    ) -> Result<DFA, BuildError> {
        debug!("building DFA");
        let byte_classes = self.classes(nnfa);
        let state_len = self.state_len(nnfa);
        let (trans_len, _) = transition_table_size(
            state_len,
            byte_classes.stride(),
            isize::MAX as usize,
        )?;
        let remap = StateMapping {
            both: self.start_kind == StartKind::Both,
            start_u: nnfa.special().start_unanchored_id,
            start_a: nnfa.special().start_anchored_id,
            stride2: byte_classes.stride2(),
        };
        let match_id = remap.id(nnfa.special().max_match_id, Anchored::Yes);
        let mut dfa = DFA {
            trans: vec![DFA::DEAD; trans_len],
            matches: vec![
                OutputID::NONE;
                (match_id.as_usize() >> remap.stride2) - 1
            ],
            outputs: Arc::clone(nnfa.match_outputs()),
            pattern_lens: nnfa.pattern_lens_raw().to_vec(),
            // A candidate search skips ahead, so it cannot accelerate a
            // DFA whose only valid match starts at the input's beginning.
            prefilter: if self.start_kind == StartKind::Anchored {
                None
            } else {
                nnfa.prefilter().cloned()
            },
            match_kind: nnfa.match_kind(),
            reverse: nnfa.reverse(),
            state_len,
            alphabet_len: byte_classes.alphabet_len(),
            stride2: remap.stride2,
            byte_classes,
            min_pattern_len: nnfa.min_pattern_len(),
            max_pattern_len: nnfa.max_pattern_len(),
            special: Special::zero(),
        };
        dfa.special.max_match_id = match_id;
        dfa.special.start_unanchored_id =
            if self.start_kind == StartKind::Anchored {
                DFA::DEAD
            } else {
                remap.id(remap.start_u, Anchored::No)
            };
        dfa.special.start_anchored_id =
            if self.start_kind == StartKind::Unanchored {
                DFA::DEAD
            } else {
                remap.id(remap.start_a, Anchored::Yes)
            };
        dfa.special.max_special_id = if dfa.prefilter.is_some() {
            // Start states are adjacent, with the anchored one last. The
            // range may include an unused row in a single-mode DFA.
            remap.id(remap.start_a, Anchored::Yes)
        } else {
            match_id
        };
        for (old, state) in nnfa.states().iter().with_state_ids() {
            if !state.is_match() {
                continue;
            }
            for anchored in [Anchored::No, Anchored::Yes] {
                if (old == remap.start_u && anchored == Anchored::Yes)
                    || (old == remap.start_a && anchored == Anchored::No)
                {
                    continue;
                }
                let new = remap.id(old, anchored);
                dfa.matches[(new.as_usize() >> remap.stride2) - 2] =
                    state.outputs();
            }
        }
        if self.start_kind != StartKind::Anchored {
            finish_unanchored(nnfa, &remap, &mut dfa);
        }
        if self.start_kind != StartKind::Unanchored {
            for (sid, _) in nnfa.states().iter().with_state_ids() {
                if sid != noncontiguous::NFA::DEAD
                    && sid != noncontiguous::NFA::FAIL
                    && sid != remap.start_u
                {
                    write_direct(nnfa, &remap, &mut dfa, sid, Anchored::Yes);
                }
            }
        }
        debug!(
            "DFA built, <states: {:?}, size: {:?}, \
             alphabet len: {:?}, stride: {:?}>",
            dfa.state_len,
            dfa.memory_usage(),
            dfa.byte_classes.alphabet_len(),
            dfa.byte_classes.stride(),
        );
        Ok(dfa)
    }

    /// Check the actual transition table layout without allocating it.
    /// Used before attempting an automatic DFA conversion.
    pub(crate) fn estimated_transition_bytes(
        &self,
        nnfa: &noncontiguous::NFA,
    ) -> Result<usize, BuildError> {
        transition_table_size(
            self.state_len(nnfa),
            self.classes(nnfa).stride(),
            isize::MAX as usize,
        )
        .map(|(_, bytes)| bytes)
    }

    fn classes(&self, nnfa: &noncontiguous::NFA) -> ByteClasses {
        if self.byte_classes {
            nnfa.byte_classes().clone()
        } else {
            ByteClasses::singletons()
        }
    }

    fn state_len(&self, nnfa: &noncontiguous::NFA) -> usize {
        let len = nnfa.states().len();
        if self.start_kind == StartKind::Both {
            // Reuse DEAD, FAIL and the two starts. NFA IDs leave at least
            // one unused high bit, so doubling this count fits usize.
            len + (len - 4)
        } else {
            len
        }
    }

    /// Set the desired match semantics.
    ///
    /// This only applies when using [`Builder::build`] and not
    /// [`Builder::build_from_noncontiguous`].
    ///
    /// See
    /// [`AhoCorasickBuilder::match_kind`](crate::AhoCorasickBuilder::match_kind)
    /// for more documentation and examples.
    pub fn match_kind(&mut self, kind: MatchKind) -> &mut Builder {
        self.noncontiguous.match_kind(kind);
        self
    }

    /// Enable ASCII-aware case insensitive matching.
    ///
    /// This only applies when using [`Builder::build`] and not
    /// [`Builder::build_from_noncontiguous`].
    ///
    /// See
    /// [`AhoCorasickBuilder::ascii_case_insensitive`](crate::AhoCorasickBuilder::ascii_case_insensitive)
    /// for more documentation and examples.
    pub fn ascii_case_insensitive(&mut self, yes: bool) -> &mut Builder {
        self.noncontiguous.ascii_case_insensitive(yes);
        self
    }

    /// Enable heuristic prefilter optimizations for unanchored searches.
    ///
    /// An anchored-only DFA does not construct a prefilter.
    ///
    /// This only applies when using [`Builder::build`] and not
    /// [`Builder::build_from_noncontiguous`].
    ///
    /// See
    /// [`AhoCorasickBuilder::prefilter`](crate::AhoCorasickBuilder::prefilter)
    /// for more documentation and examples.
    pub fn prefilter(&mut self, yes: bool) -> &mut Builder {
        self.noncontiguous.prefilter(yes);
        self
    }

    /// Sets the starting state configuration for the automaton.
    ///
    /// See
    /// [`AhoCorasickBuilder::start_kind`](crate::AhoCorasickBuilder::start_kind)
    /// for more documentation and examples.
    pub fn start_kind(&mut self, kind: StartKind) -> &mut Builder {
        self.start_kind = kind;
        self
    }

    /// A debug setting for whether to attempt to shrink the size of the
    /// automaton's alphabet or not.
    ///
    /// This should never be enabled unless you're debugging an automaton.
    /// Namely, disabling byte classes makes transitions easier to reason
    /// about, since they use the actual bytes instead of equivalence classes.
    /// Disabling this confers no performance benefit at search time.
    ///
    /// See
    /// [`AhoCorasickBuilder::byte_classes`](crate::AhoCorasickBuilder::byte_classes)
    /// for more documentation and examples.
    pub fn byte_classes(&mut self, yes: bool) -> &mut Builder {
        self.byte_classes = yes;
        self
    }
}

/// Validate both the transition count and the target's Vec layout limit
/// before allocation. Keep the allocation limit injectable for small tests
/// of the 32-bit capacity boundary on a 64-bit host.
fn transition_table_size(
    state_len: usize,
    stride: usize,
    alloc_max: usize,
) -> Result<(usize, usize), BuildError> {
    let overflow = || {
        BuildError::state_id_overflow(
            StateID::MAX.as_u64(),
            usize::MAX.as_u64(),
        )
    };
    let trans_len = state_len.checked_mul(stride).ok_or_else(overflow)?;
    let last = trans_len.checked_sub(stride).ok_or_else(overflow)?;
    StateID::new(last).map_err(|e| {
        BuildError::state_id_overflow(StateID::MAX.as_u64(), e.attempted())
    })?;
    let bytes = trans_len.checked_mul(StateID::SIZE).ok_or_else(overflow)?;
    if bytes > alloc_max {
        return Err(BuildError::state_id_overflow(
            (alloc_max / StateID::SIZE).as_u64(),
            trans_len.as_u64(),
        ));
    }
    Ok((trans_len, bytes))
}

/// Interleave anchored and unanchored copies while preserving the ordering
/// of the match and start ranges. The start states are adjacent in the NFA.
struct StateMapping {
    both: bool,
    start_u: StateID,
    start_a: StateID,
    stride2: usize,
}

impl StateMapping {
    fn id(&self, old: StateID, anchored: Anchored) -> StateID {
        let i = old.as_usize();
        let index = if !self.both || i < 2 {
            i
        } else if old == self.start_u {
            2 * i - 2
        } else if old == self.start_a {
            2 * i - 3
        } else {
            let shared = if old < self.start_u { 2 } else { 4 };
            2 * i - shared + usize::from(anchored.is_anchored())
        };
        StateID::new_unchecked(index << self.stride2)
    }
}

/// Complete each unanchored row only after its failure row has been resolved.
/// The failure links decrease trie depth, but the NFA's special-state shuffle
/// means they need not decrease state IDs.
fn finish_unanchored(
    nnfa: &noncontiguous::NFA,
    remap: &StateMapping,
    dfa: &mut DFA,
) {
    let mut complete = vec![false; nnfa.states().len()];
    complete[noncontiguous::NFA::DEAD] = true;
    complete[noncontiguous::NFA::FAIL] = true;
    complete[remap.start_a] = true;
    let mut pending = Vec::new();
    for (sid, _) in nnfa.states().iter().with_state_ids() {
        let mut next = sid;
        while !complete[next] {
            pending.push(next);
            if next == remap.start_u {
                break;
            }
            next = nnfa.states()[next.as_usize()].fail();
        }
        while let Some(sid) = pending.pop() {
            if sid != remap.start_u {
                let fail = nnfa.states()[sid.as_usize()].fail();
                let src = remap.id(fail, Anchored::No).as_usize();
                let dst = remap.id(sid, Anchored::No).as_usize();
                dfa.trans.copy_within(src..src + dfa.alphabet_len, dst);
            }
            write_direct(nnfa, remap, dfa, sid, Anchored::No);
            complete[sid] = true;
        }
    }
}

/// Override a row's default transitions with its explicitly defined trie
/// edges. Implicit transitions already contain the failure row's action, or
/// DEAD for anchored searches. No scan of absent byte values is needed.
fn write_direct(
    nnfa: &noncontiguous::NFA,
    remap: &StateMapping,
    dfa: &mut DFA,
    sid: StateID,
    anchored: Anchored,
) {
    let start = remap.id(sid, anchored).as_usize();
    for t in nnfa.iter_trans(sid) {
        if t.next() != noncontiguous::NFA::FAIL {
            let class = usize::from(dfa.byte_classes.get(t.byte()));
            dfa.trans[start + class] = remap.id(t.next(), anchored);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{nfa::contiguous, Input, Match};
    use alloc::collections::{BTreeSet, VecDeque};

    #[test]
    fn state_build_dfa_size_limits() {
        let max32 = i32::MAX as usize;
        assert!(transition_table_size(usize::MAX / 256 + 1, 256, usize::MAX)
            .is_err());
        assert!(transition_table_size((1 << 24) + 4, 256, max32).is_err());
        assert!(transition_table_size(1 << 21, 256, max32).is_err());
        let states = (1 << 21) - 1;
        assert_eq!(
            (states * 256, states * 256 * StateID::SIZE),
            transition_table_size(states, 256, max32).unwrap(),
        );
    }

    #[test]
    fn state_build_dfa_matches_nfa_on_every_reachable_transition() {
        for kind in [
            MatchKind::Standard,
            MatchKind::LeftmostFirst,
            MatchKind::LeftmostLongest,
        ] {
            for ascii_case in [false, true] {
                for patterns in [
                    [b"aab".as_slice(), b"A", b"baa", b"ba", b"BAa"],
                    [b"aab".as_slice(), b"", b"baa", b"ba", b""],
                ] {
                    let nfa = noncontiguous::NFA::builder()
                        .prefilter(false)
                        .ascii_case_insensitive(ascii_case)
                        .match_kind(kind)
                        .build(patterns)
                        .unwrap();
                    for classes in [false, true] {
                        for start in [
                            StartKind::Unanchored,
                            StartKind::Anchored,
                            StartKind::Both,
                        ] {
                            let dfa = Builder::new()
                                .start_kind(start)
                                .byte_classes(classes)
                                .build_from_noncontiguous(&nfa)
                                .unwrap();
                            for anchored in [Anchored::No, Anchored::Yes] {
                                let result = dfa.start_state(anchored);
                                let supported = match (start, anchored) {
                                    (StartKind::Unanchored, Anchored::Yes)
                                    | (StartKind::Anchored, Anchored::No) => {
                                        false
                                    }
                                    _ => true,
                                };
                                assert_eq!(supported, result.is_ok());
                                if !supported {
                                    continue;
                                }
                                let sid = result.unwrap();
                                assert!(dfa.is_start(sid));
                                let mut seen = BTreeSet::new();
                                let mut queue = VecDeque::new();
                                queue.push_back((
                                    nfa.start_state(anchored).unwrap(),
                                    sid,
                                ));
                                while let Some((a, b)) = queue.pop_front() {
                                    if !seen.insert((a, b)) {
                                        continue;
                                    }
                                    assert_eq!(nfa.is_dead(a), dfa.is_dead(b));
                                    assert_eq!(
                                        nfa.is_start(a),
                                        dfa.is_start(b)
                                    );
                                    assert_eq!(
                                        nfa.is_match(a),
                                        dfa.is_match(b)
                                    );
                                    if nfa.is_match(a) {
                                        assert_eq!(
                                            nfa.match_len(a),
                                            dfa.match_len(b)
                                        );
                                        for i in 0..nfa.match_len(a) {
                                            assert_eq!(
                                                nfa.match_pattern(a, i),
                                                dfa.match_pattern(b, i)
                                            );
                                        }
                                    }
                                    for byte in 0..=255 {
                                        let pair = (
                                            nfa.next_state(anchored, a, byte),
                                            dfa.next_state(anchored, b, byte),
                                        );
                                        if !seen.contains(&pair) {
                                            queue.push_back(pair);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn state_build_dfa_long_failure_rows_and_anchored_prefilter() {
        let mut pattern = vec![b'a'; 4096];
        pattern.push(b'b');
        let nfa = noncontiguous::NFA::new([&pattern]).unwrap();
        assert_eq!(cfg!(feature = "perf-literal"), nfa.prefilter().is_some(),);
        let builder = Builder::new();
        let dfa = builder.build_from_noncontiguous(&nfa).unwrap();
        let bytes = builder.estimated_transition_bytes(&nfa).unwrap();
        assert_eq!(bytes, dfa.trans.len() * StateID::SIZE);
        let start = dfa.start_state(Anchored::No).unwrap();
        let mut sid = start;
        for _ in 0..4096 {
            sid = dfa.next_state(Anchored::No, sid, b'a');
            assert_eq!(start, dfa.next_state(Anchored::No, sid, b'x'));
        }
        assert!(dfa.is_match(dfa.next_state(Anchored::No, sid, b'b')));
        let anchored = Builder::new()
            .start_kind(StartKind::Anchored)
            .build_from_noncontiguous(&nfa)
            .unwrap();
        assert!(anchored.prefilter().is_none());
        let start = anchored.start_state(Anchored::Yes).unwrap();
        let dead = anchored.next_state(Anchored::Yes, start, b'x');
        assert!(anchored.is_dead(dead));
        assert!(!anchored.is_start(dead));

        let mut builder = Builder::new();
        builder.start_kind(StartKind::Anchored).prefilter(true);
        assert!(builder.build([&pattern]).unwrap().prefilter().is_none());
        builder.start_kind(StartKind::Unanchored);
        assert_eq!(
            cfg!(feature = "perf-literal"),
            builder.build([&pattern]).unwrap().prefilter().is_some(),
        );
    }

    #[test]
    fn state_build_leftmost_empty_does_not_restart() {
        for kind in [MatchKind::LeftmostFirst, MatchKind::LeftmostLongest] {
            let nfa = noncontiguous::NFA::builder()
                .match_kind(kind)
                .prefilter(false)
                .build(["ab", ""])
                .unwrap();
            let cnfa = contiguous::NFA::builder()
                .build_from_noncontiguous(&nfa)
                .unwrap();
            let dfa = Builder::new().build_from_noncontiguous(&nfa).unwrap();
            for machine in [&nfa as &dyn Automaton, &cnfa, &dfa] {
                assert_eq!(
                    Some(Match::must(1, 0..0)),
                    machine.try_find(&Input::new("aab")).unwrap()
                );
                assert_eq!(
                    Some(Match::must(0, 0..2)),
                    machine.try_find(&Input::new("ab")).unwrap()
                );
            }
        }
    }
}
