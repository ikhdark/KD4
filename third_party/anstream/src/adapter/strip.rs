use anstyle_parse::state::state_change;
use anstyle_parse::state::Action;
use anstyle_parse::state::State;

/// Strip ANSI escapes from a `&str`, returning the printable content
///
/// This can be used to take output from a program that includes escape sequences and write it
/// somewhere that does not easily support them, such as a log file.
///
/// For non-contiguous data, see [`StripStr`].
///
/// # Example
///
/// ```rust
/// use std::io::Write as _;
///
/// let styled_text = "\x1b[32mfoo\x1b[m bar";
/// let plain_str = anstream::adapter::strip_str(&styled_text).to_string();
/// assert_eq!(plain_str, "foo bar");
/// ```
#[inline]
pub fn strip_str(data: &str) -> StrippedStr<'_> {
    StrippedStr::new(data)
}

/// See [`strip_str`]
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct StrippedStr<'s> {
    bytes: &'s [u8],
    state: State,
}

impl<'s> StrippedStr<'s> {
    #[inline]
    fn new(data: &'s str) -> Self {
        Self {
            bytes: data.as_bytes(),
            state: State::Ground,
        }
    }

    /// Create a [`String`] of the printable content
    #[inline]
    #[allow(clippy::inherent_to_string_shadow_display)]
    pub fn to_string(&self) -> String {
        let mut iter = self.clone();
        let mut stripped = iter.next().unwrap_or_default().to_owned();
        for printable in iter {
            stripped.push_str(printable);
        }
        stripped
    }
}

impl std::fmt::Display for StrippedStr<'_> {
    /// **Note:** this does *not* exhaust the [`Iterator`]
    #[inline]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.width().is_some() || f.precision().is_some() {
            return f.pad(&self.to_string());
        }
        for printable in self.clone() {
            f.write_str(printable)?;
        }
        Ok(())
    }
}

impl<'s> Iterator for StrippedStr<'s> {
    type Item = &'s str;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        next_str(&mut self.bytes, &mut self.state)
    }
}

/// Incrementally strip non-contiguous data
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct StripStr {
    state: State,
}

impl StripStr {
    /// Initial state
    pub fn new() -> Self {
        Default::default()
    }

    /// Strip the next segment of data
    ///
    /// Exhaust the iterator to advance the parser through the entire segment.
    pub fn strip_next<'s>(&'s mut self, data: &'s str) -> StripStrIter<'s> {
        StripStrIter {
            bytes: data.as_bytes(),
            state: &mut self.state,
        }
    }
}

/// See [`StripStr`]
#[derive(Debug, PartialEq, Eq)]
pub struct StripStrIter<'s> {
    bytes: &'s [u8],
    state: &'s mut State,
}

impl<'s> Iterator for StripStrIter<'s> {
    type Item = &'s str;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        next_str(&mut self.bytes, self.state)
    }
}

#[inline]
fn next_str<'s>(bytes: &mut &'s [u8], state: &mut State) -> Option<&'s str> {
    // Only `str` enters this path. At a printable UTF-8 lead byte the
    // complete character is known to be present, so consume its continuations
    // together. In an escape, apply the same transitions as the byte parser.
    let mut start = None;
    let mut offset = 0;
    while offset < bytes.len() {
        let b = bytes[offset];
        let (next, action) = state_change(*state, b);
        if is_printable_bytes(action, b) {
            start.get_or_insert(offset);
            offset += 1;
            if action == Action::BeginUtf8 {
                while offset < bytes.len() && matches!(bytes[offset], 0x80..=0xbf) {
                    offset += 1;
                }
                *state = State::Ground;
            } else if next != State::Anywhere {
                *state = next;
            }
        } else if start.is_some() {
            break;
        } else {
            if next != State::Anywhere {
                *state = next;
            }
            offset += 1;
        }
    }
    let (consumed, remaining) = bytes.split_at(offset);
    *bytes = remaining;
    start.map(|start| {
        let printable = &consumed[start..];
        // Printable spans only begin at ASCII or the start of a complete
        // UTF-8 codepoint, and always include that codepoint's continuations.
        unsafe { std::str::from_utf8_unchecked(printable) }
    })
}

/// Strip ANSI escapes from bytes, returning the printable content
///
/// Malformed UTF-8 prefixes may be retained as raw bytes. A byte that breaks
/// a UTF-8 sequence is processed again as ANSI input.
///
/// This can be used to take output from a program that includes escape sequences and write it
/// somewhere that does not easily support them, such as a log file.
///
/// # Example
///
/// ```rust
/// use std::io::Write as _;
///
/// let styled_text = "\x1b[32mfoo\x1b[m bar";
/// let plain_str = anstream::adapter::strip_bytes(styled_text.as_bytes()).into_vec();
/// assert_eq!(plain_str.as_slice(), &b"foo bar"[..]);
/// ```
#[inline]
pub fn strip_bytes(data: &[u8]) -> StrippedBytes<'_> {
    StrippedBytes::new(data)
}

/// See [`strip_bytes`]
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct StrippedBytes<'s> {
    bytes: &'s [u8],
    state: State,
    utf8parser: Utf8Parser,
}

impl<'s> StrippedBytes<'s> {
    /// See [`strip_bytes`]
    #[inline]
    pub fn new(bytes: &'s [u8]) -> Self {
        Self {
            bytes,
            state: State::Ground,
            utf8parser: Default::default(),
        }
    }

    /// Strip the next slice of bytes
    ///
    /// Used when the content is in several non-contiguous slices
    ///
    /// # Panic
    ///
    /// May panic if it is not exhausted / empty
    #[inline]
    pub fn extend(&mut self, bytes: &'s [u8]) {
        debug_assert!(
            self.is_empty(),
            "current bytes must be processed to ensure we end at the right state"
        );
        self.bytes = bytes;
    }

    /// Report the bytes has been exhausted
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Create a [`Vec`] of the printable content
    #[inline]
    pub fn into_vec(self) -> Vec<u8> {
        let mut iter = self;
        let mut stripped = iter.next().unwrap_or_default().to_vec();
        for printable in iter {
            stripped.extend_from_slice(printable);
        }
        stripped
    }
}

impl<'s> Iterator for StrippedBytes<'s> {
    type Item = &'s [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        next_bytes(&mut self.bytes, &mut self.state, &mut self.utf8parser)
    }
}

/// Incrementally strip non-contiguous data
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct StripBytes {
    state: State,
    utf8parser: Utf8Parser,
}

impl StripBytes {
    /// Initial state
    pub fn new() -> Self {
        Default::default()
    }

    /// Strip the next segment of data
    ///
    /// Exhaust the iterator to advance the parser through the entire segment.
    pub fn strip_next<'s>(&'s mut self, bytes: &'s [u8]) -> StripBytesIter<'s> {
        StripBytesIter {
            bytes,
            state: &mut self.state,
            utf8parser: &mut self.utf8parser,
        }
    }
}

/// See [`StripBytes`]
#[derive(Debug, PartialEq, Eq)]
pub struct StripBytesIter<'s> {
    bytes: &'s [u8],
    state: &'s mut State,
    utf8parser: &'s mut Utf8Parser,
}

impl<'s> Iterator for StripBytesIter<'s> {
    type Item = &'s [u8];

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        next_bytes(&mut self.bytes, self.state, self.utf8parser)
    }
}

#[inline]
fn next_bytes<'s>(
    bytes: &mut &'s [u8],
    state: &mut State,
    utf8parser: &mut Utf8Parser,
) -> Option<&'s [u8]> {
    let mut start = None;
    let mut offset = 0;
    while offset < bytes.len() {
        let b = bytes[offset];
        if *state == State::Utf8 {
            let mut utf8_next = utf8parser.clone();
            match utf8_next.add(b) {
                step @ (Utf8Step::Pending | Utf8Step::Complete) => {
                    *utf8parser = utf8_next;
                    if step == Utf8Step::Complete {
                        *state = State::Ground;
                    }
                    start.get_or_insert(offset);
                    offset += 1;
                    continue;
                }
                Utf8Step::Invalid => {
                    // Keep bytes already yielded, but treat the offending
                    // byte as a fresh ANSI byte, including ESC and DEL.
                    if start.is_some() && !is_printable_bytes(state_change(State::Ground, b).1, b) {
                        // The byte that would invalidate UTF-8 belongs to the
                        // next span. Do not change state until it is consumed.
                        break;
                    }
                    *utf8parser = utf8_next;
                    *state = State::Ground;
                }
            }
        }

        let (next, action) = state_change(*state, b);
        if is_printable_bytes(action, b) {
            start.get_or_insert(offset);
            if next == State::Utf8 {
                utf8parser.add(b);
            }
        } else if start.is_some() {
            break;
        }
        if next != State::Anywhere {
            *state = next;
        }
        offset += 1;
    }
    let (consumed, remaining) = bytes.split_at(offset);
    *bytes = remaining;
    start.map(|start| &consumed[start..])
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct Utf8Parser {
    parser: utf8parse::Parser,
}

impl Utf8Parser {
    fn add(&mut self, byte: u8) -> Utf8Step {
        let mut step = Utf8Step::Pending;
        self.parser.advance(&mut VtUtf8Receiver(&mut step), byte);
        step
    }
}

#[derive(PartialEq, Eq)]
enum Utf8Step {
    Pending,
    Complete,
    Invalid,
}

struct VtUtf8Receiver<'a>(&'a mut Utf8Step);

impl utf8parse::Receiver for VtUtf8Receiver<'_> {
    fn codepoint(&mut self, _: char) {
        *self.0 = Utf8Step::Complete;
    }

    fn invalid_sequence(&mut self) {
        *self.0 = Utf8Step::Invalid;
    }
}

#[inline]
fn is_printable_bytes(action: Action, byte: u8) -> bool {
    // VT320 considered 0x7f to be `Print`able but we expect to be working in UTF-8 systems and not
    // ISO Latin-1, making it DEL and non-printable
    const DEL: u8 = 0x7f;

    // Continuations aren't included as they may also be control codes, requiring more context
    (action == Action::Print && byte != DEL)
        || action == Action::BeginUtf8
        || (action == Action::Execute && byte.is_ascii_whitespace())
}

#[cfg(test)]
mod test {
    use super::*;
    use proptest::prelude::*;

    /// Model based off full parser
    fn parser_strip(bytes: &[u8]) -> String {
        #[derive(Default)]
        struct Strip(String);
        impl Strip {
            fn with_capacity(capacity: usize) -> Self {
                Self(String::with_capacity(capacity))
            }
        }
        impl anstyle_parse::Perform for Strip {
            fn print(&mut self, c: char) {
                self.0.push(c);
            }

            fn execute(&mut self, byte: u8) {
                if byte.is_ascii_whitespace() {
                    self.0.push(byte as char);
                }
            }
        }

        let mut stripped = Strip::with_capacity(bytes.len());
        let mut parser = anstyle_parse::Parser::<anstyle_parse::DefaultCharAccumulator>::new();
        for byte in bytes {
            parser.advance(&mut stripped, *byte);
        }
        stripped.0
    }

    /// Model verifying incremental parsing
    fn strip_char(mut s: &str) -> String {
        let mut result = String::new();
        let mut state = StripStr::new();
        while !s.is_empty() {
            let mut indices = s.char_indices();
            indices.next(); // current
            let offset = indices.next().map(|(i, _)| i).unwrap_or_else(|| s.len());
            let (current, remainder) = s.split_at(offset);
            for printable in state.strip_next(current) {
                result.push_str(printable);
            }
            s = remainder;
        }
        result
    }

    /// Model verifying incremental parsing
    fn strip_byte(s: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        let mut state = StripBytes::default();
        for start in 0..s.len() {
            let current = &s[start..=start];
            for printable in state.strip_next(current) {
                result.extend(printable);
            }
        }
        result
    }

    #[test]
    fn test_strip_bytes_multibyte() {
        let bytes = [240, 145, 141, 139];
        let expected = parser_strip(&bytes);
        let actual = String::from_utf8(strip_bytes(&bytes).into_vec()).unwrap();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_strip_byte_multibyte() {
        let bytes = [240, 145, 141, 139];
        let expected = parser_strip(&bytes);
        let actual = String::from_utf8(strip_byte(&bytes).clone()).unwrap();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_strip_str_del() {
        let input = std::str::from_utf8(&[0x7f]).unwrap();
        let expected = "";
        let actual = strip_str(input).to_string();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_strip_byte_del() {
        let bytes = [0x7f];
        let expected = "";
        let actual = String::from_utf8(strip_byte(&bytes).clone()).unwrap();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_strip_str_handles_broken_sequence() {
        // valid utf8: \xc3\xb6 then \x1b then \xf0\x9f\x98\x80
        let s = "ö\x1b😀hello😀goodbye";
        let mut it = strip_str(s);
        assert_eq!("ö", it.next().unwrap());
        assert_eq!("ello😀goodbye", it.next().unwrap());
    }

    #[test]
    fn controls_are_incremental_and_whitespace_preserves_state() {
        for input in [
            "\x1b[3\t1mred",
            "\x1b[\n31mred",
            "\x1b]0;title hidden\x07text",
            "\x1bP1qhidden\x1b\\text",
            "ö\x1b(B😀",
        ] {
            let expected = parser_strip(input.as_bytes());
            for split in (0..=input.len()).filter(|i| input.is_char_boundary(*i)) {
                let mut state = StripStr::new();
                let mut actual = String::new();
                for chunk in [&input[..split], "", &input[split..]] {
                    actual.extend(state.strip_next(chunk));
                }
                assert_eq!(expected, actual, "{input:?} at {split}");
            }
            for split in 0..=input.len() {
                let mut state = StripBytes::new();
                let mut actual = Vec::new();
                for chunk in [&input.as_bytes()[..split], &[], &input.as_bytes()[split..]] {
                    for span in state.strip_next(chunk) {
                        actual.extend_from_slice(span);
                    }
                }
                assert_eq!(expected.as_bytes(), actual, "{input:?} at {split}");
            }
        }
    }

    #[test]
    fn malformed_utf8_does_not_hide_controls() {
        for tail in [
            &b"\x1b[31mX"[..],
            &b"\x07X"[..],
            &b"\x00X"[..],
            &b"\x7fX"[..],
        ] {
            let input = [&[0xc2][..], tail].concat();
            assert_eq!([0xc2, b'X'], strip_bytes(&input).into_vec().as_slice());
            assert_eq!([0xc2, b'X'], strip_byte(&input).as_slice());
        }
        assert_eq!(
            b"\xc2\xc3\xb6",
            strip_bytes(b"\xc2\xc3\xb6").into_vec().as_slice()
        );
    }

    #[test]
    fn display_formats_visible_value_once() {
        let stripped = strip_str("\x1b[31mA\x1b[0mé");
        assert_eq!(format!("{:*>8.1}", "Aé"), format!("{stripped:*>8.1}"));
        assert_eq!(format!("{:^7}", "Aé"), format!("{stripped:^7}"));
        assert_eq!("", format!("{stripped:.0}"));
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn strip_str_no_escapes(s in "\\PC*") {
            let expected = parser_strip(s.as_bytes());
            let actual = strip_str(&s).to_string();
            assert_eq!(expected, actual);
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn strip_char_no_escapes(s in "\\PC*") {
            let expected = parser_strip(s.as_bytes());
            let actual = strip_char(&s);
            assert_eq!(expected, actual);
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn strip_bytes_no_escapes(s in "\\PC*") {
            dbg!(&s);
            dbg!(s.as_bytes());
            let expected = parser_strip(s.as_bytes());
            let actual = String::from_utf8(strip_bytes(s.as_bytes()).into_vec()).unwrap();
            assert_eq!(expected, actual);
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn strip_byte_no_escapes(s in "\\PC*") {
            dbg!(&s);
            dbg!(s.as_bytes());
            let expected = parser_strip(s.as_bytes());
            let actual = String::from_utf8(strip_byte(s.as_bytes()).clone()).unwrap();
            assert_eq!(expected, actual);
        }
    }
}
