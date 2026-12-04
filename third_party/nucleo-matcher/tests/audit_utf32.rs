use nucleo_matcher::{Matcher, Utf32Str, Utf32String};
use std::ops::Bound::{Excluded, Included, Unbounded};

#[test]
fn anchored_matches_agree_on_ascii_whitespace() {
    let mut matcher = Matcher::default();
    let needle = Utf32Str::Ascii(b"x");
    for whitespace in b" \t\n\r\x0b\x0c" {
        let ascii = [*whitespace, b'x', *whitespace];
        let unicode = [*whitespace as char, 'x', *whitespace as char];
        let haystacks = [Utf32Str::Ascii(&ascii), Utf32Str::Unicode(&unicode)];
        let mut results = Vec::new();
        for haystack in haystacks {
            let mut exact = Vec::new();
            let mut prefix = Vec::new();
            let mut postfix = Vec::new();
            results.push((
                matcher.exact_indices(haystack, needle, &mut exact).unwrap(),
                matcher
                    .prefix_indices(haystack, needle, &mut prefix)
                    .unwrap(),
                matcher
                    .postfix_indices(haystack, needle, &mut postfix)
                    .unwrap(),
            ));
            assert_eq!([exact, prefix, postfix], [[1], [1], [1]]);
        }
        assert_eq!(results[0], results[1]);
    }

    for haystack in [
        Utf32Str::Ascii(b""),
        Utf32Str::Ascii(b"  "),
        Utf32Str::Unicode(&['\u{2003}', '\u{2003}']),
    ] {
        assert_eq!(matcher.exact_match(haystack, needle), None);
        assert_eq!(matcher.prefix_match(haystack, needle), None);
        assert_eq!(matcher.postfix_match(haystack, needle), None);
    }

    // A needle starting or ending with whitespace still matches literally.
    let spaces = Utf32Str::Ascii(b"  ");
    assert!(matcher.exact_match(spaces, spaces).is_some());
}

#[test]
fn ranges_fail_consistently_on_overflow() {
    for owned in [Utf32String::from("abc"), Utf32String::from("äβ日")] {
        let borrowed = owned.slice(..);
        assert_eq!(owned.slice_u32(..), borrowed);
        assert_eq!(owned.slice(1..=2), borrowed.slice_u32(1..=2));
        assert_eq!(
            owned.slice_u32((Excluded(0), Unbounded)),
            borrowed.slice(1..),
        );

        assert!(std::panic::catch_unwind(|| borrowed.slice(..=usize::MAX)).is_err());
        assert!(std::panic::catch_unwind(|| owned.slice(..=usize::MAX)).is_err());
        assert!(
            std::panic::catch_unwind(|| borrowed.slice((Excluded(usize::MAX), Unbounded))).is_err()
        );
        assert!(
            std::panic::catch_unwind(|| owned.slice((Excluded(usize::MAX), Unbounded))).is_err()
        );
        assert!(
            std::panic::catch_unwind(|| borrowed.slice_u32((Unbounded, Included(u32::MAX))))
                .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| owned.slice_u32((Excluded(u32::MAX), Unbounded))).is_err()
        );
    }
}

#[test]
fn chars_reports_remaining_length() {
    for value in [Utf32String::from("abc"), Utf32String::from("aβc")] {
        let mut chars = value.slice(..).chars();
        assert_eq!(chars.len(), 3);
        assert_eq!(chars.size_hint(), (3, Some(3)));
        assert_eq!(chars.next(), Some('a'));
        assert_eq!(chars.next_back(), Some('c'));
        assert_eq!(chars.size_hint(), (1, Some(1)));
        assert!(chars.next().is_some());
        assert_eq!(chars.size_hint(), (0, Some(0)));
    }
}

#[test]
fn owned_conversions_preserve_graphemes_and_representation() {
    for text in ["abc", "aβc", "abc\r\nnext", ""] {
        let mut owned = String::with_capacity(8192);
        owned.push_str(text);
        let borrowed = Utf32String::from(text);
        assert_eq!(Utf32String::from(owned.clone()), borrowed);
        assert_eq!(Utf32String::from(std::borrow::Cow::Owned(owned)), borrowed);
    }
}
