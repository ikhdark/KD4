//! Regression coverage for the similar 3.2.1 audit.
use alloc::{format, string::ToString, vec::Vec};

use crate::{
    Algorithm, ChangeTag, DiffOp, TextDiff, TextMerge, WhitespaceMode, diff_ratio,
    get_close_matches,
    utils::{TextDiffRemapper, diff_lines},
};

#[test]
fn merge_line_separators_and_conflict_records() {
    for mode in [WhitespaceMode::IgnoreChanges, WhitespaceMode::IgnoreAll] {
        let mut config = TextMerge::configure();
        config.whitespace_mode(mode);
        for appended in ["one\nTWO\nTHREE", "one\r\nTWO\r\nTHREE"] {
            for (ours, theirs) in [("one", appended), (appended, "one")] {
                let merged = config.merge_lines("one", ours, theirs);
                assert!(!merged.is_conflicted());
                assert_eq!(merged.to_string(), appended);
                #[cfg(feature = "std")]
                {
                    let mut bytes = Vec::new();
                    merged.to_writer(&mut bytes).unwrap();
                    assert_eq!(bytes, appended.as_bytes());
                }
            }
        }
        assert_eq!(config.merge_lines("one", "one", "one").to_string(), "one");
        assert_eq!(config.merge_lines("one", "one", "one\n").to_string(), "one");
    }

    let merged = TextMerge::from_lines("base\r", "ours\r", "theirs\r");
    let expected = "<<<<<<< ours\nours\r\n=======\ntheirs\r\n>>>>>>> theirs\n";
    assert_eq!(merged.to_string(), expected);
    #[cfg(feature = "std")]
    {
        let mut bytes = Vec::new();
        merged.to_writer(&mut bytes).unwrap();
        assert_eq!(bytes, expected.as_bytes());
    }
}

#[test]
fn sparse_merge_edits_project_both_sides() {
    for edits in [100, 400, 1600] {
        let lines = (0..2 * edits)
            .map(|n| format!("old {n}\n"))
            .collect::<Vec<_>>();
        let mut ours = lines.clone();
        let mut theirs = lines.clone();
        let mut expected = lines.clone();
        for n in (0..2 * edits).step_by(2) {
            let changed = format!("new {n}\n");
            if n % 4 == 0 {
                ours[n] = changed.clone();
            } else {
                theirs[n] = changed.clone();
            }
            expected[n] = changed;
        }
        let merged = TextMerge::from_lines(lines.concat(), ours.concat(), theirs.concat());
        assert!(!merged.is_conflicted());
        assert_eq!(merged.regions().len(), 2 * edits);
        assert_eq!(merged.to_string(), expected.concat());
        for (n, region) in merged.regions().iter().enumerate() {
            for range in [
                region.base_range(),
                region.ours_range(),
                region.theirs_range(),
            ] {
                assert_eq!(range, n..n + 1);
            }
        }
    }
}

#[test]
fn cr_unified_diffs_use_byte_preserving_lf_records() {
    let cases = [
        (
            "a\rb\r",
            "a\rc\r",
            "@@ -1 +1 @@\n-a\rb\r\n\\ No newline at end of file\n+a\rc\r\n\\ No newline at end of file\n",
        ),
        (
            "abc\rdef\ncontext\r\nlast",
            "abc\rXYZ\ncontext\r\nlast\n",
            "@@ -1,3 +1,3 @@\n-abc\rdef\n+abc\rXYZ\n context\r\n-last\n\\ No newline at end of file\n+last\n",
        ),
        (
            "a\r\nb\r\n",
            "a\r\nc\r\n",
            "@@ -1,2 +1,2 @@\n a\r\n-b\r\n+c\r\n",
        ),
    ];
    for (old, new, patch) in cases {
        let diff = TextDiff::from_lines(old.to_string(), new);
        assert_eq!(diff.unified_diff().to_string(), patch);
        let borrowed = TextDiff::from_lines(old, new);
        assert_eq!(diff.ops(), borrowed.ops());
        assert_eq!(
            diff.iter_old_slices().collect::<Vec<_>>(),
            borrowed.iter_old_slices().collect::<Vec<_>>()
        );
        #[cfg(feature = "std")]
        {
            let mut bytes = Vec::new();
            diff.unified_diff().to_writer(&mut bytes).unwrap();
            assert_eq!(bytes, patch.as_bytes());
        }
    }
    let diff = TextDiff::from_lines("a\rb\r", "a\rc\r");
    assert_eq!(diff.iter_old_slices().collect::<Vec<_>>(), ["a\r", "b\r"]);
    assert_eq!(
        diff.unified_diff()
            .iter_hunks()
            .next()
            .unwrap()
            .iter_changes()
            .count(),
        2
    );
}

#[test]
fn empty_remapping_boundaries_and_zero_context() {
    let empty = TextDiffRemapper::new(&[], &[], "", "");
    assert_eq!(empty.slice_old(0..0), Some(""));
    assert_eq!(empty.slice_old(1..1), None);
    let remapper = TextDiffRemapper::new(&["é", "β"], &[], "éβ", "");
    for offset in 0..=2 {
        assert_eq!(remapper.slice_old(offset..offset), Some(""));
    }
    assert_eq!(remapper.slice_old(1..2), Some("β"));
    assert_eq!(remapper.slice_old(1..3), None);
    let diff = TextDiff::from_chars("a", "ba");
    let remapper = TextDiffRemapper::from_text_diff(&diff, "a", "ba");
    let groups = diff.grouped_ops(0);
    let changes = groups
        .iter()
        .flatten()
        .flat_map(|op| remapper.iter_slices(op))
        .collect::<Vec<_>>();
    assert!(changes.contains(&(ChangeTag::Insert, "b")));
}

#[test]
fn large_group_context_and_virtual_metadata_are_valid() {
    let unchanged = TextDiff::from_lines("x", "x");
    let diff = TextDiff::from_lines("x\nold\ny\n", "x\nnew\ny\n");
    for radius in [usize::MAX, 1 << (usize::BITS - 1)] {
        assert!(unchanged.grouped_ops(radius).is_empty());
        let groups = diff.grouped_ops(radius);
        assert_eq!(groups.len(), 1);
        for op in groups.iter().flatten() {
            assert!(op.old_range().end <= 3 && op.new_range().end <= 3);
        }
        assert_eq!(
            diff.unified_diff().context_radius(radius).to_string(),
            "@@ -1,3 +1,3 @@\n x\n-old\n+new\n y\n"
        );
    }
    let op = DiffOp::Equal {
        old_index: 0,
        new_index: 0,
        len: usize::MAX,
    };
    assert_eq!(diff_ratio(&[op], usize::MAX, usize::MAX), 1.0);
    let op = DiffOp::Equal {
        old_index: 0,
        new_index: 0,
        len: usize::MAX / 2,
    };
    assert_eq!(diff_ratio(&[op], usize::MAX, usize::MAX), 0.5);
    assert_eq!(diff_ratio(&[], 0, 0), 1.0);
}

#[test]
fn optimized_line_helper_preserves_tagged_output() {
    let lines = (0..256)
        .map(|n| format!("{}{n:04}\n", "x".repeat(4096)))
        .collect::<Vec<_>>();
    let old = lines.concat();
    let new = lines
        .iter()
        .rev()
        .map(|l| l.as_str())
        .collect::<alloc::string::String>();
    let old_tokens = crate::DiffableStr::tokenize_lines(old.as_str());
    let new_tokens = crate::DiffableStr::tokenize_lines(new.as_str());
    for algorithm in [
        Algorithm::Myers,
        Algorithm::RawMyers,
        Algorithm::Patience,
        Algorithm::Lcs,
        Algorithm::Hunt,
        Algorithm::Histogram,
    ] {
        let original = crate::capture_diff_slices(algorithm, &old_tokens, &new_tokens);
        let original = original
            .iter()
            .flat_map(|op| op.iter_changes(&old_tokens, &new_tokens))
            .map(|change| (change.tag(), change.value()))
            .collect::<Vec<_>>();
        assert_eq!(diff_lines(algorithm, &old, &new), original, "{algorithm:?}");
    }
}

#[test]
fn close_matches_preserves_order_cutoff_and_duplicate_values() {
    let candidates = ["cat", "bat", "at", "hat", "bat", "fat", "zb", "ab"];
    for limit in [0, 1, 3, usize::MAX] {
        for cutoff in [0.0, 0.5, 0.75, 1.0] {
            let mut expected = candidates
                .iter()
                .copied()
                .filter_map(|candidate| {
                    let score = TextDiff::from_chars("bat", candidate).ratio();
                    (score >= cutoff).then_some((
                        core::cmp::Reverse((score * u32::MAX as f32) as u32),
                        candidate,
                    ))
                })
                .collect::<Vec<_>>();
            expected.sort_unstable();
            let expected = expected
                .into_iter()
                .take(limit)
                .map(|(_, value)| value)
                .collect::<Vec<_>>();
            assert_eq!(
                get_close_matches("bat", &candidates, limit, cutoff),
                expected
            );
        }
    }
    let query = "ab".repeat(500);
    let candidate = "xxaxb".repeat(200);
    assert!(get_close_matches(&*query, &[candidate.as_str(); 32], 3, 0.6).is_empty());
    assert!(get_close_matches(&*query, &[], 3, 0.6).is_empty());
    assert_eq!(get_close_matches("", &["", "a"], 3, 1.0), [""]);
}

#[cfg(all(feature = "bytes", feature = "std"))]
#[test]
fn unified_writer_preserves_malformed_context_and_changes() {
    let diff = TextDiff::from_lines(&b"\xfd\n\xff\n"[..], &b"\xfd\n\xfe\n"[..]);
    let mut diff = diff.unified_diff();
    diff.header("a", "b");
    let mut bytes = Vec::new();
    diff.to_writer(&mut bytes).unwrap();
    let header = b"--- a\n+++ b\n";
    assert!(bytes.starts_with(header));
    let mut hunks = Vec::new();
    for hunk in diff.iter_hunks() {
        hunk.to_writer(&mut hunks).unwrap();
    }
    assert_eq!(&bytes[header.len()..], hunks);
    assert_eq!(hunks, b"@@ -1,2 +1,2 @@\n \xfd\n-\xff\n+\xfe\n");
}

#[cfg(all(feature = "bytes", feature = "unicode"))]
#[test]
fn unicode_byte_tokens_and_remapping_preserve_original_bytes() {
    use crate::DiffableStr;
    let old = &b"\xff\xe2\x82\n\xce\xb1"[..];
    let new = &b"\xfe\xe2\x82\n\xce\xb1"[..];
    for (old_tokens, new_tokens, diff) in [
        (
            old.tokenize_graphemes(),
            new.tokenize_graphemes(),
            TextDiff::from_graphemes(old, new),
        ),
        (
            old.tokenize_unicode_words(),
            new.tokenize_unicode_words(),
            TextDiff::from_unicode_words(old, new),
        ),
    ] {
        assert_eq!(old_tokens.concat(), old);
        assert_eq!(new_tokens.concat(), new);
        assert!(diff.ratio() < 1.0);
        let remapper = TextDiffRemapper::from_text_diff(&diff, old, new);
        assert_eq!(remapper.slice_old(0..diff.old_len()), Some(old));
        assert_eq!(remapper.slice_new(0..diff.new_len()), Some(new));
    }
    #[cfg(feature = "inline")]
    {
        let old = &b"\xff\n"[..];
        let new = &b"\xfe\n"[..];
        let diff = TextDiff::from_lines(old.to_vec(), new.to_vec());
        let changes = diff.iter_all_inline_changes().collect::<Vec<_>>();
        assert_eq!(changes.len(), 2);
        for (change, original) in changes.iter().zip([old, new]) {
            let parts = change
                .values()
                .iter()
                .map(|&(_, item)| item)
                .collect::<Vec<_>>();
            assert_eq!(parts.concat(), original);
        }
    }
}

#[cfg(feature = "inline")]
#[test]
fn inline_keeps_empty_slices_and_semantic_changes_reconstruct() {
    let options = crate::InlineChangeOptions::new();
    for (old, new) in [
        (&["a", ""][..], &["a ", "b"][..]),
        (&["", "a", "", "b", ""][..], &["a ", "bb", "", "zz", ""][..]),
        (&["", ""][..], &["", "", ""][..]),
        (&["a"][..], &["x", "y", "", "z"][..]),
    ] {
        for threshold in [0.0, 0.5, 1.0] {
            let mut options = options;
            options.min_ratio(threshold);
            let diff = TextDiff::from_slices(old, new);
            let plain = diff.iter_all_changes().collect::<Vec<_>>();
            let refined = diff
                .iter_all_inline_changes_with_options(options)
                .collect::<Vec<_>>();
            assert_eq!(plain.len(), refined.len());
            for (change, inline) in plain.iter().zip(&refined) {
                assert_eq!(
                    (change.tag(), change.old_index(), change.new_index()),
                    (inline.tag(), inline.old_index(), inline.new_index())
                );
                let parts = inline
                    .values()
                    .iter()
                    .map(|&(_, text)| text)
                    .collect::<Vec<_>>();
                assert_eq!(parts.concat(), change.value());
                assert_eq!(inline.missing_newline(), change.missing_newline());
            }
        }
    }

    let mut options = options;
    options
        .mode(crate::InlineChangeMode::Chars)
        .semantic_cleanup(true);
    for count in [100, 200, 400] {
        let old = "The came. ".repeat(count) + "\n";
        let new = "The cat came. ".repeat(count) + "\n";
        let diff = TextDiff::from_lines(&old, &new);
        let op = &diff.ops()[0];
        let changes = diff
            .iter_inline_changes_with_options_deadline(op, options, None)
            .collect::<Vec<_>>();
        for (change, original) in changes.iter().zip([&old, &new]) {
            assert_eq!(
                &change
                    .values()
                    .iter()
                    .map(|&(_, part)| part)
                    .collect::<Vec<_>>()
                    .concat(),
                original
            );
        }
        let insertion = &changes[1];
        assert_eq!(
            insertion
                .values()
                .iter()
                .filter(|&&(emphasis, part)| emphasis && part == "cat ")
                .count(),
            count
        );
    }
}

#[cfg(feature = "std")]
mod allocation_checks {
    use super::*;
    use core::cell::Cell;
    use std::alloc::{GlobalAlloc, Layout, System};

    #[derive(Clone, Copy, Debug, Default)]
    struct Counts {
        calls: usize,
        requested: usize,
        live: isize,
        peak: isize,
    }

    std::thread_local! {
        static ACTIVE: Cell<Option<Counts>> = const { Cell::new(None) };
    }

    struct Counter;

    #[global_allocator]
    static COUNTER: Counter = Counter;

    fn record(allocated: usize, deallocated: usize) {
        let _ = ACTIVE.try_with(|active| {
            if let Some(mut counts) = active.get() {
                counts.calls += usize::from(allocated != 0);
                counts.requested += allocated;
                counts.live += allocated as isize - deallocated as isize;
                counts.peak = counts.peak.max(counts.live);
                active.set(Some(counts));
            }
        });
    }

    // Forward every request unchanged to the system allocator; count only
    // while the current thread is running an explicitly measured workload.
    unsafe impl GlobalAlloc for Counter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                record(layout.size(), 0);
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            record(0, layout.size());
            unsafe { System.dealloc(ptr, layout) };
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let ptr = unsafe { System.realloc(ptr, layout, size) };
            if !ptr.is_null() {
                record(size, layout.size());
            }
            ptr
        }
    }

    fn measure<T>(f: impl FnOnce() -> T) -> (T, Counts) {
        ACTIVE.set(Some(Counts::default()));
        let output = f();
        let counts = ACTIVE.take().unwrap();
        (output, counts)
    }

    #[test]
    fn owned_backing_eliminates_per_token_allocations() {
        for length in [50_000, 200_000] {
            let old = "a".repeat(length);
            let new = old.clone();
            let (borrowed, borrowed_counts) = measure(|| TextDiff::from_chars(&old, &new));
            let expected = borrowed.ops().to_vec();
            let (owned, counts) = measure(|| TextDiff::from_chars(old, new));
            assert_eq!(owned.ops(), expected);
            assert_eq!(owned.old_len(), length);
            assert!(counts.calls <= borrowed_counts.calls + 2);
            std::println!(
                "P04 length={length} borrowed_calls={} owned_calls={}",
                borrowed_counts.calls,
                counts.calls
            );
        }
    }

    #[cfg(feature = "inline")]
    #[test]
    fn inline_length_rejection_does_not_collect_slices() {
        for count in [1_000, 10_000, 100_000] {
            let new = alloc::vec!["new"; count];
            let diff = TextDiff::from_slices(&["old"], &new);
            let (changes, counts) = measure(|| diff.iter_inline_changes(&diff.ops()[0]));
            assert!(counts.requested <= 256);
            assert_eq!(changes.count(), count + 1);
            std::println!(
                "P06 candidates={count} calls={} requested={}",
                counts.calls,
                counts.requested
            );
        }
    }

    #[test]
    fn close_match_retention_is_bounded_and_empty_queries_do_no_work() {
        for count in [1_000, 20_000, 100_000] {
            let candidates = alloc::vec!["abcdefgh"; count];
            let (one, counts) = measure(|| get_close_matches("abcdefgh", &candidates, 1, 0.6));
            assert_eq!(one, ["abcdefgh"]);
            assert!(counts.peak < 16_384);
            let (zero, none) = measure(|| get_close_matches("abcdefgh", &candidates, 0, 0.6));
            assert!(zero.is_empty());
            assert_eq!(none.calls, 0);
            std::println!(
                "P07/P08 candidates={count} peak={} zero_calls={}",
                counts.peak,
                none.calls
            );
        }
        let huge_query = "x".repeat(200_000);
        let (empty, counts) = measure(|| get_close_matches(&*huge_query, &[], 1, 0.6));
        assert!(empty.is_empty());
        assert_eq!(counts.requested, 0);
    }
}

#[test]
fn heterogeneous_hashes_preserve_matches_in_remapping_and_diff() {
    use core::hash::{Hash, Hasher};
    use core::ops::Range;

    use crate::algorithms::{Capture, IdentifyDistinct, histogram, hunt};

    #[derive(Eq, Hash, PartialEq)]
    struct A(u32);
    #[derive(Eq, PartialEq)]
    struct B(u32);

    impl Hash for B {
        fn hash<H: Hasher>(&self, state: &mut H) {
            (1_000_000 + self.0).hash(state);
        }
    }
    impl PartialEq<A> for B {
        fn eq(&self, other: &A) -> bool {
            self.0 == other.0
        }
    }
    impl PartialEq<B> for A {
        fn eq(&self, other: &B) -> bool {
            self.0 == other.0
        }
    }

    fn check<A: Eq + Hash, B: PartialEq<A> + Eq + Hash>(
        old: &[A],
        old_range: Range<usize>,
        new: &[B],
        new_range: Range<usize>,
    ) {
        let mapped = IdentifyDistinct::<usize>::new(old, old_range.clone(), new, new_range.clone());
        for i in old_range.clone() {
            for j in new_range.clone() {
                assert_eq!(mapped.old_lookup()[i] == mapped.new_lookup()[j], new[j] == old[i]);
            }
        }

        for diff in [
            hunt::diff_deadline::<_, _, Capture>,
            hunt::diff_deadline_raw,
            histogram::diff_deadline,
            histogram::diff_deadline_raw,
        ] {
            let mut capture = Capture::new();
            diff(&mut capture, old, old_range.clone(), new, new_range.clone(), None).unwrap();
            let mut equal = 0;
            for op in capture.ops() {
                if op.tag() == crate::DiffTag::Equal {
                    equal += op.old_range().len();
                    for (i, j) in op.old_range().zip(op.new_range()) {
                        assert!(new[j] == old[i], "false match");
                    }
                }
            }
            assert_eq!(equal, 2);
        }
    }

    let old = [A(90), A(0), A(1), A(2), A(90)];
    let new = [B(91), B(91), B(1), B(2), B(0), B(3), B(91)];
    check(&old, 1..4, &new, 2..6);
    check(&new, 2..6, &old, 1..4);
}

#[test]
fn heterogeneous_preflight_preserves_matches_even_for_same_named_types() {
    use core::hash::{Hash, Hasher};

    #[derive(Eq, Hash, PartialEq)]
    struct Token(u32);
    type Old = Token;

    let old = (0..512).map(Token).collect::<Vec<_>>();
    {
        // Compilers may render the two distinct local definitions identically.
        #[derive(Eq, PartialEq)]
        struct Token(u32);
        impl Hash for Token {
            fn hash<H: Hasher>(&self, state: &mut H) {
                (1_000_000 + self.0).hash(state);
            }
        }
        impl PartialEq<Old> for Token {
            fn eq(&self, other: &Old) -> bool {
                self.0 == other.0
            }
        }
        let new = (0..512).map(|i| Token((i + 16) % 512)).collect::<Vec<_>>();

        for algorithm in [
            Algorithm::Myers,
            Algorithm::RawMyers,
            Algorithm::Lcs,
            Algorithm::Patience,
            Algorithm::Hunt,
            Algorithm::Histogram,
        ] {
            let ops = crate::capture_diff(algorithm, &old, 0..512, &new, 0..512);
            let mut equal = 0;
            for op in ops {
                if op.tag() == crate::DiffTag::Equal {
                    equal += op.old_range().len();
                    for (i, j) in op.old_range().zip(op.new_range()) {
                        assert!(new[j] == old[i], "{algorithm:?} emitted a false match");
                    }
                }
            }
            assert_eq!(equal, 496, "{algorithm:?}");
        }
    }
}

#[test]
fn typed_slice_preflight_still_hashes_non_static_outputs() {
    use core::cell::Cell;
    use core::hash::{Hash, Hasher};

    #[derive(Eq)]
    struct Borrowed<'a>(u32, &'a Cell<usize>);
    impl PartialEq for Borrowed<'_> {
        fn eq(&self, other: &Self) -> bool {
            self.0 == other.0
        }
    }
    impl Hash for Borrowed<'_> {
        fn hash<H: Hasher>(&self, state: &mut H) {
            self.1.set(self.1.get() + 1);
            self.0.hash(state);
        }
    }

    let hashes = Cell::new(0);
    let old = (0..512).map(|i| Borrowed(i, &hashes)).collect::<Vec<_>>();
    let new = (512..1024).map(|i| Borrowed(i, &hashes)).collect::<Vec<_>>();
    for algorithm in [
        Algorithm::Myers,
        Algorithm::Lcs,
        Algorithm::Patience,
        Algorithm::Hunt,
        Algorithm::Histogram,
    ] {
        hashes.set(0);
        let ops = crate::capture_diff_slices(algorithm, &old, &new);
        assert!(hashes.get() > 0, "{algorithm:?}");
        assert_eq!(ops.len(), 1, "{algorithm:?}");
        assert_eq!(ops[0].tag(), crate::DiffTag::Replace);
        assert_eq!(ops[0].old_range(), 0..512);
        assert_eq!(ops[0].new_range(), 0..512);
    }
}
