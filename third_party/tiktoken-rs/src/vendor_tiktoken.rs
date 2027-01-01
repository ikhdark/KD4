#[rustfmt::skip]
/// This file is a vendored copy of the `tiktoken` crate.
/// Rust integration changes are kept here alongside the encoding engine.
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use fancy_regex::Regex;
// #[cfg(feature = "python")]
// use pyo3::prelude::*;
use rustc_hash::FxHashMap as HashMap;

// #[cfg(feature = "python")]
// mod py;

pub type Rank = u32;

use std::collections::BinaryHeap;

#[derive(Eq, PartialEq, Clone, Copy)]
struct Merge {
    start: usize,
    rank: Rank,
}

impl Ord for Merge {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .rank
            .cmp(&self.rank)
            .then_with(|| other.start.cmp(&self.start))
    }
}

impl PartialOrd for Merge {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct State {
    prev: usize,
    end: usize,
    next_end: usize,
    next_rank: Rank,
    cur_rank: Rank,
}

fn _byte_pair_merge_large(
    ranks: &HashMap<Vec<u8>, Rank>,
    piece: &[u8],
    mut visit: impl FnMut(std::ops::Range<usize>, Option<Rank>),
) {
    let candidates: Vec<_> = piece
        .windows(2)
        .enumerate()
        .filter_map(|(start, pair)| {
            let rank = *ranks.get(pair)?;
            (rank != Rank::MAX).then_some(Merge { start, rank })
        })
        .collect();
    if candidates.is_empty() {
        // No first merge is possible; don't allocate per-byte merge state.
        for i in 0..piece.len() {
            visit(i..i + 1, None);
        }
        return;
    }

    let mut state: Vec<_> = (0..piece.len())
        .map(|i| State {
            prev: i.wrapping_sub(1),
            end: i + 1,
            next_end: i + 2,
            next_rank: Rank::MAX,
            cur_rank: Rank::MAX,
        })
        .collect();
    for candidate in &candidates {
        state[candidate.start].next_rank = candidate.rank;
    }
    let mut heap = BinaryHeap::from(candidates);

    // Repeatedly find the valid merge with smallest rank. We merge the (left) token that
    // starts at `start` and ends at `state[start].end` with the (right) token that starts at
    // `state[start].end` and ends at `state[start].next_end`.  We invalidate the old merges
    // (the ones that started at `state[start].end` and ended at `state[start]`) and add the two
    // new potential merges to the heap.

    let potential_merge = {
        #[inline(always)]
        |state: &mut Vec<State>,
         heap: &mut BinaryHeap<Merge>,
         start: usize,
         next_end_item: usize| {
            state[start].next_end = next_end_item;
            state[start].next_rank = Rank::MAX; // Always invalidate the old merge
            if next_end_item <= piece.len() {
                if let Some(&rank) = ranks.get(&piece[start..next_end_item]) {
                    if rank != Rank::MAX {
                        heap.push(Merge { start, rank });
                        state[start].next_rank = rank;
                    }
                }
            }
        }
    };

    while let Some(left) = heap.pop() {
        if left.rank != state[left.start].next_rank {
            continue; // This merge was invalidated, ignore it
        }

        let left_start = left.start;
        let right_start = state[left_start].end;
        let right_end = state[left_start].next_end;
        debug_assert!(right_end == state[right_start].end);
        let right_next_end = state[right_start].next_end;

        // Merge left and right into a single token
        state[left_start].cur_rank = state[left_start].next_rank;
        state[left_start].end = right_end;
        potential_merge(&mut state, &mut heap, left_start, right_next_end);
        if right_end < state.len() {
            state[right_end].prev = left_start;
        }
        // Update the merge that ends at left_start
        if left_start > 0 {
            let prev_start = state[left_start].prev;
            potential_merge(&mut state, &mut heap, prev_start, right_end);
        }
        // Invalidate the merge starting at right_start, so we ignore it when it comes off the heap
        state[right_start].next_rank = Rank::MAX;
    }

    let mut i = 0;
    while i < state.len() {
        let State { end, cur_rank, .. } = state[i];
        visit(i..end, (cur_rank != Rank::MAX).then_some(cur_rank));
        i = end;
    }
}

const LARGE_PIECE: usize = 100;

#[derive(Clone, Copy)]
struct Part {
    start: usize,
    rank: Rank,
    pair_rank: Rank,
}

fn _byte_pair_merge(
    ranks: &HashMap<Vec<u8>, Rank>,
    piece: &[u8],
    mut visit: impl FnMut(std::ops::Range<usize>, Option<Rank>),
) {
    // One slot per byte plus the end boundary. Unmerged bytes have no known
    // rank: a custom vocabulary need not contain a byte that later merges.
    let mut storage = [Part {
        start: usize::MAX,
        rank: Rank::MAX,
        pair_rank: Rank::MAX,
    }; LARGE_PIECE];
    let mut parts = &mut storage[..=piece.len()];

    // Note that we hash bytes when indexing into `ranks`, not token pairs. As long as we train BPE
    // the way we currently do, this is equivalent. An easy way to break this would be to decouple
    // merge priority from token index or to prevent specific token merges.
    let mut min_rank: (Rank, usize) = (Rank::MAX, usize::MAX);
    for i in 0..piece.len() - 1 {
        let rank = *ranks.get(&piece[i..i + 2]).unwrap_or(&Rank::MAX);
        if rank < min_rank.0 {
            min_rank = (rank, i);
        }
        parts[i].start = i;
        parts[i].pair_rank = rank;
    }
    parts[piece.len() - 1].start = piece.len() - 1;
    parts[piece.len()].start = piece.len();

    let get_rank = {
        #[inline(always)]
        |parts: &[Part], i: usize| {
            if (i + 3) < parts.len() {
                // Similar to `piece[i..i + 2]` above. The +3 is because we haven't yet deleted
                // parts[i + 1], see comment in the main loop.
                *ranks
                    .get(&piece[parts[i].start..parts[i + 3].start])
                    .unwrap_or(&Rank::MAX)
            } else {
                Rank::MAX
            }
        }
    };

    // If you have n parts and m merges, this does O(mn) work.
    // We could do something with a heap and do O(m log n) work.
    // n is often very small so considerations like cache-locality outweigh the algorithmic
    // complexity downsides of the linear scan.
    while min_rank.0 != Rank::MAX {
        let i = min_rank.1;
        // Save the winning pair's rank before updating its two neighbors.
        parts[i].rank = min_rank.0;
        if i > 0 {
            parts[i - 1].pair_rank = get_rank(parts, i - 1);
        }
        parts[i].pair_rank = get_rank(parts, i);
        parts.copy_within(i + 2.., i + 1);
        let len = parts.len() - 1;
        parts = &mut parts[..len];

        min_rank = (Rank::MAX, usize::MAX);
        for (i, part) in parts[..parts.len() - 1].iter().enumerate() {
            if part.pair_rank < min_rank.0 {
                min_rank = (part.pair_rank, i);
            }
        }
    }
    for pair in parts.windows(2) {
        let Part { start, rank, .. } = pair[0];
        visit(start..pair[1].start, (rank != Rank::MAX).then_some(rank));
    }
}

fn visit_byte_pair_parts(
    piece: &[u8],
    ranks: &HashMap<Vec<u8>, Rank>,
    mut visit: impl FnMut(std::ops::Range<usize>, Option<Rank>),
) {
    match piece.len() {
        0 => {}
        1 => visit(0..1, None),
        2..LARGE_PIECE => _byte_pair_merge(ranks, piece, visit),
        _ => _byte_pair_merge_large(ranks, piece, visit),
    }
}

fn visit_byte_pair_ranks(
    piece: &[u8],
    ranks: &HashMap<Vec<u8>, Rank>,
    offset: usize,
    mut visit: impl FnMut(Rank, usize),
) -> Result<(), EncodeError> {
    let mut missing = None;
    visit_byte_pair_parts(piece, ranks, |part, rank| {
        if missing.is_none() {
            match rank.or_else(|| ranks.get(&piece[part.clone()]).copied()) {
                Some(rank) => visit(rank, part.len()),
                None => missing = Some((piece[part.start], offset + part.start)),
            }
        }
    });
    if let Some((byte, at)) = missing {
        return Err(EncodeError {
            message: format!("No vocabulary token for byte 0x{byte:02x} at byte offset {at}"),
        });
    }
    Ok(())
}

fn byte_pair_encode(piece: &[u8], ranks: &HashMap<Vec<u8>, Rank>) -> Result<Vec<Rank>, EncodeError> {
    let mut output = Vec::new();
    visit_byte_pair_ranks(piece, ranks, 0, |rank, _| output.push(rank))?;
    Ok(output)
}

/// Split a byte string at the byte-pair merge boundaries, leaving unmerged
/// bytes as one-byte slices.
pub fn byte_pair_split<'a>(piece: &'a [u8], ranks: &HashMap<Vec<u8>, Rank>) -> Vec<&'a [u8]> {
    let mut output = Vec::new();
    visit_byte_pair_parts(piece, ranks, |part, _| output.push(&piece[part]));
    output
}

// Various performance notes:
//
// Regex
// =====
// Most of the time is spent in regex. The easiest way to speed this up is by using less fancy
// regex features. For instance, using a regex parse-able by `regex` crate is 3x faster than
// the usual regex we use.
//
// However, given that we're using a regex parse-able by `regex`, there isn't much difference
// between using the `regex` crate and using the `fancy_regex` crate.
//
// There is an important interaction between threading, `regex` and `fancy_regex`.
// When using `fancy_regex`, we hit `regex.find_at`. It turns out that this causes contention on
// some mutable scratch space inside of `regex`. This absolutely kills performance. When using plain
// old `regex`, we don't hit this, because `find_iter` has a different code path.
// Related: https://github.com/rust-lang/regex/blob/master/PERFORMANCE.md
// Anyway, the way we get around this is with having a (mostly) thread local clone of the regex for
// each thread.
//
// Threading
// =========
// I tried using `rayon`. It wasn't really faster than using Python threads and releasing the GIL.
// So goodbye `rayon`! Let thread count etc be in control of our Python users.
//
// Caching
// =======
// The reference tokeniser has an lru cache over the equivalent of `byte_pair_encode`.
// Originally, we had one too! Without it, we were only vaguely faster than Python.
// I used an RWLock to protect the cache. This didn't seem to hurt single threaded performance
// noticeably, but it did affect multi-threaded performance. Weirdly, it seemed to affect
// multi-threaded performance even when I only had readers (maybed I messed something up?).
// Anyway, I realised that we could get rid of the cache, if we treat the set of tokens as a cache!
// These are exactly the set or merges that are likely to be hot. And now we don't have to think
// about interior mutability, memory use, or cloning.
//
// Hashing
// =======
// We use FxHashMap instead of the standard HashMap. This is maybe like a 5-10% win?
// The current implementation ends up doing a lot of hashing of bytes. In theory, this could be made
// to be hashing of two-tuples of ints, which looks like it may also be a couple percent faster.

thread_local! {
    static REGEX_SHARD: usize = {
        let mut hasher = rustc_hash::FxHasher::default();
        std::thread::current().id().hash(&mut hasher);
        (hasher.finish() as usize) % MAX_NUM_THREADS
    };
}

#[derive(Debug, Clone)]
pub struct DecodeKeyError {
    pub token: Rank,
}

impl std::fmt::Display for DecodeKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Invalid token for decoding: {}", self.token)
    }
}

impl std::error::Error for DecodeKeyError {}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DecodeError {
    pub message: String,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Could not decode tokens: {}", self.message)
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone)]
pub struct EncodeError {
    pub message: String,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Could not encode string: {}", self.message)
    }
}

impl std::error::Error for EncodeError {}

// Keep the original regex failure until the public API chooses its error type.
// EncodeError has a public struct literal contract, so it stays message-only.
#[derive(Debug)]
pub(crate) enum EncodingFailure {
    Diagnostic(EncodeError),
    Regex(fancy_regex::Error),
}

impl EncodingFailure {
    fn regex_diagnostic(error: &fancy_regex::Error) -> EncodeError {
        EncodeError { message: format!("Regex error while tokenizing: {error}") }
    }
}

impl From<EncodeError> for EncodingFailure {
    fn from(error: EncodeError) -> Self {
        Self::Diagnostic(error)
    }
}

impl From<EncodingFailure> for EncodeError {
    fn from(failure: EncodingFailure) -> Self {
        match failure {
            EncodingFailure::Diagnostic(error) => error,
            EncodingFailure::Regex(error) => EncodingFailure::regex_diagnostic(&error),
        }
    }
}

impl From<EncodingFailure> for anyhow::Error {
    fn from(failure: EncodingFailure) -> Self {
        match failure {
            EncodingFailure::Diagnostic(error) => Self::new(error),
            EncodingFailure::Regex(error) => {
                let diagnostic = EncodingFailure::regex_diagnostic(&error);
                Self::new(error).context(diagnostic)
            }
        }
    }
}

pub const MAX_NUM_THREADS: usize = 128;

// #[cfg_attr(feature = "python", pyclass)]
#[derive(Clone)]
pub struct CoreBPE {
    pub(crate) encoder: HashMap<Vec<u8>, Rank>,
    pub(crate) special_tokens_encoder: HashMap<String, Rank>,
    /// Filled by the first decode. Counting tokens never needs it.
    decoder: OnceLock<HashMap<Rank, Vec<u8>>>,
    pub(crate) special_tokens_decoder: HashMap<Rank, Vec<u8>>,
    regex_tls: Vec<Regex>,
    special_regex_tls: Vec<Regex>,
    special_token_lengths: Vec<usize>,
    is_o200k_pattern: bool,
    is_legacy_builtin_pattern: bool,
    is_builtin: bool,
    max_ordinary_token_bytes: usize,
    /// Filled by the first unstable encode.
    sorted_token_bytes: OnceLock<Vec<Vec<u8>>>,
}

impl CoreBPE {
    pub(crate) fn build(
        encoder: HashMap<Vec<u8>, Rank>,
        special_tokens_encoder: HashMap<String, Rank>,
        pattern: &str,
    ) -> anyhow::Result<Self> {
        let is_o200k_pattern = pattern == crate::O200K_BASE_PAT_STR;
        // Avoid running the backtracking VM for the canonical pattern. The scanner
        // below restores the one changed piece boundary. Custom patterns are unchanged.
        let regex = if is_o200k_pattern {
            let prefix = pattern
                .strip_suffix(r"\s+(?!\S)|\s+")
                .ok_or_else(|| anyhow::anyhow!("unexpected o200k whitespace alternatives"))?;
            Regex::new(&format!(r"{prefix}\s+"))?
        } else {
            Regex::new(pattern)?
        };
        anyhow::ensure!(
            regex.find("")?.is_none(),
            "Ordinary tokenization patterns must not match empty pieces"
        );
        let mut special_tokens_decoder: HashMap<Rank, Vec<u8>> = HashMap::default();
        let mut ordinary_ranks = rustc_hash::FxHashSet::with_capacity_and_hasher(encoder.len(), Default::default());
        let mut max_ordinary_token_bytes = 0;
        for (bytes, &rank) in &encoder {
            max_ordinary_token_bytes = max_ordinary_token_bytes.max(bytes.len());
            anyhow::ensure!(rank != Rank::MAX, "Ordinary token rank {rank} is reserved");
            anyhow::ensure!(ordinary_ranks.insert(rank), "Duplicate ordinary token rank {rank}");
        }

        let mut spellings: Vec<_> = special_tokens_encoder.keys().map(String::as_str).collect();
        // The first matching spelling is the longest. A disallowed match is
        // allowed to fall back to a shorter allowed spelling at the same start.
        spellings.sort_unstable_by(|left, right| {
            right.len().cmp(&left.len()).then_with(|| left.cmp(right))
        });
        let mut special_token_lengths = Vec::new();
        special_tokens_decoder.reserve(spellings.len());
        for &spelling in &spellings {
            let rank = special_tokens_encoder[spelling];
            anyhow::ensure!(!spelling.is_empty(), "Special token spellings must not be empty");
            anyhow::ensure!(!ordinary_ranks.contains(&rank), "Special token rank {rank} overlaps an ordinary token");
            // The lexicographically greatest alias is the canonical spelling.
            // This preserves Harmony's existing reserved spelling for ID 200018.
            let canonical = special_tokens_decoder
                .entry(rank)
                .or_insert_with(|| spelling.as_bytes().to_vec());
            if spelling.as_bytes() > canonical.as_slice() {
                *canonical = spelling.as_bytes().to_vec();
            }
            if special_token_lengths.last() != Some(&spelling.len()) {
                special_token_lengths.push(spelling.len());
            }
        }
        let special_regex_tls = if spellings.is_empty() {
            Vec::new()
        } else {
            let alternatives = spellings.into_iter().map(fancy_regex::escape).collect::<Vec<_>>();
            let special_regex = Regex::new(&alternatives.join("|"))?;
            (0..MAX_NUM_THREADS).map(|_| special_regex.clone()).collect()
        };

        Ok(Self {
            encoder,
            special_tokens_encoder,
            decoder: OnceLock::new(),
            special_tokens_decoder,
            regex_tls: (0..MAX_NUM_THREADS).map(|_| regex.clone()).collect(),
            special_regex_tls,
            special_token_lengths,
            is_o200k_pattern,
            is_legacy_builtin_pattern: false,
            is_builtin: false,
            max_ordinary_token_bytes,
            sorted_token_bytes: OnceLock::new(),
        })
    }

    // Only the shipped pattern, ordinary vocabulary and special spellings
    // may use the built-in unstable shortcuts. A matching regex alone is
    // not sufficient for a caller-supplied encoding.
    pub(crate) fn build_builtin(
        encoder: HashMap<Vec<u8>, Rank>,
        special_tokens_encoder: HashMap<String, Rank>,
        pattern: &str,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (0..=u8::MAX).all(|byte| encoder.contains_key([byte].as_slice())),
            "Built-in ordinary vocabularies must contain every single byte"
        );
        let mut bpe = Self::build(encoder, special_tokens_encoder, pattern)?;
        bpe.is_builtin = true;
        bpe.is_legacy_builtin_pattern =
            pattern == crate::tiktoken_ext::openai_public::LEGACY_CONTRACTION_PAT_STR;
        Ok(bpe)
    }

    pub(crate) fn ordinary_encoding_is_total(&self) -> bool {
        // The adjusted o200k regex uses the regular engine and covers every
        // scalar. Its bundled vocabulary can always fall back to byte tokens.
        // Other built-ins can still report backtracking errors.
        self.is_builtin && self.is_o200k_pattern
    }

    pub(crate) fn decoder(&self) -> &HashMap<Rank, Vec<u8>> {
        self.decoder.get_or_init(|| self.encoder.iter().map(|(bytes, &rank)| (rank, bytes.clone())).collect())
    }

    fn sorted_token_bytes(&self) -> &[Vec<u8>] {
        self.sorted_token_bytes.get_or_init(|| {
            let mut tokens: Vec<_> = self.encoder.keys().cloned().collect();
            tokens.sort_unstable();
            tokens
        })
    }

    fn _get_tl_regex(&self) -> &Regex {
        // Keep a bounded pool of regex scratch shards; see the threading notes above.
        REGEX_SHARD.with(|&shard| &self.regex_tls[shard])
    }

    fn _get_tl_special_regex(&self) -> Option<&Regex> {
        REGEX_SHARD.with(|&shard| self.special_regex_tls.get(shard))
    }

    /// Decodes tokens into a list of bytes.
    ///
    /// The bytes are not gauranteed to be a valid utf-8 string.
    pub fn decode_bytes(&self, tokens: &[Rank]) -> Result<Vec<u8>, DecodeKeyError> {
        let mut ret = Vec::with_capacity(tokens.len() * 2);
        for &token in tokens {
            let token_bytes = match self.decoder().get(&token) {
                Some(bytes) => bytes,
                None => self
                    .special_tokens_decoder
                    .get(&token)
                    .ok_or(DecodeKeyError { token })?,
            };
            ret.extend(token_bytes);
        }
        Ok(ret)
    }

    /// Encode text without interpreting special tokens.
    ///
    /// # Panics
    /// Panics if the configured pattern or vocabulary cannot encode the input.
    /// Use [Self::try_encode_ordinary] to handle this as an error.
    pub fn encode_ordinary(&self, text: &str) -> Vec<Rank> {
        self.try_encode_ordinary(text).expect("ordinary tokenization failed")
    }

    /// Checked ordinary encoding, including for custom patterns and vocabularies.
    pub fn try_encode_ordinary(&self, text: &str) -> Result<Vec<Rank>, EncodeError> {
        let mut output = Vec::new();
        self.visit_ordinary(text, |rank| output.push(rank))?;
        Ok(output)
    }

    pub(crate) fn visit_ordinary(
        &self, text: &str, mut visit: impl FnMut(Rank),
    ) -> Result<usize, EncodingFailure> {
        self.visit_ordinary_spans(text, 0, |rank, _, _, _| visit(rank))
    }

    // The span sink receives rank, piece start, token start, and token width.
    fn visit_ordinary_spans(
        &self, text: &str, offset: usize, visit: impl FnMut(Rank, usize, usize, usize),
    ) -> Result<usize, EncodingFailure> {
        Ok(self.visit_ordinary_spans_until(text, offset, visit, None)?
            .expect("uncapped visit cannot exceed the token limit"))
    }

    fn visit_ordinary_spans_until(
        &self,
        text: &str,
        offset: usize,
        mut visit: impl FnMut(Rank, usize, usize, usize),
        mut remaining: Option<&mut usize>,
    ) -> Result<Option<usize>, EncodingFailure> {
        let mut end = 0;
        let mut last_piece_token_len = 0;
        let regex = self._get_tl_regex();
        let mut matches = regex.find_iter(text);
        loop {
            let mat = if self.is_o200k_pattern {
                // The corrected boundary may lie inside the previous regex match.
                regex.find_from_pos(text, end).transpose()
            } else {
                matches.next()
            };
            let Some(mat) = mat else { break };
            let mat = mat.map_err(EncodingFailure::Regex)?;
            if mat.start() != end || mat.start() == mat.end() {
                return Err(EncodeError {
                    message: format!("Ordinary regex did not produce a nonempty piece at byte {}", offset + end),
                }.into());
            }
            let start = offset + mat.start();
            end = mat.end();
            // Only the final whitespace alternative can end in non-CR/LF whitespace.
            // The original lookahead leaves the last character of a non-final run
            // for the next piece, unless the run is only one character long.
            if self.is_o200k_pattern && end < text.len() {
                let last = mat.as_str().chars().next_back().expect("nonempty piece");
                if last.is_whitespace()
                    && !matches!(last, '\r' | '\n')
                    && mat.as_str().len() > last.len_utf8()
                {
                    end -= last.len_utf8();
                }
            }
            let piece = &text.as_bytes()[mat.start()..end];
            // At this point the regex matched successfully. A complete byte
            // vocabulary cannot fail to encode the piece, and no token can
            // span more bytes than the longest ordinary token.
            if self.is_builtin && remaining.as_deref().is_some_and(|limit| {
                piece.len() > limit.saturating_mul(self.max_ordinary_token_bytes)
            }) {
                return Ok(None);
            }
            last_piece_token_len = 0;
            if let Some(&rank) = self.encoder.get(piece) {
                visit(rank, start, start, piece.len());
                last_piece_token_len = 1;
            } else {
                let mut token_start = start;
                visit_byte_pair_ranks(piece, &self.encoder, start, |rank, size| {
                    visit(rank, start, token_start, size);
                    token_start += size;
                    last_piece_token_len += 1;
                })?;
            }
            if let Some(limit) = remaining.as_deref_mut() {
                let Some(left) = limit.checked_sub(last_piece_token_len) else {
                    return Ok(None);
                };
                *limit = left;
            }
        }
        if end != text.len() {
            return Err(EncodeError {
                message: format!("Ordinary regex left unmatched text at byte {}", offset + end),
            }.into());
        }
        Ok(Some(last_piece_token_len))
    }

    /// Count ordinary tokens exactly through `limit`, returning
    /// `limit.saturating_add(1)` when the count is proven to exceed it. Special
    /// token spellings are treated as literal text.
    ///
    /// # Panics
    /// Panics if the pattern or vocabulary cannot encode a visited piece.
    /// Overflow does not validate the unvisited suffix. Use
    /// [Self::try_ordinary_token_count_capped] to handle visited errors.
    pub fn ordinary_token_count_capped(&self, text: &str, limit: usize) -> usize {
        self.try_ordinary_token_count_capped(text, limit)
            .expect("ordinary tokenization failed")
    }

    /// Checked form of [Self::ordinary_token_count_capped].
    pub fn try_ordinary_token_count_capped(
        &self, text: &str, limit: usize,
    ) -> Result<usize, EncodeError> {
        // Only a total encoder can skip matching the field entirely.
        if self.ordinary_encoding_is_total()
            && text.len() > limit.saturating_mul(self.max_ordinary_token_bytes)
        {
            return Ok(limit.saturating_add(1));
        }
        let mut remaining = limit;
        match self.visit_ordinary_spans_until(text, 0, |_, _, _, _| {}, Some(&mut remaining))? {
            Some(_) => Ok(limit - remaining),
            None => Ok(limit.saturating_add(1)),
        }
    }

    /// Count ordinary tokens, retaining decoded byte lengths only at the
    /// requested edges. Scratch encoding remains local to each regex piece.
    ///
    /// # Panics
    /// Panics if the configured pattern or vocabulary cannot encode the input.
    pub fn ordinary_token_byte_edges(
        &self, text: &str, head_limit: usize, tail_limit: usize,
    ) -> (usize, Vec<usize>, std::collections::VecDeque<usize>) {
        self.try_ordinary_token_byte_edges(text, head_limit, tail_limit)
            .expect("ordinary tokenization failed")
    }

    /// Checked form of [Self::ordinary_token_byte_edges].
    pub fn try_ordinary_token_byte_edges(
        &self, text: &str, head_limit: usize, tail_limit: usize,
    ) -> Result<(usize, Vec<usize>, std::collections::VecDeque<usize>), EncodeError> {
        let mut count = 0;
        let mut head = Vec::new();
        let mut tail = std::collections::VecDeque::new();
        self.visit_ordinary_spans(text, 0, |_, _, _, size| {
            count += 1;
            if head.len() < head_limit {
                head.push(size);
            }
            if tail_limit > 0 {
                if tail.len() == tail_limit {
                    tail.pop_front();
                }
                tail.push_back(size);
            }
        })?;
        Ok((count, head, tail))
    }

    pub fn encode(
        &self,
        text: &str,
        allowed_special: &HashSet<&str>,
    ) -> Result<(Vec<Rank>, usize), EncodeError> {
        let mut tokens = Vec::new();
        let last_piece_token_len =
            self.visit_encoded(text, Some(allowed_special), |rank| tokens.push(rank))?;
        Ok((tokens, last_piece_token_len))
    }

    // None means allow all specials; Some(empty) means ordinary text.
    pub(crate) fn visit_encoded(
        &self, text: &str, allowed_special: Option<&HashSet<&str>>, mut visit: impl FnMut(Rank),
    ) -> Result<usize, EncodingFailure> {
        if allowed_special.is_some_and(HashSet::is_empty) {
            return self.visit_ordinary(text, visit);
        }
        self.visit_encoded_spans(text, allowed_special, |rank, _, _, _| visit(rank))
    }

    // Yields exact source spans, not canonical decoded lengths of special aliases.
    pub(crate) fn visit_encoded_pieces(
        &self, text: &str, allowed_special: Option<&HashSet<&str>>,
        mut visit: impl FnMut(Rank, usize, usize),
    ) -> Result<usize, EncodingFailure> {
        self.visit_encoded_spans(text, allowed_special, |rank, _, start, len| visit(rank, start, len))
    }

    fn visit_encoded_spans(
        &self, text: &str, allowed_special: Option<&HashSet<&str>>,
        mut visit: impl FnMut(Rank, usize, usize, usize),
    ) -> Result<usize, EncodingFailure> {
        if allowed_special.is_some_and(HashSet::is_empty) {
            return self.visit_ordinary_spans(text, 0, visit);
        }
        let Some(special_regex) = self._get_tl_special_regex() else {
            return self.visit_ordinary_spans(text, 0, visit);
        };
        let mut start = 0;
        loop {
            let Some((at, spelling, rank)) =
                self.find_next_special(special_regex, text, start, allowed_special)?
            else {
                return self.visit_ordinary_spans(&text[start..], start, visit);
            };
            self.visit_ordinary_spans(&text[start..at], start, &mut visit)?;
            visit(rank, at, at, spelling.len());
            start = at + spelling.len();
        }
    }

    fn find_next_special<'a>(
        &self, regex: &Regex, text: &'a str, mut start: usize,
        allowed_special: Option<&HashSet<&str>>,
    ) -> Result<Option<(usize, &'a str, Rank)>, EncodingFailure> {
        while let Some(m) = regex.find_from_pos(text, start).map_err(EncodingFailure::Regex)? {
            let spelling = m.as_str();
            let Some(first) = spelling.chars().next() else {
                return Err(EncodeError { message: "Special token did not advance input".into() }.into());
            };
            let Some(allowed) = allowed_special else {
                return Ok(Some((m.start(), spelling, self.special_tokens_encoder[spelling])));
            };
            if allowed.contains(spelling) {
                return Ok(Some((m.start(), spelling, self.special_tokens_encoder[spelling])));
            }
            for &len in &self.special_token_lengths {
                if len < spelling.len() {
                    if let Some(candidate) = text.get(m.start()..m.start() + len) {
                        if allowed.contains(candidate) {
                            if let Some(&rank) = self.special_tokens_encoder.get(candidate) {
                                return Ok(Some((m.start(), candidate, rank)));
                            }
                        }
                    }
                }
            }
            start = m.start() + first.len_utf8();
        }
        Ok(None)
    }

    fn partial_special_suffixes<'a>(
        &self, text: &str, allowed_special: &'a HashSet<&str>,
    ) -> Vec<(usize, &'a str)> {
        let mut matches = Vec::new();
        for &spelling in allowed_special {
            if !self.special_tokens_encoder.contains_key(spelling) {
                continue;
            }
            for (split, _) in spelling.char_indices().skip(1) {
                if text.ends_with(&spelling[..split]) {
                    matches.push((text.len() - split, &spelling[split..]));
                }
            }
        }
        matches
    }

    // Legacy built-ins split incomplete lowercase 'll, 're, and 've across
    // pieces. O200k also joins completed contractions to the preceding word.
    fn partial_contraction(&self, text: &str) -> Option<(usize, &'static [&'static str])> {
        if !self.is_o200k_pattern && !self.is_legacy_builtin_pattern {
            return None;
        }
        let (len, completions): (usize, &[_]) = match (self.is_o200k_pattern, text.as_bytes()) {
            (true, [.., b'\'']) => (1, &["s", "t", "re", "ve", "m", "ll", "d"]),
            (_, [.., b'\'', b'l']) | (true, [.., b'\'', b'L']) => (2, &["l"]),
            (_, [.., b'\'', b'r' | b'v']) | (true, [.., b'\'', b'R' | b'V']) => (2, &["e"]),
            _ => return None,
        };
        Some((text.len() - len, completions))
    }

    fn unstable_prefix(
        &self, text: &str, allowed_special: &HashSet<&str>, partial_special_start: Option<usize>,
    ) -> Result<(Vec<Rank>, usize, usize), EncodeError> {
        if !self.is_builtin {
            // Arbitrary lookahead can change even the first regex piece after
            // an append. Encode and validate the whole input but commit none.
            let (tokens, _) = self.encode(text, allowed_special)?;
            return Ok((tokens, 0, 0));
        }

        fn trailing_whitespace_start(text: &str) -> usize {
            text.trim_end_matches(char::is_whitespace).len()
        }

        let whitespace_cut = trailing_whitespace_start(text);
        // A completed special can truncate the ordinary regex segment at its
        // start. Include the preceding piece (and any trailing whitespace run)
        // in case that lookahead changes how the preceding text is split.
        let special_cut = partial_special_start.map_or(text.len(), |start| {
            trailing_whitespace_start(&text[..start]).min(start.saturating_sub(1))
        });
        let contraction_cut = self.partial_contraction(text).map_or(text.len(), |(start, _)| {
            // Retract only the apostrophe-containing piece for legacy patterns.
            if self.is_o200k_pattern { start.saturating_sub(1) } else { start }
        });
        // O200k's first word alternative requires a lower-class character
        // after its upper-class run (the two classes overlap). Appending
        // one can make that alternative span multiple former pieces, even
        // when the last piece on its own was already held back.
        let word_cut = if self.is_o200k_pattern {
            static UPPER_WORD_CHAR: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"[\p{Lu}\p{Lt}\p{Lm}\p{Lo}\p{M}]")
                        .expect("valid o200k upper word character class")
                });
            text.trim_end_matches(|ch: char| UPPER_WORD_CHAR.is_match(ch.encode_utf8(&mut [0; 4])))
                .len()
        } else {
            text.len()
        };
        let cut = whitespace_cut.min(special_cut).min(contraction_cut).min(word_cut);

        let mut tokens = Vec::new();
        let mut piece_start = 0;
        let mut piece_token_start = 0;
        let mut unstable_piece = None;
        let last_piece_len = self.visit_encoded_spans(
            text, Some(allowed_special), |rank, piece_at, token_at, width| {
                if piece_at != piece_start {
                    piece_start = piece_at;
                    piece_token_start = tokens.len();
                }
                if unstable_piece.is_none() && token_at + width > cut {
                    unstable_piece = Some((piece_token_start, piece_start));
                }
                tokens.push(rank);
            },
        )?;
        let (stable_len, unstable_start) = if last_piece_len == 0 && partial_special_start.is_none() {
            (tokens.len(), text.len())
        } else if let Some((num_stable, bytes_stable)) = unstable_piece {
            if num_stable <= tokens.len() - last_piece_len {
                (num_stable, bytes_stable)
            } else {
                (tokens.len() - last_piece_len, piece_start)
            }
        } else {
            (tokens.len() - last_piece_len, piece_start)
        };
        Ok((tokens, stable_len, unstable_start))
    }

    /// Encode a stable prefix and suggest possible completions of its unstable suffix.
    ///
    /// Tokenizers constructed with [Self::new] always return an empty stable
    /// prefix. Their suggestions cover the whole input and use the configured
    /// encoding on valid UTF-8 continuations.
    ///
    /// # Panics
    /// Panics if the configured pattern or vocabulary cannot encode the input.
    /// Use [Self::try_encode_unstable] to handle this as an error.
    pub fn _encode_unstable_native(
        &self, text: &str, allowed_special: &HashSet<&str>,
    ) -> (Vec<Rank>, HashSet<Vec<Rank>>) {
        self.try_encode_unstable(text, allowed_special).expect("unstable tokenization failed")
    }

    /// Checked form of [Self::_encode_unstable_native].
    pub fn try_encode_unstable(
        &self, text: &str, allowed_special: &HashSet<&str>,
    ) -> Result<(Vec<Rank>, HashSet<Vec<Rank>>), EncodeError> {
        let partial_specials = self.partial_special_suffixes(text, allowed_special);
        let (mut tokens, stable_len, unstable_start) = self.unstable_prefix(
            text, allowed_special, partial_specials.iter().map(|&(start, _)| start).min(),
        )?;
        let unstable_text = &text[unstable_start..];
        let unstable_bytes = unstable_text.as_bytes();
        let mut completions = HashSet::new();
        if unstable_bytes.is_empty() {
            return Ok((tokens, completions));
        }
        completions.insert(tokens.split_off(stable_len));

        let contraction_suffixes = self.partial_contraction(text)
            .into_iter().flat_map(|(_, endings)| endings.iter().copied());
        for remainder in partial_specials.into_iter().map(|(_, remainder)| remainder)
            .chain(contraction_suffixes)
        {
            let completed = [unstable_text, remainder].concat();
            if let Ok((encoded, _)) = self.encode(&completed, allowed_special) {
                completions.insert(encoded);
            }
        }

        // Longer suffixes cannot be a prefix of any ordinary token.
        let candidate_start = unstable_bytes.len().saturating_sub(self.max_ordinary_token_bytes);
        for i in candidate_start..unstable_bytes.len() {
            let prefix = &unstable_bytes[..i];
            let suffix = &unstable_bytes[i..];
            let sorted_token_bytes = self.sorted_token_bytes();
            let point = sorted_token_bytes.partition_point(|x| x.as_slice() < suffix);
            for token in &sorted_token_bytes[point..] {
                if !token.starts_with(suffix) {
                    break;
                }
                if self.is_builtin && i == 0 && allowed_special.is_empty() {
                    completions.insert(vec![self.encoder[token.as_slice()]]);
                    continue;
                }
                let possibility = [prefix, token.as_slice()].concat();
                let mut seq = Vec::new();
                let mut seq_len = 0;
                let mut retain = |rank, width| {
                    if seq_len < unstable_bytes.len() {
                        seq.push(rank);
                        seq_len += width;
                    }
                };
                let result = match std::str::from_utf8(&possibility) {
                    Ok(s) => self.visit_encoded_pieces(s, Some(allowed_special), |rank, _, width| {
                        retain(rank, width);
                    }).map(|_| ()),
                    // Preserve built-in byte completions. Custom encoders need
                    // a valid UTF-8 continuation to apply their configured regex.
                    Err(_) if self.is_builtin => {
                        visit_byte_pair_ranks(&possibility, &self.encoder, 0, &mut retain)
                            .map_err(EncodingFailure::from)
                    }
                    Err(_) => continue,
                };
                // A custom byte vocabulary/pattern can encode the actual input
                // but not a hypothetical continuation. Don't emit that candidate.
                if result.is_ok() {
                    completions.insert(seq);
                }
            }
        }

        // An added non-whitespace byte can introduce a split before trailing
        // whitespace in the built-in patterns (e.g. GPT-2's \s+(?!\S)).
        if self.is_builtin {
            if let Some(last) = unstable_text.chars().next_back().filter(|c| c.is_whitespace()) {
                let split = unstable_bytes.len() - last.len_utf8();
                if split > 0 {
                    if let (Ok(mut prefix), Ok(suffix)) = (
                        byte_pair_encode(&unstable_bytes[..split], &self.encoder),
                        byte_pair_encode(&unstable_bytes[split..], &self.encoder),
                    ) {
                        prefix.extend(suffix);
                        completions.insert(prefix);
                    }
                }
            }
        }

        Ok((tokens, completions))
    }

    pub fn special_tokens(&self) -> HashSet<&str> {
        self.special_tokens_encoder
            .keys()
            .map(|s| s.as_str())
            .collect()
    }

    /// Encode text with all registered special tokens enabled.
    ///
    /// # Panics
    /// Panics if the configured pattern or vocabulary cannot encode the input.
    /// Use [Self::try_encode_with_special_tokens] to handle this as an error.
    pub fn encode_with_special_tokens(&self, text: &str) -> Vec<Rank> {
        self.try_encode_with_special_tokens(text).expect("tokenization with specials failed")
    }

    /// Checked encoding with all registered special tokens enabled.
    pub fn try_encode_with_special_tokens(&self, text: &str) -> Result<Vec<Rank>, EncodeError> {
        let mut tokens = Vec::new();
        self.visit_encoded(text, None, |rank| tokens.push(rank))?;
        Ok(tokens)
    }
}
