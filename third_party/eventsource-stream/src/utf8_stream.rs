#[cfg(not(feature = "std"))]
use alloc::string::{FromUtf8Error, String};

#[cfg(feature = "std")]
use std::string::FromUtf8Error;

use core::str;

#[derive(Default)]
pub(crate) struct Utf8Decoder {
    // An incomplete Unicode scalar can retain at most three bytes.
    prefix: [u8; 4],
    len: usize,
}

impl Utf8Decoder {
    /// Borrow a complete fragment when possible. If split scalars need
    /// assembling, or a permanent error follows valid text, append the valid
    /// text to scratch instead.
    pub(crate) fn decode_borrowed<'a>(
        &mut self,
        bytes: &'a [u8],
        text: &mut String,
    ) -> Result<Option<&'a str>, FromUtf8Error> {
        if self.len == 0 {
            self.decode_at_boundary(bytes, text)
        } else {
            self.decode(bytes, text)?;
            Ok(None)
        }
    }

    fn decode(
        &mut self,
        mut bytes: &[u8],
        text: &mut String,
    ) -> Result<(), FromUtf8Error> {
        while self.len != 0 && !bytes.is_empty() {
            self.prefix[self.len] = bytes[0];
            self.len += 1;
            bytes = &bytes[1..];
            match str::from_utf8(&self.prefix[..self.len]) {
                Ok(scalar) => {
                    text.push_str(scalar);
                    self.len = 0;
                }
                Err(err) if err.error_len().is_some() => {
                    return Err(invalid(&self.prefix[..self.len]));
                }
                Err(_) => {}
            }
        }

        if let Some(valid) = self.decode_at_boundary(bytes, text)? {
            text.push_str(valid);
        }
        Ok(())
    }

    fn decode_at_boundary<'a>(
        &mut self,
        bytes: &'a [u8],
        text: &mut String,
    ) -> Result<Option<&'a str>, FromUtf8Error> {
        match str::from_utf8(bytes) {
            Ok(valid) => Ok(Some(valid)),
            Err(err) => {
                let (valid, suffix) = bytes.split_at(err.valid_up_to());
                // SAFETY: valid_up_to explicitly identifies a valid UTF-8 prefix.
                text.push_str(unsafe { str::from_utf8_unchecked(valid) });
                if err.error_len().is_some() {
                    // Preserve enough context to distinguish a permanent error
                    // from an incomplete scalar without owning the rest of the chunk.
                    return Err(invalid(&suffix[..suffix.len().min(4)]));
                }
                self.prefix[..suffix.len()].copy_from_slice(suffix);
                self.len = suffix.len();
                Ok(None)
            }
        }
    }

    pub(crate) fn finish(&self) -> Result<(), FromUtf8Error> {
        if self.len == 0 {
            Ok(())
        } else {
            Err(invalid(&self.prefix[..self.len]))
        }
    }
}

fn invalid(bytes: &[u8]) -> FromUtf8Error {
    String::from_utf8(bytes.to_vec()).unwrap_err()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_fragments_and_split_scalars() {
        let mut decoder = Utf8Decoder::default();
        let mut text = String::new();
        for bytes in [b"Hello".as_slice(), b"", b", world!"] {
            decoder.decode(bytes, &mut text).unwrap();
        }
        decoder.finish().unwrap();
        assert_eq!(text, "Hello, world!");
        text.clear();
        for (bytes, expect) in [
            (b"\xf0\x9f".as_slice(), ""),
            (b"\x91\x8d\xf0\x9f\x91\x8d", "👍👍"),
        ] {
            decoder.decode(bytes, &mut text).unwrap();
            assert_eq!(text, expect);
        }
        decoder.finish().unwrap();
    }

    #[test]
    fn incomplete_is_distinct_from_permanently_invalid() {
        for (fragments, expected) in [
            ([b"".as_slice(), b"\xf0\x9f"], ""),
            ([b"\xf0\x9f".as_slice(), b"\x91\x8d\xf0\x9f\x91"], "👍"),
        ] {
            let mut decoder = Utf8Decoder::default();
            let mut text = String::new();
            for fragment in fragments {
                decoder.decode(fragment, &mut text).unwrap();
                assert!(decoder.len <= 3);
            }
            assert_eq!(text, expected);
            assert_eq!(decoder.finish().unwrap_err().utf8_error().error_len(), None);
        }
        for bytes in [
            b"valid\xffbad".as_slice(),
            b"valid\xe2bad",
            b"valid\xf0\x9f\x91bad",
        ] {
            for split in 0..=bytes.len() {
                let mut decoder = Utf8Decoder::default();
                let mut text = String::new();
                let result = decoder
                    .decode(&bytes[..split], &mut text)
                    .and_then(|()| decoder.decode(&bytes[split..], &mut text));
                assert!(result.unwrap_err().utf8_error().error_len().is_some());
                assert_eq!(text, "valid");
            }
        }
    }
}
