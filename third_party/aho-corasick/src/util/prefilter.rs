use core::{
    cmp,
    fmt::Debug,
    panic::{RefUnwindSafe, UnwindSafe},
    u8,
};

use alloc::{sync::Arc, vec};

#[cfg(all(feature = "std", feature = "perf-literal"))]
use alloc::vec::Vec;

use crate::{
    packed,
    util::{
        alphabet::ByteSet,
        search::{Match, MatchKind, Span},
    },
};

/// A prefilter for accelerating a search.
///
/// This crate uses prefilters in the core search implementations to accelerate
/// common cases. They typically only apply to cases where there are a small
/// number of patterns (less than 100 or so), but when they do, thoughput can
/// be boosted considerably, perhaps by an order of magnitude. When a prefilter
/// is active, it is used whenever a search enters an automaton's start state.
///
/// Currently, prefilters cannot be constructed by
/// callers. A `Prefilter` can only be accessed via the
/// [`Automaton::prefilter`](crate::automaton::Automaton::prefilter)
/// method and used to execute a search. In other words, a prefilter can be
/// used to optimize your own search implementation if necessary, but cannot do
/// much else. If you have a use case for more APIs, please submit an issue.
#[derive(Clone, Debug)]
pub struct Prefilter {
    finder: Arc<dyn PrefilterI>,
    memory_usage: usize,
}

impl Prefilter {
    /// Execute a search in the haystack within the span given. If a match or
    /// a possible match is returned, then it is guaranteed to occur within
    /// the bounds of the span.
    ///
    /// If the span provided is invalid for the given haystack, then behavior
    /// is unspecified.
    #[inline]
    pub fn find_in(&self, haystack: &[u8], span: Span) -> Candidate {
        self.find_in_with(&mut PrefilterState::default(), haystack, span)
    }

    /// Reuse scan results while searching one haystack with this prefilter.
    /// Consecutive calls with the same state must not move the span's start
    /// backwards. Do not share the state between prefilters or haystacks.
    #[inline]
    pub(crate) fn find_in_with(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        self.finder.find_in(state, haystack, span)
    }

    #[inline]
    pub(crate) fn memory_usage(&self) -> usize {
        self.memory_usage
    }
}

/// Data cached by a prefilter during a single search.
#[derive(Clone, Debug, Default)]
pub(crate) struct PrefilterState {
    #[cfg(feature = "perf-literal")]
    next_rare: Option<RareHit>,
}

#[cfg(feature = "perf-literal")]
#[derive(Clone, Copy, Debug)]
struct RareHit {
    at: usize,
    offset: RareByteOffset,
}

#[cfg(feature = "perf-literal")]
impl PrefilterState {
    #[inline]
    fn find_rare(
        &mut self,
        span: Span,
        scan: impl FnOnce() -> Option<RareHit>,
    ) -> Candidate {
        // If the preceding scan's first rare byte is still in the current
        // span, it is also the first rare byte in this span. Reuse the byte,
        // not the candidate, since the candidate is clamped to span.start.
        let hit = match self.next_rare {
            Some(hit) if span.start <= hit.at && hit.at < span.end => {
                Some(hit)
            }
            _ => {
                self.next_rare = scan();
                self.next_rare
            }
        };
        hit.map_or(Candidate::None, |hit| {
            Candidate::PossibleStartOfMatch(cmp::max(
                span.start,
                hit.at.saturating_sub(usize::from(hit.offset.max)),
            ))
        })
    }
}

/// A candidate is the result of running a prefilter on a haystack at a
/// particular position.
///
/// The result is either no match, a confirmed match or a possible match.
///
/// When no match is returned, the prefilter is guaranteeing that no possible
/// match can be found in the haystack, and the caller may trust this. That is,
/// all correct prefilters must never report false negatives.
///
/// In some cases, a prefilter can confirm a match very quickly, in which case,
/// the caller may use this to stop what it's doing and report the match. In
/// this case, prefilter implementations must never report a false positive.
/// In other cases, the prefilter can only report a potential match, in which
/// case the callers must attempt to confirm the match. In this case, prefilter
/// implementations are permitted to return false positives.
#[derive(Clone, Debug)]
pub enum Candidate {
    /// No match was found. Since false negatives are not possible, this means
    /// the search can quit as it is guaranteed not to find another match.
    None,
    /// A confirmed match was found. Callers do not need to confirm it.
    Match(Match),
    /// The start of a possible match was found. Callers must confirm it before
    /// reporting it as a match.
    PossibleStartOfMatch(usize),
}

impl Candidate {
    /// Convert this candidate into an option. This is useful when callers
    /// do not distinguish between true positives and false positives (i.e.,
    /// the caller must always confirm the match).
    pub fn into_option(self) -> Option<usize> {
        match self {
            Candidate::None => None,
            Candidate::Match(ref m) => Some(m.start()),
            Candidate::PossibleStartOfMatch(start) => Some(start),
        }
    }
}

/// A prefilter describes the behavior of fast literal scanners for quickly
/// skipping past bytes in the haystack that we know cannot possibly
/// participate in a match.
trait PrefilterI:
    Send + Sync + RefUnwindSafe + UnwindSafe + Debug + 'static
{
    /// Returns the next possible match candidate. This may yield false
    /// positives, so callers must confirm a match starting at the position
    /// returned. This, however, must never produce false negatives. That is,
    /// this must, at minimum, return the starting position of the next match
    /// in the given haystack after or at the given position.
    fn find_in(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate;
}

impl<P: PrefilterI + ?Sized> PrefilterI for Arc<P> {
    #[inline(always)]
    fn find_in(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        (**self).find_in(state, haystack, span)
    }
}

/// A builder for constructing the best possible prefilter. When constructed,
/// this builder will heuristically select the best prefilter it can build,
/// if any, and discard the rest.
#[derive(Debug)]
pub(crate) struct Builder {
    ascii_case_insensitive: bool,
    start_bytes: StartBytesBuilder,
    rare_bytes: RareBytesBuilder,
    #[cfg(all(feature = "std", feature = "perf-literal"))]
    memmem: MemmemBuilder,
    packed: Option<packed::Builder>,
    // If we run across a condition that suggests we shouldn't use a prefilter
    // at all (like an empty pattern), then disable prefilters entirely.
    enabled: bool,
}

impl Builder {
    /// Create a new builder for constructing the best possible prefilter.
    pub(crate) fn new(kind: MatchKind) -> Builder {
        let pbuilder = kind
            .as_packed()
            .map(|kind| packed::Config::new().match_kind(kind).builder());
        Builder {
            ascii_case_insensitive: false,
            start_bytes: StartBytesBuilder::new(),
            rare_bytes: RareBytesBuilder::new(),
            #[cfg(all(feature = "std", feature = "perf-literal"))]
            memmem: MemmemBuilder::default(),
            packed: pbuilder,
            enabled: true,
        }
    }

    /// Enable ASCII case insensitivity. When set, byte strings added to this
    /// builder will be interpreted without respect to ASCII case.
    pub(crate) fn ascii_case_insensitive(mut self, yes: bool) -> Builder {
        self.ascii_case_insensitive = yes;
        self.start_bytes = self.start_bytes.ascii_case_insensitive(yes);
        self.rare_bytes = self.rare_bytes.ascii_case_insensitive(yes);
        self
    }

    /// Return a prefilter suitable for quickly finding potential matches.
    ///
    /// All patterns added to an Aho-Corasick automaton should be added to this
    /// builder before attempting to construct the prefilter.
    pub(crate) fn build(&self) -> Option<Prefilter> {
        self.build_with_packed(|builder| {
            let searcher = builder.build()?;
            let memory_usage = searcher.memory_usage();
            debug!(
                "using packed prefilter (len: {}, minimum pattern len: {}, \
                 memory usage: {})",
                builder.len(),
                builder.minimum_len(),
                memory_usage,
            );
            Some(Prefilter {
                finder: Arc::new(Packed(searcher)),
                memory_usage,
            })
        })
    }

    fn build_with_packed(
        &self,
        build_packed: impl FnOnce(&packed::Builder) -> Option<Prefilter>,
    ) -> Option<Prefilter> {
        if !self.enabled {
            debug!("prefilter not enabled, skipping");
            return None;
        }
        // If we only have one pattern, then deferring to memmem is always
        // the best choice. This is kind of a weird case, because, well, why
        // use Aho-Corasick if you only have one pattern? But maybe you don't
        // know exactly how many patterns you'll get up front, and you need to
        // support the option of multiple patterns. So instead of relying on
        // the caller to branch and use memmem explicitly, we just do it for
        // them.
        #[cfg(all(feature = "std", feature = "perf-literal"))]
        if !self.ascii_case_insensitive {
            if let Some(pre) = self.memmem.build() {
                debug!("using memmem prefilter");
                return Some(pre);
            }
        }
        let (start, rare) =
            (self.start_bytes.is_available(), self.rare_bytes.is_available());
        if !self.ascii_case_insensitive {
            if let Some(builder) = &self.packed {
                // Small sets with three bytes per available filter can be
                // faster with packed search. If packed turns out to be
                // unavailable, keep the best byte filter instead.
                let prefer_packed = (!start && !rare)
                    || (builder.len() <= 16
                        && builder.minimum_len() >= 2
                        && (!start || self.start_bytes.count == 3)
                        && (!rare || self.rare_bytes.count == 3));
                if prefer_packed {
                    if let Some(pre) = build_packed(builder) {
                        return Some(pre);
                    }
                }
            }
        }

        // The starting-byte prefilter has less overhead, so prefer it if it
        // scans for fewer bytes or its frequency rank is close to rare's.
        let prefer_start = start
            && (!rare
                || self.start_bytes.count < self.rare_bytes.count
                || self.start_bytes.rank_sum <= self.rare_bytes.rank_sum + 50);
        if prefer_start {
            debug!("using start byte prefilter");
            self.start_bytes.build()
        } else if rare {
            debug!("using rare byte prefilter");
            self.rare_bytes.build()
        } else {
            debug!("no prefilter available");
            None
        }
    }

    /// Add a literal string to this prefilter builder.
    pub(crate) fn add(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            self.enabled = false;
        }
        if !self.enabled {
            return;
        }
        if cfg!(feature = "perf-literal") {
            self.start_bytes.add(bytes);
            self.rare_bytes.add(bytes);
        }
        if !self.ascii_case_insensitive {
            #[cfg(all(feature = "std", feature = "perf-literal"))]
            self.memmem.add(bytes);
            if let Some(ref mut pbuilder) = self.packed {
                pbuilder.add(bytes);
            }
        }
    }
}

/// A type that wraps a packed searcher and implements the `Prefilter`
/// interface.
#[derive(Clone, Debug)]
struct Packed(packed::Searcher);

impl PrefilterI for Packed {
    fn find_in(
        &self,
        _state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        self.0
            .find_in(haystack, span)
            .map_or(Candidate::None, Candidate::Match)
    }
}

/// A builder for constructing a prefilter that uses memmem.
#[cfg(all(feature = "std", feature = "perf-literal"))]
#[derive(Debug, Default)]
struct MemmemBuilder {
    /// The number of patterns that have been added.
    count: usize,
    /// The singular pattern to search for. This is only set when count==1.
    one: Option<Vec<u8>>,
}

#[cfg(all(feature = "std", feature = "perf-literal"))]
impl MemmemBuilder {
    fn build(&self) -> Option<Prefilter> {
        let pattern = self.one.as_ref()?;
        assert_eq!(1, self.count);
        let finder = Arc::new(Memmem(
            memchr::memmem::Finder::new(pattern).into_owned(),
        ));
        Some(Prefilter { finder, memory_usage: pattern.len() })
    }

    fn add(&mut self, bytes: &[u8]) {
        self.count += 1;
        if self.count == 1 {
            self.one = Some(bytes.to_vec());
        } else {
            self.one = None;
        }
    }
}

/// A type that wraps a SIMD accelerated single substring search from the
/// `memchr` crate for use as a prefilter.
///
/// Currently, this prefilter is only active for Aho-Corasick searchers with
/// a single pattern. In theory, this could be extended to support searchers
/// that have a common prefix of more than one byte (for one byte, we would use
/// memchr), but it's not clear if it's worth it or not.
///
/// Also, unfortunately, this currently also requires the 'std' feature to
/// be enabled. That's because memchr doesn't have a no-std-but-with-alloc
/// mode, and so APIs like Finder::into_owned aren't available when 'std' is
/// disabled. But there should be an 'alloc' feature that brings in APIs like
/// Finder::into_owned but doesn't use std-only features like runtime CPU
/// feature detection.
#[cfg(all(feature = "std", feature = "perf-literal"))]
#[derive(Clone, Debug)]
struct Memmem(memchr::memmem::Finder<'static>);

#[cfg(all(feature = "std", feature = "perf-literal"))]
impl PrefilterI for Memmem {
    fn find_in(
        &self,
        _state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        use crate::util::primitives::PatternID;

        self.0.find(&haystack[span]).map_or(Candidate::None, |i| {
            let start = span.start + i;
            let end = start + self.0.needle().len();
            // N.B. We can declare a match and use a fixed pattern ID here
            // because a Memmem prefilter is only ever created for searchers
            // with exactly one pattern. Thus, every match is always a match
            // and it is always for the first and only pattern.
            Candidate::Match(Match::new(PatternID::ZERO, start..end))
        })
    }
}

/// A builder for constructing a rare byte prefilter.
///
/// A rare byte prefilter attempts to pick out a small set of rare bytes that
/// occurr in the patterns, and then quickly scan to matches of those rare
/// bytes.
#[derive(Clone, Debug)]
struct RareBytesBuilder {
    /// Whether this prefilter should account for ASCII case insensitivity or
    /// not.
    ascii_case_insensitive: bool,
    /// A set of rare bytes, indexed by byte value.
    rare_set: ByteSet,
    /// A set of byte offsets associated with bytes in a pattern. An entry
    /// corresponds to a particular bytes (its index) and is only non-zero if
    /// the byte occurred at an offset greater than 0 in at least one pattern.
    ///
    /// If a byte's offset is not representable in 8 bits, then the rare bytes
    /// prefilter becomes inert.
    byte_offsets: RareByteOffsets,
    /// Whether this is available as a prefilter or not. This can be set to
    /// false during construction if a condition is seen that invalidates the
    /// use of the rare-byte prefilter.
    available: bool,
    /// The number of bytes set to an active value in `byte_offsets`.
    count: usize,
    /// The sum of frequency ranks for the rare bytes detected. This is
    /// intended to give a heuristic notion of how rare the bytes are.
    rank_sum: u16,
}

/// A set of byte offsets, keyed by byte.
#[derive(Clone, Copy)]
struct RareByteOffsets {
    /// Each entry corresponds to the maximum offset of the corresponding
    /// byte across all patterns seen.
    set: [RareByteOffset; 256],
}

impl RareByteOffsets {
    /// Create a new empty set of rare byte offsets.
    pub(crate) fn empty() -> RareByteOffsets {
        RareByteOffsets { set: [RareByteOffset::default(); 256] }
    }

    /// Add the given offset for the given byte to this set. If the offset is
    /// greater than the existing offset, then it overwrites the previous
    /// value and returns false. If there is no previous value set, then this
    /// sets it and returns true.
    pub(crate) fn set(&mut self, byte: u8, off: RareByteOffset) {
        self.set[byte as usize].max =
            cmp::max(self.set[byte as usize].max, off.max);
    }
}

impl core::fmt::Debug for RareByteOffsets {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut offsets = vec![];
        for off in self.set.iter() {
            if off.max > 0 {
                offsets.push(off);
            }
        }
        f.debug_struct("RareByteOffsets").field("set", &offsets).finish()
    }
}

/// Offsets associated with an occurrence of a "rare" byte in any of the
/// patterns used to construct a single Aho-Corasick automaton.
#[derive(Clone, Copy, Debug)]
struct RareByteOffset {
    /// The maximum offset at which a particular byte occurs from the start
    /// of any pattern. This is used as a shift amount. That is, when an
    /// occurrence of this byte is found, the candidate position reported by
    /// the prefilter is `position_of_byte - max`, such that the automaton
    /// will begin its search at a position that is guaranteed to observe a
    /// match.
    ///
    /// Using a `u8` here means that if we ever see a pattern that's longer
    /// than 255 bytes, then the entire rare byte prefilter is disabled.
    max: u8,
}

impl Default for RareByteOffset {
    fn default() -> RareByteOffset {
        RareByteOffset { max: 0 }
    }
}

impl RareByteOffset {
    /// Create a new rare byte offset. If the given offset is too big, then
    /// None is returned. In that case, callers should render the rare bytes
    /// prefilter inert.
    fn new(max: usize) -> Option<RareByteOffset> {
        if max > u8::MAX as usize {
            None
        } else {
            Some(RareByteOffset { max: max as u8 })
        }
    }
}

impl RareBytesBuilder {
    fn is_available(&self) -> bool {
        cfg!(feature = "perf-literal")
            && self.available
            && 0 < self.count
            && self.count <= 3
    }

    /// Create a new builder for constructing a rare byte prefilter.
    fn new() -> RareBytesBuilder {
        RareBytesBuilder {
            ascii_case_insensitive: false,
            rare_set: ByteSet::empty(),
            byte_offsets: RareByteOffsets::empty(),
            available: true,
            count: 0,
            rank_sum: 0,
        }
    }

    /// Enable ASCII case insensitivity. When set, byte strings added to this
    /// builder will be interpreted without respect to ASCII case.
    fn ascii_case_insensitive(mut self, yes: bool) -> RareBytesBuilder {
        self.ascii_case_insensitive = yes;
        self
    }

    /// Build the rare bytes prefilter.
    ///
    /// If there are more than 3 distinct rare bytes found, or if heuristics
    /// otherwise determine that this prefilter should not be used, then `None`
    /// is returned.
    fn build(&self) -> Option<Prefilter> {
        #[cfg(feature = "perf-literal")]
        fn imp(builder: &RareBytesBuilder) -> Option<Prefilter> {
            if !builder.is_available() {
                return None;
            }
            let (mut bytes, mut len) = ([0; 3], 0);
            for b in 0..=255 {
                if builder.rare_set.contains(b) {
                    bytes[len] = b;
                    len += 1;
                }
            }
            let finder: Arc<dyn PrefilterI> = match len {
                0 => return None,
                1 => Arc::new(RareBytesOne {
                    byte1: bytes[0],
                    offset: builder.byte_offsets.set[bytes[0] as usize],
                }),
                2 => Arc::new(RareBytesTwo {
                    offsets: builder.byte_offsets,
                    byte1: bytes[0],
                    byte2: bytes[1],
                }),
                3 => Arc::new(RareBytesThree {
                    offsets: builder.byte_offsets,
                    byte1: bytes[0],
                    byte2: bytes[1],
                    byte3: bytes[2],
                }),
                _ => unreachable!(),
            };
            Some(Prefilter { finder, memory_usage: 0 })
        }

        #[cfg(not(feature = "perf-literal"))]
        fn imp(_: &RareBytesBuilder) -> Option<Prefilter> {
            None
        }

        imp(self)
    }

    /// Add a byte string to this builder.
    ///
    /// All patterns added to an Aho-Corasick automaton should be added to this
    /// builder before attempting to construct the prefilter.
    fn add(&mut self, bytes: &[u8]) {
        // If we've already given up, then do nothing.
        if !self.available {
            return;
        }
        // If we've already blown our budget, then don't waste time looking
        // for more rare bytes.
        if self.count > 3 {
            self.available = false;
            return;
        }
        // If the pattern is too long, then our offset table is bunk, so
        // give up.
        if bytes.len() >= 256 {
            self.available = false;
            return;
        }
        let mut rarest = match bytes.first() {
            None => return,
            Some(&b) => (b, freq_rank(b)),
        };
        // The idea here is to look for the rarest byte in each pattern, and
        // add that to our set. As a special exception, if we see a byte that
        // we've already added, then we immediately stop and choose that byte,
        // even if there's another rare byte in the pattern. This helps us
        // apply the rare byte optimization in more cases by attempting to pick
        // bytes that are in common between patterns. So for example, if we
        // were searching for `Sherlock` and `lockjaw`, then this would pick
        // `k` for both patterns, resulting in the use of `memchr` instead of
        // `memchr2` for `k` and `j`.
        let mut found = false;
        for (pos, &b) in bytes.iter().enumerate() {
            self.set_offset(pos, b);
            if found {
                continue;
            }
            if self.rare_set.contains(b) {
                found = true;
                continue;
            }
            let rank = freq_rank(b);
            if rank < rarest.1 {
                rarest = (b, rank);
            }
        }
        if !found {
            self.add_rare_byte(rarest.0);
        }
    }

    fn set_offset(&mut self, pos: usize, byte: u8) {
        // This unwrap is OK because pos is never bigger than our max.
        let offset = RareByteOffset::new(pos).unwrap();
        self.byte_offsets.set(byte, offset);
        if self.ascii_case_insensitive {
            self.byte_offsets.set(opposite_ascii_case(byte), offset);
        }
    }

    fn add_rare_byte(&mut self, byte: u8) {
        self.add_one_rare_byte(byte);
        if self.ascii_case_insensitive {
            self.add_one_rare_byte(opposite_ascii_case(byte));
        }
    }

    fn add_one_rare_byte(&mut self, byte: u8) {
        if !self.rare_set.contains(byte) {
            self.rare_set.add(byte);
            self.count += 1;
            self.rank_sum += freq_rank(byte) as u16;
        }
    }
}

/// A prefilter for scanning for a single "rare" byte.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct RareBytesOne {
    byte1: u8,
    offset: RareByteOffset,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for RareBytesOne {
    fn find_in(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        state.find_rare(span, || {
            memchr::memchr(self.byte1, &haystack[span]).map(|i| {
                let at = span.start + i;
                RareHit { at, offset: self.offset }
            })
        })
    }
}

/// A prefilter for scanning for two "rare" bytes.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct RareBytesTwo {
    offsets: RareByteOffsets,
    byte1: u8,
    byte2: u8,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for RareBytesTwo {
    fn find_in(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        state.find_rare(span, || {
            memchr::memchr2(self.byte1, self.byte2, &haystack[span]).map(|i| {
                let at = span.start + i;
                RareHit {
                    at,
                    offset: self.offsets.set[usize::from(haystack[at])],
                }
            })
        })
    }
}

/// A prefilter for scanning for three "rare" bytes.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct RareBytesThree {
    offsets: RareByteOffsets,
    byte1: u8,
    byte2: u8,
    byte3: u8,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for RareBytesThree {
    fn find_in(
        &self,
        state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        state.find_rare(span, || {
            memchr::memchr3(
                self.byte1,
                self.byte2,
                self.byte3,
                &haystack[span],
            )
            .map(|i| {
                let at = span.start + i;
                RareHit {
                    at,
                    offset: self.offsets.set[usize::from(haystack[at])],
                }
            })
        })
    }
}

/// A builder for constructing a starting byte prefilter.
///
/// A starting byte prefilter is a simplistic prefilter that looks for possible
/// matches by reporting all positions corresponding to a particular byte. This
/// generally only takes affect when there are at most 3 distinct possible
/// starting bytes. e.g., the patterns `foo`, `bar`, and `baz` have two
/// distinct starting bytes (`f` and `b`), and this prefilter returns all
/// occurrences of either `f` or `b`.
///
/// In some cases, a heuristic frequency analysis may determine that it would
/// be better not to use this prefilter even when there are 3 or fewer distinct
/// starting bytes.
#[derive(Clone, Debug)]
struct StartBytesBuilder {
    /// Whether this prefilter should account for ASCII case insensitivity or
    /// not.
    ascii_case_insensitive: bool,
    /// The set of starting bytes observed.
    byteset: ByteSet,
    /// Whether all starting bytes seen so far are ASCII.
    ascii_only: bool,
    /// The number of bytes set to true in `byteset`.
    count: usize,
    /// The sum of frequency ranks for the rare bytes detected. This is
    /// intended to give a heuristic notion of how rare the bytes are.
    rank_sum: u16,
}

impl StartBytesBuilder {
    fn is_available(&self) -> bool {
        cfg!(feature = "perf-literal")
            && self.ascii_only
            && 0 < self.count
            && self.count <= 3
    }

    /// Create a new builder for constructing a start byte prefilter.
    fn new() -> StartBytesBuilder {
        StartBytesBuilder {
            ascii_case_insensitive: false,
            byteset: ByteSet::empty(),
            ascii_only: true,
            count: 0,
            rank_sum: 0,
        }
    }

    /// Enable ASCII case insensitivity. When set, byte strings added to this
    /// builder will be interpreted without respect to ASCII case.
    fn ascii_case_insensitive(mut self, yes: bool) -> StartBytesBuilder {
        self.ascii_case_insensitive = yes;
        self
    }

    /// Build the starting bytes prefilter.
    ///
    /// If there are more than 3 distinct starting bytes, or if heuristics
    /// otherwise determine that this prefilter should not be used, then `None`
    /// is returned.
    fn build(&self) -> Option<Prefilter> {
        #[cfg(feature = "perf-literal")]
        fn imp(builder: &StartBytesBuilder) -> Option<Prefilter> {
            if !builder.is_available() {
                return None;
            }
            let (mut bytes, mut len) = ([0; 3], 0);
            for b in 0..=127 {
                if builder.byteset.contains(b) {
                    bytes[len] = b;
                    len += 1;
                }
            }
            let finder: Arc<dyn PrefilterI> = match len {
                0 => return None,
                1 => Arc::new(StartBytesOne { byte1: bytes[0] }),
                2 => Arc::new(StartBytesTwo {
                    byte1: bytes[0],
                    byte2: bytes[1],
                }),
                3 => Arc::new(StartBytesThree {
                    byte1: bytes[0],
                    byte2: bytes[1],
                    byte3: bytes[2],
                }),
                _ => unreachable!(),
            };
            Some(Prefilter { finder, memory_usage: 0 })
        }

        #[cfg(not(feature = "perf-literal"))]
        fn imp(_: &StartBytesBuilder) -> Option<Prefilter> {
            None
        }

        imp(self)
    }

    /// Add a byte string to this builder.
    ///
    /// All patterns added to an Aho-Corasick automaton should be added to this
    /// builder before attempting to construct the prefilter.
    fn add(&mut self, bytes: &[u8]) {
        if !self.ascii_only || self.count > 3 {
            return;
        }
        if let Some(&byte) = bytes.first() {
            self.add_one_byte(byte);
            if self.ascii_case_insensitive {
                self.add_one_byte(opposite_ascii_case(byte));
            }
        }
    }

    fn add_one_byte(&mut self, byte: u8) {
        // Non-ASCII leading bytes would require reasoning about UTF-8 code
        // units to make this filter useful. Keep the existing ASCII limit.
        if !byte.is_ascii() {
            self.ascii_only = false;
        } else if !self.byteset.contains(byte) {
            self.byteset.add(byte);
            self.count += 1;
            self.rank_sum += freq_rank(byte) as u16;
        }
    }
}

/// A prefilter for scanning for a single starting byte.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct StartBytesOne {
    byte1: u8,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for StartBytesOne {
    fn find_in(
        &self,
        _state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        memchr::memchr(self.byte1, &haystack[span])
            .map(|i| span.start + i)
            .map_or(Candidate::None, Candidate::PossibleStartOfMatch)
    }
}

/// A prefilter for scanning for two starting bytes.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct StartBytesTwo {
    byte1: u8,
    byte2: u8,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for StartBytesTwo {
    fn find_in(
        &self,
        _state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        memchr::memchr2(self.byte1, self.byte2, &haystack[span])
            .map(|i| span.start + i)
            .map_or(Candidate::None, Candidate::PossibleStartOfMatch)
    }
}

/// A prefilter for scanning for three starting bytes.
#[cfg(feature = "perf-literal")]
#[derive(Clone, Debug)]
struct StartBytesThree {
    byte1: u8,
    byte2: u8,
    byte3: u8,
}

#[cfg(feature = "perf-literal")]
impl PrefilterI for StartBytesThree {
    fn find_in(
        &self,
        _state: &mut PrefilterState,
        haystack: &[u8],
        span: Span,
    ) -> Candidate {
        memchr::memchr3(self.byte1, self.byte2, self.byte3, &haystack[span])
            .map(|i| span.start + i)
            .map_or(Candidate::None, Candidate::PossibleStartOfMatch)
    }
}

/// If the given byte is an ASCII letter, then return it in the opposite case.
/// e.g., Given `b'A'`, this returns `b'a'`, and given `b'a'`, this returns
/// `b'A'`. If a non-ASCII letter is given, then the given byte is returned.
pub(crate) fn opposite_ascii_case(b: u8) -> u8 {
    if b'A' <= b && b <= b'Z' {
        b.to_ascii_lowercase()
    } else if b'a' <= b && b <= b'z' {
        b.to_ascii_uppercase()
    } else {
        b
    }
}

/// Return the frequency rank of the given byte. The higher the rank, the more
/// common the byte (heuristically speaking).
fn freq_rank(b: u8) -> u8 {
    use crate::util::byte_frequencies::BYTE_FREQUENCIES;
    BYTE_FREQUENCIES[b as usize]
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};

    use crate::AhoCorasick;
    #[cfg(feature = "perf-literal")]
    use crate::{AhoCorasickKind, Input};

    use super::*;

    #[test]
    fn leftmost_prefilter_preserves_match_order() {
        let pats = ["aa", "aaa", "bb", "cc"];
        let haystack = "zzaaa--cc--bb--aaa";
        for (kind, id, width) in [
            (MatchKind::LeftmostFirst, 0, 2),
            (MatchKind::LeftmostLongest, 1, 3),
        ] {
            let expected = vec![
                Match::must(id, 2..2 + width),
                Match::must(3, 7..9),
                Match::must(2, 11..13),
                Match::must(id, 15..15 + width),
            ];
            let mut builder = AhoCorasick::builder();
            builder.match_kind(kind);
            for yes in [true, false] {
                let ac = builder.prefilter(yes).build(pats).unwrap();
                assert_eq!(
                    expected,
                    ac.find_iter(haystack).collect::<Vec<_>>()
                );
            }
        }
    }

    #[cfg(feature = "perf-literal")]
    #[test]
    fn byte_filters_survive_unavailable_packed() {
        let long = [b'c'; 256];
        for (pats, start, rare) in [
            ([&b"aa"[..], &b"bb"[..], &b"cc"[..]], true, true),
            ([&b"aa"[..], &b"bb"[..], &long[..]], true, false),
            ([&b"aa"[..], &b"bb"[..], &b"\xff\xff"[..]], false, true),
        ] {
            for kind in [MatchKind::LeftmostFirst, MatchKind::LeftmostLongest]
            {
                let mut builder = Builder::new(kind);
                for p in pats {
                    builder.add(p);
                }
                assert_eq!(start, builder.start_bytes.is_available());
                assert_eq!(rare, builder.rare_bytes.is_available());
                let mut attempted = false;
                let pre = builder
                    .build_with_packed(|_| {
                        attempted = true;
                        None
                    })
                    .expect(
                        "keep the byte prefilter when packed is unavailable",
                    );
                assert!(attempted);
                assert_eq!(
                    Some(if start { 2 } else { 1 }),
                    pre.find_in(b"zzaaaz", Span::from(0..6)).into_option(),
                );
                assert_eq!(
                    None,
                    pre.find_in(b"zzzz", Span::from(0..4)).into_option(),
                );
            }
        }
    }

    #[cfg(feature = "perf-literal")]
    #[test]
    fn packed_is_not_prepared_when_a_byte_filter_wins() {
        let mut builder = Builder::new(MatchKind::LeftmostFirst);
        builder.add(b"aa");
        builder.add(b"ab");
        let pre = builder
            .build_with_packed(|_| panic!("packed should not be built"))
            .unwrap();
        assert_eq!(
            Some(2),
            pre.find_in(b"zzab", Span::from(0..4)).into_option(),
        );

        let mut folded = Builder::new(MatchKind::LeftmostFirst)
            .ascii_case_insensitive(true);
        folded.add(b"aA");
        folded.add(b"Ab");
        assert_eq!(0, folded.packed.as_ref().unwrap().len());
        let pre = folded
            .build_with_packed(|_| panic!("packed is case sensitive"))
            .unwrap();
        assert_eq!(
            Some(2),
            pre.find_in(b"zzAA", Span::from(0..4)).into_option(),
        );
    }

    #[cfg(feature = "perf-literal")]
    #[test]
    fn rare_hit_is_scanned_once_across_overlapping_windows() {
        let mut state = PrefilterState::default();
        let mut scanned = 0;
        for start in 0..=254 {
            let got = state.find_rare(Span::from(start..257), || {
                scanned += 1;
                Some(RareHit { at: 254, offset: RareByteOffset { max: 254 } })
            });
            assert_eq!(Some(start), got.into_option());
        }
        assert_eq!(1, scanned);
        assert_eq!(
            None,
            state.find_rare(Span::from(255..257), || None).into_option(),
        );
    }

    #[cfg(feature = "perf-literal")]
    #[test]
    fn rare_filter_cached_candidates_match_fresh_scans() {
        let patterns: [&[u8]; 3] = [b"aaaa\0", b"bbb\xfe", b"cc\xff"];
        let haystack = b"xxx\0xxxx\xfe cc\xff xxx aaaa\0 bbb\xfe ";
        for count in 1..=patterns.len() {
            let mut builder = RareBytesBuilder::new();
            for pattern in &patterns[..count] {
                builder.add(pattern);
            }
            assert_eq!(count, builder.count);
            let pre = builder.build().unwrap();
            for end in 0..=haystack.len() {
                let mut state = PrefilterState::default();
                for start in 0..=end {
                    let span = Span::from(start..end);
                    assert_eq!(
                        pre.find_in(haystack, span).into_option(),
                        pre.find_in_with(&mut state, haystack, span)
                            .into_option(),
                    );
                }
            }
        }
    }

    #[cfg(feature = "perf-literal")]
    #[test]
    fn rare_prefilter_preserves_search_results() {
        let mut a = vec![b'a'; 254];
        let mut b = vec![b'b'; 254];
        let mut false_candidate = vec![b'x'; 254];
        a.push(b'z');
        b.push(b'z');
        false_candidate.push(b'z');
        let pats = [a.as_slice(), b.as_slice()];
        let mut haystack = b"prefix".to_vec();
        for chunk in
            [&false_candidate, &false_candidate, &a, &false_candidate, &b]
        {
            haystack.extend_from_slice(chunk);
        }
        let start = b"prefix".len();
        let end = haystack.len();
        let input = Input::new(&haystack).span(start..end);

        for kind in [
            AhoCorasickKind::NoncontiguousNFA,
            AhoCorasickKind::ContiguousNFA,
            AhoCorasickKind::DFA,
        ] {
            for sem in [
                MatchKind::Standard,
                MatchKind::LeftmostFirst,
                MatchKind::LeftmostLongest,
            ] {
                let mut pre = Builder::new(sem);
                for p in pats {
                    pre.add(p);
                }
                assert!(alloc::format!("{:?}", pre.build().unwrap())
                    .contains("RareBytesOne"));

                let mut builder = AhoCorasick::builder();
                builder.kind(Some(kind)).match_kind(sem);
                let enabled = builder.prefilter(true).build(pats).unwrap();
                let baseline = builder.prefilter(false).build(pats).unwrap();
                let expected = vec![
                    Match::must(0, start + 2 * 255..start + 3 * 255),
                    Match::must(1, start + 4 * 255..end),
                ];
                assert_eq!(
                    expected,
                    baseline.find_iter(input.clone()).collect::<Vec<_>>(),
                );
                assert_eq!(
                    expected,
                    enabled.find_iter(input.clone()).collect::<Vec<_>>(),
                );
                if sem == MatchKind::Standard {
                    assert_eq!(
                        expected,
                        enabled
                            .find_overlapping_iter(input.clone())
                            .collect::<Vec<_>>(),
                    );
                }
            }
        }
    }
}
