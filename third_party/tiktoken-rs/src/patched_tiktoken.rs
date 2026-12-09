use super::vendor_tiktoken::*;
use anyhow::Result;
use anyhow::anyhow;
use rustc_hash::FxHashMap as HashMap;
use std::collections::HashSet;

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Rank {}
    impl Sealed for usize {}
    impl Sealed for u64 {}
    impl Sealed for i64 {}
}

/// Lossless conversion from [`Rank`] (`u32`) to a wider integer type.
///
/// This trait is used by the generic encoding methods
/// ([`encode_ordinary_as`](CoreBPE::encode_ordinary_as), etc.) so callers
/// can obtain tokens in whichever integer type their downstream code
/// expects (e.g. `usize` for indexing, `u64` for ML frameworks).
///
/// This trait is sealed and cannot be implemented outside this crate.
/// Implementations exist for `u32` (identity), `usize`, `u64`, and `i64`.
pub trait FromRank: sealed::Sealed {
    fn from_rank(rank: Rank) -> Self;
}

impl FromRank for Rank {
    #[inline]
    fn from_rank(rank: Rank) -> Self {
        rank
    }
}

impl FromRank for usize {
    #[inline]
    fn from_rank(rank: Rank) -> Self {
        rank as usize
    }
}

impl FromRank for u64 {
    #[inline]
    fn from_rank(rank: Rank) -> Self {
        u64::from(rank)
    }
}

impl FromRank for i64 {
    #[inline]
    fn from_rank(rank: Rank) -> Self {
        i64::from(rank)
    }
}

/// Rust API
impl CoreBPE {
    // ====================
    // Encoding
    // ====================

    // This function a copy of the similar function in python API, but it return
    // Rust's results and errors
    pub fn new(
        encoder: HashMap<Vec<u8>, Rank>,
        special_tokens_encoder: HashMap<String, Rank>,
        pattern: &str,
    ) -> Result<Self> {
        Self::build(encoder, special_tokens_encoder, pattern)
    }

    // ====================
    // Generic encoding
    // ====================

    /// Like [`encode_ordinary`](CoreBPE::encode_ordinary), but converts each
    /// token from [`Rank`] (`u32`) into `T`.
    ///
    /// This is useful when you need tokens in a different integer type
    /// (e.g. `usize` for indexing, or `u64` for ML frameworks).
    ///
    /// # Examples
    ///
    /// ```
    /// use tiktoken_rs::cl100k_base;
    ///
    /// let bpe = cl100k_base().unwrap();
    /// let tokens: Vec<usize> = bpe.encode_ordinary_as("hello world");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics on tokenization failure. Use `try_encode_ordinary` for a checked alternative.
    pub fn encode_ordinary_as<T: FromRank>(&self, text: &str) -> Vec<T> {
        let mut tokens = Vec::new();
        self.visit_ordinary(text, |rank| tokens.push(T::from_rank(rank)))
            .expect("ordinary tokenization failed");
        tokens
    }

    /// Like [`encode_with_special_tokens`](CoreBPE::encode_with_special_tokens),
    /// but converts each token from [`Rank`] (`u32`) into `T`.
    ///
    /// # Examples
    ///
    /// ```
    /// use tiktoken_rs::cl100k_base;
    ///
    /// let bpe = cl100k_base().unwrap();
    /// let tokens: Vec<u64> = bpe.encode_with_special_tokens_as("hello <|endoftext|>");
    /// ```
    ///
    /// # Panics
    ///
    /// Panics on tokenization failure. Use `try_encode_with_special_tokens` for a checked alternative.
    pub fn encode_with_special_tokens_as<T: FromRank>(&self, text: &str) -> Vec<T> {
        let mut tokens = Vec::new();
        self.visit_encoded(text, None, |rank| tokens.push(T::from_rank(rank)))
            .expect("special-token encoding failed");
        tokens
    }

    /// Like [`encode`](CoreBPE::encode), but converts each token from
    /// [`Rank`] (`u32`) into `T`.
    ///
    /// Returns the same diagnostic as [`encode`](CoreBPE::encode) if tokenization
    /// fails, preserving the underlying regex error in the error chain.
    pub fn encode_as<T: FromRank>(
        &self,
        text: &str,
        allowed_special: &HashSet<&str>,
    ) -> Result<(Vec<T>, usize)> {
        let mut tokens = Vec::new();
        let last_piece_token_len = self.visit_encoded(text, Some(allowed_special), |rank| {
            tokens.push(T::from_rank(rank))
        })?;
        Ok((tokens, last_piece_token_len))
    }

    // ====================
    // Counting
    // ====================

    /// Returns the number of tokens that `encode_ordinary` would produce,
    /// without returning the token list itself.
    ///
    /// Equivalent to `self.encode_ordinary(text).len()`.
    ///
    /// # Panics
    ///
    /// Panics on tokenization failure. Use [`Self::try_count_ordinary`] to return the error.
    pub fn count_ordinary(&self, text: &str) -> usize {
        self.try_count_ordinary(text)
            .expect("ordinary tokenization failed")
    }

    /// Count ordinary tokens without allocating a token list.
    pub fn try_count_ordinary(&self, text: &str) -> Result<usize, EncodeError> {
        let mut count = 0;
        self.visit_ordinary(text, |_| count += 1)?;
        Ok(count)
    }

    /// Returns the number of tokens that `encode` would produce for the given
    /// `allowed_special` set, without returning the token list itself.
    ///
    /// Equivalent to `self.encode(text, allowed_special)?.0.len()`.
    pub fn count(&self, text: &str, allowed_special: &HashSet<&str>) -> Result<usize> {
        let mut count = 0;
        self.visit_encoded(text, Some(allowed_special), |_| count += 1)?;
        Ok(count)
    }

    /// Returns the number of tokens that `encode_with_special_tokens` would
    /// produce, without returning the token list itself.
    ///
    /// Equivalent to `self.encode_with_special_tokens(text).len()`.
    ///
    /// # Panics
    ///
    /// Panics on tokenization failure. Use [`Self::try_count_with_special_tokens`] to return the error.
    pub fn count_with_special_tokens(&self, text: &str) -> usize {
        self.try_count_with_special_tokens(text)
            .expect("special-token encoding failed")
    }

    /// Count tokens with all registered specials allowed, without allocating a token list.
    pub fn try_count_with_special_tokens(&self, text: &str) -> Result<usize, EncodeError> {
        let mut count = 0;
        self.visit_encoded(text, None, |_| count += 1)?;
        Ok(count)
    }

    // ====================
    // Decoding
    // ====================

    /// Decode a vector of tokens into a valid UTF-8 string.
    ///
    /// Use [`Self::decode_bytes`] to decode without UTF-8 validation.
    pub fn decode(&self, tokens: &[Rank]) -> Result<String> {
        String::from_utf8(self.decode_bytes(tokens)?).map_err(|error| {
            let message = format!("Unable to decode into a valid UTF-8 string: {error}");
            anyhow::Error::new(error).context(message)
        })
    }

    /// Return the borrowed bytes of a single token. Special aliases decode to the canonical
    /// spelling, as with [`Self::decode_bytes`].
    pub fn decode_token_bytes(&self, token: Rank) -> Result<&[u8], DecodeKeyError> {
        self.decoder
            .get(&token)
            .or_else(|| self.special_tokens_decoder.get(&token))
            .map(|bytes| bytes.as_ref())
            .ok_or(DecodeKeyError { token })
    }

    /// Decode each token independently into an owned byte vector.
    ///
    /// # Panics
    ///
    /// The iterator panics on an unknown rank. Use [`Self::decode_token_bytes`] for checked,
    /// borrowed decoding.
    pub fn _decode_native_and_split(
        &self,
        tokens: Vec<Rank>,
    ) -> impl Iterator<Item = Vec<u8>> + '_ {
        tokens.into_iter().map(|token| {
            self.decode_token_bytes(token)
                .expect("unknown token rank")
                .to_vec()
        })
    }

    /// Split text into the original borrowed bytes of each BPE token.
    ///
    /// Token boundaries may split a UTF-8 character. Concatenating these bytes reproduces the
    /// original input, including the original spelling of any special-token aliases. Tokenization
    /// and collection of boundary offsets are eager; yielded slices don't copy any text.
    pub fn split_by_token_bytes<'a>(
        &self,
        text: &'a str,
        use_special_tokens: bool,
    ) -> Result<impl Iterator<Item = &'a [u8]> + use<'a>> {
        let ordinary = HashSet::new();
        let allowed_special = if use_special_tokens {
            None
        } else {
            Some(&ordinary)
        };
        let mut ends = Vec::new();
        let mut end = 0;
        let mut contiguous = true;
        self.visit_encoded_pieces(text, allowed_special, |_, start, width| {
            contiguous &= start == end;
            end = start + width;
            ends.push(end);
        })?;
        if !contiguous || end != text.len() {
            return Err(anyhow!("tokenizer did not cover the input text"));
        }
        let mut start = 0;
        Ok(ends.into_iter().map(move |end| {
            let bytes = &text.as_bytes()[start..end];
            start = end;
            bytes
        }))
    }

    /// Split text at BPE token boundaries that are also UTF-8 character boundaries.
    ///
    /// Adjacent tokens are grouped whenever a token boundary falls inside a UTF-8 character. The
    /// returned strings concatenate to the input, but their count may be less than the token count.
    /// Use [`Self::split_by_token_bytes`] to retrieve every token's original bytes.
    ///
    /// # Examples
    ///
    /// ```
    ///     use tiktoken_rs::cl100k_base;
    ///     let bpe = cl100k_base().unwrap();
    ///     let tokenized: Result<Vec<_>, _> = bpe
    ///         .split_by_token("This is a test         with a lot of spaces", true);
    ///     let tokenized = tokenized.unwrap();
    ///     assert_eq!(
    ///         tokenized,
    ///         vec!["This", " is", " a", " test", "        ", " with", " a", " lot", " of", " spaces"]
    ///     );
    /// ```
    ///
    /// # Arguments
    ///
    /// * text: A string slice containing the text to be tokenized.
    /// * use_special_tokens: A boolean indicating whether to use the special tokens in the BPE model.
    ///
    /// # Returns
    ///
    /// Returns an error if tokenization fails or the regex does not cover the entire input.
    ///
    pub fn split_by_token<'a>(
        &'a self,
        text: &'a str,
        use_special_tokens: bool,
    ) -> Result<Vec<String>> {
        self.split_by_token_iter(text, use_special_tokens).collect()
    }

    /// Iterate the same UTF-8 groups as [`Self::split_by_token`].
    ///
    /// The entire input is tokenized before iteration. On a tokenization or coverage failure,
    /// the iterator yields one error and then terminates.
    pub fn split_by_token_iter<'a>(
        &'a self,
        text: &'a str,
        use_special_tokens: bool,
    ) -> impl Iterator<Item = Result<String>> + 'a {
        let (mut bytes, mut error) = match self.split_by_token_bytes(text, use_special_tokens) {
            Ok(bytes) => (Some(bytes), None),
            Err(error) => (None, Some(error)),
        };
        let mut start = 0;
        let mut end = 0;
        std::iter::from_fn(move || {
            if let Some(error) = error.take() {
                return Some(Err(error));
            }
            for token in bytes.as_mut()? {
                end += token.len();
                if text.is_char_boundary(end) {
                    let result = text[start..end].to_owned();
                    start = end;
                    return Some(Ok(result));
                }
            }
            None
        })
    }

    /// Tokenize a string and return the decoded tokens using the correct BPE model.
    /// This method is equivalent to `split_by_token(text, false)`.
    pub fn split_by_token_ordinary<'a>(&'a self, text: &'a str) -> Result<Vec<String>> {
        self.split_by_token(text, false)
    }

    /// Iterator for decoding and splitting a String.
    /// This method is equivalent to `split_by_token_iter(text, false)`.
    pub fn split_by_token_ordinary_iter<'a>(
        &'a self,
        text: &'a str,
    ) -> impl Iterator<Item = Result<String>> + 'a {
        self.split_by_token_iter(text, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_groups_and_token_bytes_preserve_unicode() {
        for bpe in [
            crate::r50k_base_singleton(),
            crate::p50k_base_singleton(),
            crate::cl100k_base_singleton(),
            crate::o200k_base_singleton(),
        ] {
            for text in ["", "🙂", "😎", "Crème 雪 العربية देवनागरी 🫠"]
            {
                let strings = bpe.split_by_token(text, false).unwrap();
                assert_eq!(strings.concat(), text);
                let bytes: Vec<_> = bpe.split_by_token_bytes(text, false).unwrap().collect();
                assert_eq!(bytes.concat(), text.as_bytes());
                assert_eq!(bytes.len(), bpe.count_ordinary(text));
            }
        }

        let cl100k = crate::cl100k_base_singleton();
        let split: Vec<_> = cl100k.split_by_token_bytes("🙂", false).unwrap().collect();
        assert_eq!(split, [&[0xf0, 0x9f][..], &[0x99, 0x82]]);
        assert_eq!(cl100k.split_by_token("🙂", false).unwrap(), ["🙂"]);
        let o200k = crate::o200k_base_singleton();
        assert_eq!(o200k.count_ordinary("😎"), 2);
        assert_eq!(o200k.split_by_token_ordinary("😎").unwrap(), ["😎"]);
    }

    #[test]
    fn byte_splits_preserve_original_special_alias_spelling() {
        let bpe = crate::o200k_harmony_singleton();
        for alias in ["<|endofprompt|>", "<|reserved_200018|>"] {
            let text = format!("🙂{alias}😎");
            let split: Vec<_> = bpe.split_by_token_bytes(&text, true).unwrap().collect();
            assert!(split.contains(&alias.as_bytes()));
            assert_eq!(split.concat(), text.as_bytes());
            assert_eq!(bpe.split_by_token(&text, true).unwrap().concat(), text);
        }
    }

    #[test]
    fn checked_token_decode_and_generic_count_preserve_valid_results() {
        let bpe = crate::cl100k_base_singleton();
        let text = "hello <|endoftext|> 🙂";
        let allowed = bpe.special_tokens();
        let (tokens, last) = bpe.encode(text, &allowed).unwrap();
        let expected: Vec<_> = tokens.iter().copied().map(u64::from).collect();
        assert_eq!(
            bpe.encode_as::<u64>(text, &allowed).unwrap(),
            (expected.clone(), last)
        );
        assert_eq!(bpe.encode_with_special_tokens_as::<u64>(text), expected);
        assert_eq!(bpe.count(text, &allowed).unwrap(), tokens.len());
        assert_eq!(bpe.count_with_special_tokens(text), tokens.len());
        assert_eq!(bpe.decode_token_bytes(15339).unwrap(), b"hello");
        assert_eq!(bpe.decode_token_bytes(100257).unwrap(), b"<|endoftext|>");
        assert_eq!(
            bpe.decode_token_bytes(Rank::MAX).unwrap_err().token,
            Rank::MAX
        );
    }
}
