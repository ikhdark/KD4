use crate::tokenizer::Tokenizer;
use fxhash::{hash, hash32, hash64};
#[cfg(feature = "parallelism")]
use rayon::prelude::*;
use std::{
    collections::HashMap,
    fmt::{self, Debug, Display},
    hash::Hash,
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

pub type DefaultTokenEmbedder = u32;
pub type DefaultEmbeddingSpace = u32;

/// The default tokenizer is available via the `default_tokenizer` feature. It should fit most
/// use-cases. It splits on whitespace and punctuation, removes stop words and stems the
/// remaining words. It can also detect languages via the `language_detection` feature. This crate
/// uses `DefaultTokenizer` as the default concrete type for things that are generic
/// over a `Tokenizer`.
#[cfg(feature = "default_tokenizer")]
pub type DefaultTokenizer = crate::default_tokenizer::DefaultTokenizer;

/// A dummy type to represent the absence of a default tokenizer. If a compile error led you here,
/// you either need to enable the `default_tokenizer` feature, or specify your custom tokenizer as
/// a type parameter to whatever you're trying to construct.
#[cfg(not(feature = "default_tokenizer"))]
pub struct NoDefaultTokenizer {}
/// The default tokenizer is available via the `default_tokenizer` feature. It should fit most
/// use-cases. It splits on whitespace and punctuation, removes stop words and stems the
/// remaining words. It can also detect languages via the `language_detection` feature. This crate
/// uses `DefaultTokenizer` as the default concrete type for things that are generic
/// over a `Tokenizer`.
#[cfg(not(feature = "default_tokenizer"))]
pub type DefaultTokenizer = NoDefaultTokenizer;

/// Represents a token embedded in a D-dimensional space.
#[derive(PartialEq, Debug, Clone, PartialOrd)]
pub struct TokenEmbedding<D = DefaultEmbeddingSpace> {
    /// The index of the token in the embedding space.
    pub index: D,
    /// The value of the token in the embedding space.
    pub value: f32,
}

impl<D: Debug> Display for TokenEmbedding<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// Represents a document embedded in a D-dimensional space.
#[derive(PartialEq, Debug, Clone, PartialOrd)]
pub struct Embedding<D = DefaultEmbeddingSpace>(pub Vec<TokenEmbedding<D>>);

impl<D> Deref for Embedding<D> {
    type Target = Vec<TokenEmbedding<D>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<D> DerefMut for Embedding<D> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<D> Embedding<D> {
    /// Returns an iterator over the indices of the embedding.
    pub fn indices(&self) -> impl Iterator<Item = &D> {
        self.iter().map(|TokenEmbedding { index, .. }| index)
    }

    /// Returns an iterator over the values of the embedding.
    pub fn values(&self) -> impl Iterator<Item = &f32> {
        self.iter().map(|TokenEmbedding { value, .. }| value)
    }
}

impl<D: Debug> Display for Embedding<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// A trait for embedding. Implement this to customise the embedding space and function.
pub trait TokenEmbedder {
    /// The output type of the embedder, i.e., the embedding space.
    type EmbeddingSpace;
    /// Embeds a token into the embedding space.
    fn embed(token: &str) -> Self::EmbeddingSpace;

    /// Whether in-memory search should use exact tokens instead of embedding coordinates.
    ///
    /// Built-in hash embedders use exact token identity in search to avoid collisions. Custom
    /// embedders continue to define token equivalence by their coordinates unless they override
    /// this method. This does not change the coordinates returned by [Embedder::embed].
    fn uses_exact_search_tokens() -> bool {
        false
    }
}

impl TokenEmbedder for u32 {
    type EmbeddingSpace = Self;
    fn embed(token: &str) -> u32 {
        hash32(token)
    }

    fn uses_exact_search_tokens() -> bool {
        true
    }
}

impl TokenEmbedder for u64 {
    type EmbeddingSpace = Self;
    fn embed(token: &str) -> u64 {
        hash64(token)
    }

    fn uses_exact_search_tokens() -> bool {
        true
    }
}

impl TokenEmbedder for usize {
    type EmbeddingSpace = Self;
    fn embed(token: &str) -> usize {
        hash(token)
    }

    fn uses_exact_search_tokens() -> bool {
        true
    }
}

/// Creates sparse embeddings from text. D is the type of the token embedder and T is the type of
/// the tokenizer.
#[derive(Debug)]
pub struct Embedder<D = DefaultTokenEmbedder, T = DefaultTokenizer> {
    tokenizer: T,
    k1: f32,
    b: f32,
    avgdl: f32,
    token_embedder_type: PhantomData<D>,
}

const FALLBACK_AVGDL: f32 = 256.0;
const DEFAULT_K1: f32 = 1.2;
const DEFAULT_B: f32 = 0.75;

pub(crate) fn mean_length(total: u128, count: usize) -> f32 {
    if count == 0 {
        0.0
    } else {
        (total as f64 / count as f64) as f32
    }
}

impl<D, T> Embedder<D, T> {
    /// Returns the effective average document length used by the embedder.
    pub fn avgdl(&self) -> f32 {
        self.avgdl
    }

    pub(crate) fn tokenize(&self, text: &str) -> Vec<String>
    where
        T: Tokenizer,
    {
        self.tokenizer.tokenize(text)
    }

    pub(crate) fn weight(&self, count: usize, length: usize) -> f32 {
        if self.k1 == 0.0 {
            return 1.0;
        }

        let frequency = count as f32;
        let normalization = if self.b == 0.0 {
            1.0
        } else {
            1.0 - self.b + self.b * (length as f32 / self.avgdl)
        };
        let numerator = frequency * (self.k1 + 1.0);
        let denominator = frequency + self.k1 * normalization;
        if numerator.is_finite() && denominator.is_finite() {
            // Preserve existing public weights in the ordinary, finite f32 path.
            return numerator / denominator;
        }

        let (frequency, k1, b) = (count as f64, self.k1 as f64, self.b as f64);
        let normalization = if b == 0.0 {
            1.0
        } else {
            1.0 - b + b * (length as f64 / self.avgdl as f64)
        };
        (frequency * (k1 + 1.0) / (frequency + k1 * normalization)) as f32
    }

    /// Embeds the given text into the embedding space. The result contains one coordinate per
    /// token occurrence in tokenizer order, including repeated coordinates, for compatibility.
    pub fn embed(&self, text: &str) -> Embedding<D::EmbeddingSpace>
    where
        D: TokenEmbedder,
        D::EmbeddingSpace: Eq + Hash,
        T: Tokenizer,
    {
        let tokens = self.tokenize(text);
        let mut embedding = tokens
            .iter()
            .map(|token| TokenEmbedding {
                index: D::embed(token),
                value: 0.0,
            })
            .collect::<Vec<_>>();
        let values: Vec<f32> = {
            let mut terms = HashMap::new();
            for token in &embedding {
                terms.entry(&token.index).or_insert((0usize, 0.0)).0 += 1;
            }
            for (count, weight) in terms.values_mut() {
                *weight = self.weight(*count, embedding.len());
            }
            embedding
                .iter()
                .map(|token| terms[&token.index].1)
                .collect()
        };
        for (token, value) in embedding.iter_mut().zip(values) {
            token.value = value;
        }
        Embedding(embedding)
    }
}

/// A consuming builder for Embedder.
pub struct EmbedderBuilder<D = DefaultTokenEmbedder, T = DefaultTokenizer> {
    k1: f32,
    b: f32,
    avgdl: f32,
    corpus_fit: Option<CorpusFit<T>>,
    tokenizer: T,
    token_embedder_type: PhantomData<D>,
}

struct CorpusFit<T> {
    corpus: Vec<String>,
    average: fn(&T, &[String]) -> f32,
}

impl<D, T> EmbedderBuilder<D, T> {
    /// Constructs a new EmbedderBuilder with the given average document length. Use this if you
    /// know the average document length in advance. If you don't, but you have your full corpus
    /// ahead of time, use `with_fit_to_corpus` or `with_tokenizer_and_fit_to_corpus` instead.
    ///
    /// Nonpositive or nonfinite values use an effective `avgdl` of 256. With `b` set to zero,
    /// document weights do not depend on `avgdl`.
    pub fn with_avgdl(avgdl: f32) -> EmbedderBuilder<D, T>
    where
        T: Default,
    {
        Self::from_tokenizer(T::default()).avgdl(avgdl)
    }

    pub(crate) fn from_tokenizer(tokenizer: T) -> Self {
        Self {
            k1: DEFAULT_K1,
            b: DEFAULT_B,
            avgdl: FALLBACK_AVGDL,
            corpus_fit: None,
            tokenizer,
            token_embedder_type: PhantomData,
        }
    }

    pub(crate) fn tokenizer_ref(&self) -> &T {
        &self.tokenizer
    }

    /// Constructs an EmbedderBuilder that fits the average document length at build time using
    /// the final tokenizer. The builder retains a copy of the corpus until build or an explicit
    /// average override. The `parallelism` feature parallelizes corpus analysis.
    #[cfg(not(feature = "parallelism"))]
    pub fn with_tokenizer_and_fit_to_corpus(tokenizer: T, corpus: &[&str]) -> Self
    where
        T: Tokenizer,
    {
        Self::fit_with(tokenizer, corpus, |tokenizer, corpus| {
            let total = corpus
                .iter()
                .map(|doc| tokenizer.tokenize(doc).len() as u128)
                .sum();
            mean_length(total, corpus.len())
        })
    }

    /// Fits the average at build time using the final tokenizer and parallel corpus analysis.
    #[cfg(feature = "parallelism")]
    pub fn with_tokenizer_and_fit_to_corpus(tokenizer: T, corpus: &[&str]) -> Self
    where
        T: Tokenizer + Sync,
    {
        Self::fit_with(tokenizer, corpus, |tokenizer, corpus| {
            let total = corpus
                .par_iter()
                .map(|doc| tokenizer.tokenize(doc).len() as u128)
                .sum();
            mean_length(total, corpus.len())
        })
    }

    fn fit_with(tokenizer: T, corpus: &[&str], average: fn(&T, &[String]) -> f32) -> Self {
        Self {
            corpus_fit: Some(CorpusFit {
                corpus: corpus.iter().map(|doc| (*doc).to_owned()).collect(),
                average,
            }),
            ..Self::from_tokenizer(tokenizer)
        }
    }

    /// Sets the k1 parameter. Nonfinite or negative values use the default, 1.2.
    pub fn k1(self, k1: f32) -> EmbedderBuilder<D, T> {
        EmbedderBuilder { k1, ..self }
    }

    /// Sets the b parameter. Values outside the finite range 0 to 1 use the default, 0.75.
    pub fn b(self, b: f32) -> EmbedderBuilder<D, T> {
        EmbedderBuilder { b, ..self }
    }

    /// Overrides corpus fitting with a fixed average document length.
    /// Nonpositive or nonfinite values use an effective average of 256.
    pub fn avgdl(self, avgdl: f32) -> EmbedderBuilder<D, T> {
        EmbedderBuilder {
            avgdl,
            corpus_fit: None,
            ..self
        }
    }

    /// Sets the tokenizer used for both fitting (if requested) and embedding.
    pub fn tokenizer(self, tokenizer: T) -> EmbedderBuilder<D, T> {
        EmbedderBuilder { tokenizer, ..self }
    }

    /// Builds the Embedder, fitting its corpus if requested.
    pub fn build(self) -> Embedder<D, T> {
        let avgdl = match self.corpus_fit {
            Some(fit) => (fit.average)(&self.tokenizer, &fit.corpus),
            None => self.avgdl,
        };
        Embedder {
            tokenizer: self.tokenizer,
            k1: if self.k1.is_finite() && self.k1 >= 0.0 {
                self.k1
            } else {
                DEFAULT_K1
            },
            b: if (0.0..=1.0).contains(&self.b) {
                self.b
            } else {
                DEFAULT_B
            },
            avgdl: if avgdl.is_finite() && avgdl > 0.0 {
                avgdl
            } else {
                FALLBACK_AVGDL
            },
            token_embedder_type: PhantomData,
        }
    }
}

#[cfg(feature = "default_tokenizer")]
impl<D> EmbedderBuilder<D, DefaultTokenizer> {
    /// Constructs an EmbedderBuilder that fits the average document length at build time.
    /// This starts with the default tokenizer configured with the input language mode.
    /// The `parallelism` feature parallelizes corpus analysis.
    pub fn with_fit_to_corpus(
        language_mode: impl Into<crate::LanguageMode>,
        corpus: &[&str],
    ) -> EmbedderBuilder<D, DefaultTokenizer> {
        let tokenizer = DefaultTokenizer::new(language_mode);
        EmbedderBuilder::with_tokenizer_and_fit_to_corpus(tokenizer, corpus)
    }

    /// Sets the language mode used for both fitting (if requested) and embedding.
    pub fn language_mode(
        self,
        language_mode: impl Into<crate::LanguageMode>,
    ) -> EmbedderBuilder<D, DefaultTokenizer> {
        self.tokenizer(DefaultTokenizer::new(language_mode))
    }
}
