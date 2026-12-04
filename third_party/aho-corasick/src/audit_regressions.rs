use crate::{
    automaton::OverlappingState, AhoCorasick, AhoCorasickKind, Anchored,
    Input, Match, MatchKind, Span, StartKind,
};

const KINDS: [AhoCorasickKind; 3] = [
    AhoCorasickKind::NoncontiguousNFA,
    AhoCorasickKind::ContiguousNFA,
    AhoCorasickKind::DFA,
];

#[test]
fn span_uses_a_single_slice_and_excludes_end() {
    struct Variable(core::cell::Cell<usize>);
    impl AsRef<[u8]> for Variable {
        fn as_ref(&self) -> &[u8] {
            if self.0.replace(1) == 0 {
                b"a"
            } else {
                b""
            }
        }
    }
    let src = Variable(core::cell::Cell::new(0));
    let input = Input::new(&src);
    assert_eq!(input.haystack(), b"a");
    assert_eq!(input.end(), 1);
    assert!(input.get_span().contains(0));
    assert!(!input.get_span().contains(1));
    assert!(!Span::from(usize::MAX..usize::MAX).contains(usize::MAX));
}

#[test]
fn overlapping_anchor_filters_initial_and_pending_suffix_outputs() {
    for kind in KINDS.iter().copied() {
        let ac = AhoCorasick::builder()
            .kind(Some(kind))
            .start_kind(StartKind::Both)
            .build(["", "abcd", "bc", "b", "abcd", "d"])
            .unwrap();
        let input = Input::new("xabcd").span(1..5).anchored(Anchored::Yes);
        let mut state = OverlappingState::start();
        for expected in [
            Some(Match::must(0, 1..1)),
            Some(Match::must(1, 1..5)),
            Some(Match::must(4, 1..5)),
            None,
            None,
        ] {
            ac.try_find_overlapping(input.clone(), &mut state).unwrap();
            assert_eq!(state.get_match(), expected, "{:?}", kind);
        }
    }
}

#[test]
fn low_level_overlapping_rejects_leftmost() {
    use crate::{automaton::Automaton, dfa, nfa};

    for kind in [MatchKind::LeftmostFirst, MatchKind::LeftmostLongest] {
        let n = nfa::noncontiguous::NFA::builder()
            .match_kind(kind)
            .build(["ab", "b"])
            .unwrap();
        let c = nfa::contiguous::NFA::builder()
            .match_kind(kind)
            .build(["ab", "b"])
            .unwrap();
        let d = dfa::DFA::builder()
            .match_kind(kind)
            .build(["ab", "b"])
            .unwrap();
        for aut in [&n as &dyn Automaton, &c, &d] {
            for haystack in ["", "ab"] {
                let mut state = OverlappingState::start();
                assert!(aut
                    .try_find_overlapping(&Input::new(haystack), &mut state)
                    .is_err());
            }
        }
    }
}

#[test]
fn unsupported_modes_are_consistent_across_backends() {
    for kind in KINDS.iter().copied() {
        for match_kind in
            [MatchKind::LeftmostFirst, MatchKind::LeftmostLongest]
        {
            let ac = AhoCorasick::builder()
                .kind(Some(kind))
                .match_kind(match_kind)
                .build(["ab", "b"])
                .unwrap();
            let mut state = OverlappingState::start();
            assert!(ac.try_find_overlapping("", &mut state).is_err());
            assert!(ac.try_find_overlapping("ab", &mut state).is_err());
        }
        for (start_kind, anchor) in [
            (StartKind::Anchored, Anchored::No),
            (StartKind::Unanchored, Anchored::Yes),
        ] {
            let ac = AhoCorasick::builder()
                .kind(Some(kind))
                .start_kind(start_kind)
                .build(["a"])
                .unwrap();
            let input = Input::new("a").anchored(anchor);
            assert!(ac.try_find(input.clone()).is_err());
            assert!(std::panic::catch_unwind(|| ac.is_match(input)).is_err());
        }
    }
}

#[test]
fn auto_bounds_dfa_table_size_without_changing_explicit_kind() {
    let mut builder = AhoCorasick::builder();
    builder.byte_classes(false).prefilter(false);
    let pattern = alloc::vec![b'a'; 17 * 1024];
    let auto = builder.build([&pattern]).unwrap();
    assert_eq!(auto.kind(), AhoCorasickKind::ContiguousNFA);
    let forced =
        builder.kind(Some(AhoCorasickKind::DFA)).build([&pattern]).unwrap();
    assert_eq!(forced.kind(), AhoCorasickKind::DFA);
    assert_eq!(auto.find(&pattern), forced.find(&pattern));
    builder.kind(None);
    assert_eq!(builder.build(["short"]).unwrap().kind(), AhoCorasickKind::DFA);
}

#[test]
fn sparse_transition_ranges_have_no_gaps() {
    use crate::automaton::{sparse_transitions, StateID};

    let sid = StateID::must(2);
    let entries = [(3, sid), (4, sid), (7, sid), (255, sid)];
    assert_eq!(
        sparse_transitions(entries.into_iter())
            .collect::<alloc::vec::Vec<_>>(),
        [(3, 4, sid), (7, 7, sid), (255, 255, sid)]
    );
}

#[cfg(feature = "std")]
#[test]
fn short_reads_report_first_match_without_read_ahead() {
    use std::io::{Error, ErrorKind, Read};

    struct AThenErrorThenBc(usize);
    impl Read for AThenErrorThenBc {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0 += 1;
            buf[0] = match self.0 {
                1 => b'a',
                2 => {
                    return Err(Error::new(
                        ErrorKind::WouldBlock,
                        "not yet ready",
                    ))
                }
                3 => b'b',
                4 => b'c',
                5 => return Ok(0),
                _ => panic!("must not read again after EOF"),
            };
            Ok(1)
        }
    }
    for kind in KINDS.iter().copied() {
        let ac = AhoCorasick::builder()
            .kind(Some(kind))
            .build(["a", "bc", "long-unused-pattern"])
            .unwrap();
        let mut it = ac.stream_find_iter(AThenErrorThenBc(0));
        assert_eq!(it.next().unwrap().unwrap(), Match::must(0, 0..1));
        assert_eq!(
            it.next().unwrap().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(it.next().unwrap().unwrap(), Match::must(1, 1..3));
        assert!(it.next().is_none());
        assert!(it.next().is_none());
    }
}

#[cfg(feature = "std")]
#[test]
fn stream_replacement_compacts_once_needed_and_preserves_boundary_match() {
    use alloc::{vec, vec::Vec};
    use std::io::Read;

    struct Short<'a>(&'a [u8], usize);
    impl Read for Short<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.len().min(self.1).min(buf.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }
    let cap = crate::util::buffer::DEFAULT_BUFFER_CAPACITY;
    let ac = AhoCorasick::new(["abc", "a much longer pattern"]).unwrap();
    let mut bytes = vec![b'x'; cap - 1];
    bytes.extend_from_slice(b"abc-end");
    let expected = ac.find_iter(&bytes).collect::<Vec<_>>();
    assert_eq!(expected, [Match::must(0, cap - 1..cap + 2)]);
    let replacement = ac.replace_all_bytes(&bytes, &[&b"Y"[..], &b"Z"[..]]);
    for size in [1, 43, cap] {
        let mut out = Vec::new();
        ac.try_stream_replace_all(
            Short(&bytes, size),
            &mut out,
            &[&b"Y"[..], &b"Z"[..]],
        )
        .unwrap();
        assert_eq!(out, replacement);
        let matches = ac
            .stream_find_iter(Short(&bytes, size))
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(matches, expected);
    }
    let mut buf = crate::util::buffer::Buffer::new(100);
    let mut reader = Short(&bytes, 1);
    for seen in 1..=cap {
        assert!(buf.fill(&mut reader).unwrap());
        assert_eq!(buf.buffer().len(), seen);
    }
    assert!(buf.is_full());
    buf.roll();
    assert_eq!(buf.buffer().len(), 100);
}
