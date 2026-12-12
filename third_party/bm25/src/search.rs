use crate::DefaultTokenizer;
use crate::{
    embedder::{mean_length, DefaultTokenEmbedder, Embedder, EmbedderBuilder, TokenEmbedder},
    scorer::Scorer,
    Tokenizer,
};
#[cfg(feature = "parallelism")]
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Display},
    hash::Hash,
};

/// A document that you can insert into a search engine. K is the type of the document id. Note
/// that it is more effient to use a numeric type.
#[derive(Eq, PartialEq, Debug, Clone, PartialOrd, Hash)]
pub struct Document<K> {
    /// A unique identifier for the document.
    pub id: K,
    /// The contents of the document.
    pub contents: String,
}

impl<K> Display for Document<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.contents)
    }
}

impl<K> Document<K> {
    /// Creates a new document with the given id and contents.
    pub fn new(id: K, contents: impl Into<String>) -> Document<K> {
        Document {
            id,
            contents: contents.into(),
        }
    }
}

/// A search result, containing a document and its BM25 score.
#[derive(PartialEq, Debug, Clone)]
pub struct SearchResult<K> {
    /// The document that was found.
    pub document: Document<K>,
    /// The BM25 score of the document. A higher score means the document is more relevant to the
    /// query.
    pub score: f32,
}

#[derive(Eq, Hash, PartialEq, Clone)]
enum SearchTerm<D> {
    Token(String),
    Coordinate(D),
}

impl<D> SearchTerm<D> {
    fn new<E: TokenEmbedder<EmbeddingSpace = D>>(token: String) -> Self {
        if E::uses_exact_search_tokens() {
            Self::Token(token)
        } else {
            Self::Coordinate(E::embed(&token))
        }
    }
}

struct PreparedDocument {
    length: usize,
    frequencies: HashMap<String, usize>,
}

impl PreparedDocument {
    fn new(tokens: Vec<String>) -> Self {
        let length = tokens.len();
        let mut frequencies = HashMap::new();
        for token in tokens {
            *frequencies.entry(token).or_default() += 1;
        }
        Self {
            length,
            frequencies,
        }
    }

    fn weights<D, T>(self, embedder: &Embedder<D, T>) -> HashMap<SearchTerm<D::EmbeddingSpace>, f32>
    where
        D: TokenEmbedder,
        D::EmbeddingSpace: Eq + Hash,
    {
        let Self {
            length,
            frequencies,
        } = self;
        if D::uses_exact_search_tokens() {
            return frequencies
                .into_iter()
                .map(|(token, count)| (SearchTerm::Token(token), embedder.weight(count, length)))
                .collect();
        }

        // Custom embedders may intentionally map different tokens to the same coordinate.
        let mut counts = HashMap::new();
        for (token, count) in frequencies {
            *counts.entry(D::embed(&token)).or_default() += count;
        }
        counts
            .into_iter()
            .map(|(index, count)| {
                (
                    SearchTerm::Coordinate(index),
                    embedder.weight(count, length),
                )
            })
            .collect()
    }
}

/// A search engine that ranks documents with BM25. K is the type of the document id, D is the
/// type of the token embedder and T is the type of the tokenizer.
pub struct SearchEngine<K, D: TokenEmbedder = DefaultTokenEmbedder, T = DefaultTokenizer> {
    embedder: Embedder<D, T>,
    scorer: Scorer<K, SearchTerm<D::EmbeddingSpace>>,
    documents: HashMap<K, String>,
}

impl<K: Debug, D: TokenEmbedder + Debug, T: Debug> Debug for SearchEngine<K, D, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SearchEngine {{ embedder: {:?}, documents: {:?} }}",
            self.embedder, self.documents
        )
    }
}

impl<K, D, T> SearchEngine<K, D, T>
where
    K: Hash + Eq + Clone,
    D: TokenEmbedder,
    D::EmbeddingSpace: Eq + Hash + Clone,
    T: Tokenizer,
{
    /// Upserts a document, replacing one with the same id. The tokenizer is called even if
    /// the text is unchanged, since custom tokenizers can be stateful. This updates document
    /// frequency but not the configured or initially fitted `avgdl`.
    pub fn upsert(&mut self, document: impl Into<Document<K>>) {
        let Document { id, contents } = document.into();
        let weights =
            PreparedDocument::new(self.embedder.tokenize(&contents)).weights(&self.embedder);
        self.scorer.upsert_weights(&id, weights);
        self.documents.remove(&id);
        self.documents.insert(id, contents);
    }

    /// Removes a document if it exists. This does not refit the average document length.
    pub fn remove(&mut self, document_id: &K) {
        self.documents.remove(document_id);
        self.scorer.remove(document_id);
    }

    /// Gets the contents of a document by its id.
    pub fn get(&self, document_id: &K) -> Option<Document<K>> {
        self.get_ref(document_id).map(|contents| Document {
            id: document_id.clone(),
            contents: contents.to_owned(),
        })
    }

    /// Borrows the contents of a document by its id, without copying the contents.
    pub fn get_ref(&self, document_id: &K) -> Option<&str> {
        self.documents.get(document_id).map(String::as_str)
    }

    /// Returns an iterator over owned copies of the documents in the search engine.
    pub fn iter(&self) -> impl Iterator<Item = Document<K>> + '_ {
        self.iter_ref().map(|(id, contents)| Document {
            id: id.clone(),
            contents: contents.to_owned(),
        })
    }

    /// Returns an iterator over borrowed document ids and contents.
    pub fn iter_ref(&self) -> impl Iterator<Item = (&K, &str)> + '_ {
        self.documents
            .iter()
            .map(|(id, contents)| (id, contents.as_str()))
    }

    /// Searches document contents and returns the top `limit` results.
    /// Order among equal scores is unspecified.
    pub fn search(&self, query: &str, limit: impl Into<Option<usize>>) -> Vec<SearchResult<K>> {
        self.search_ids(query, limit)
            .into_iter()
            .filter_map(|(id, score)| {
                self.get(id)
                    .map(|document| SearchResult { document, score })
            })
            .collect()
    }

    /// Searches document contents and returns borrowed ids and scores without copying text.
    /// Only finite, positive scores are returned, in descending order. Order among equal
    /// scores is unspecified. Passing `None` returns all matches.
    pub fn search_ids(&self, query: &str, limit: impl Into<Option<usize>>) -> Vec<(&K, f32)> {
        let limit = limit.into().unwrap_or(usize::MAX);
        if limit == 0 || self.documents.is_empty() {
            return Vec::new();
        }
        let terms: Vec<_> = self
            .embedder
            .tokenize(query)
            .into_iter()
            .map(SearchTerm::new::<D>)
            .collect();
        self.scorer.matches_indices(&terms, limit)
    }
}

/// A consuming builder for SearchEngine. K is the type of the document id, D is the type of the
/// token embedder and T is the type of the tokenizer.
pub struct SearchEngineBuilder<K, D = DefaultTokenEmbedder, T = DefaultTokenizer> {
    embedder_builder: EmbedderBuilder<D, T>,
    documents: Vec<Document<K>>,
    fit_avgdl: bool,
}

fn corpus_id(index: usize) -> u32 {
    u32::try_from(index).expect("BM25 corpus exceeds the range of u32 document IDs")
}

impl<K, D, T> SearchEngineBuilder<K, D, T>
where
    K: Hash + Eq + Clone,
    D: TokenEmbedder,
    D::EmbeddingSpace: Eq + Hash + Clone,
    T: Tokenizer,
{
    /// Constructs a new SearchEngineBuilder with a fixed average document length and no documents.
    ///
    /// Nonpositive or nonfinite values use an effective `avgdl` of 256. With `b` set to zero,
    /// document weights do not depend on `avgdl`. To fit a corpus, use `with_documents` or
    /// `with_corpus` instead.
    pub fn with_avgdl(avgdl: f32) -> SearchEngineBuilder<K, D, T>
    where
        T: Default,
    {
        SearchEngineBuilder {
            embedder_builder: EmbedderBuilder::<D, T>::with_avgdl(avgdl),
            documents: Vec::new(),
            fit_avgdl: false,
        }
    }

    /// Constructs a builder from documents. If an id occurs more than once, only the last
    /// document for that id is used. The configured tokenizer will be used to fit and index
    /// the surviving documents when [Self::build] is called.
    pub fn with_tokenizer_and_documents(
        tokenizer: T,
        documents: impl IntoIterator<Item = impl Into<Document<K>>>,
    ) -> SearchEngineBuilder<K, D, T> {
        let mut documents: Vec<_> = documents.into_iter().map(Into::into).collect();
        let mut keep = {
            let mut ids = HashSet::new();
            documents
                .iter()
                .rev()
                .map(|doc| ids.insert(&doc.id))
                .collect::<Vec<_>>()
        }
        .into_iter()
        .rev();
        documents.retain(|_| keep.next().expect("one flag per input document"));

        SearchEngineBuilder {
            embedder_builder: EmbedderBuilder::<D, T>::from_tokenizer(tokenizer),
            documents,
            fit_avgdl: true,
        }
    }

    /// Constructs a builder from a corpus, assigning sequential `u32` ids starting at zero.
    ///
    /// # Panics
    ///
    /// Panics if a generated document id cannot be represented as a `u32`.
    pub fn with_tokenizer_and_corpus(
        tokenizer: T,
        corpus: impl IntoIterator<Item = impl Into<String>>,
    ) -> SearchEngineBuilder<u32, D, T> {
        let documents = corpus
            .into_iter()
            .enumerate()
            .map(|(id, document)| Document::new(corpus_id(id), document));
        // Generated ids are already unique; avoid duplicate detection.
        SearchEngineBuilder {
            embedder_builder: EmbedderBuilder::<D, T>::from_tokenizer(tokenizer),
            documents: documents.collect(),
            fit_avgdl: true,
        }
    }

    /// Sets the tokenizer used for fitting and embedding.
    pub fn tokenizer(self, tokenizer: T) -> Self {
        Self {
            embedder_builder: self.embedder_builder.tokenizer(tokenizer),
            ..self
        }
    }

    /// Sets the k1 parameter. Nonfinite or negative values use the default, 1.2.
    pub fn k1(self, k1: f32) -> Self {
        Self {
            embedder_builder: self.embedder_builder.k1(k1),
            ..self
        }
    }

    /// Sets the b parameter. Values outside the finite range 0 to 1 use the default, 0.75.
    pub fn b(self, b: f32) -> Self {
        Self {
            embedder_builder: self.embedder_builder.b(b),
            ..self
        }
    }

    /// Overrides corpus fitting with a fixed average document length.
    /// Nonpositive or nonfinite values use an effective average of 256.
    pub fn avgdl(self, avgdl: f32) -> Self {
        Self {
            embedder_builder: self.embedder_builder.avgdl(avgdl),
            fit_avgdl: false,
            ..self
        }
    }

    /// Builds the search engine. Documents are tokenized once for both fitting and indexing.
    /// When fitting, the `parallelism` feature parallelizes tokenization and term counting,
    /// not posting insertion, individual document updates, or queries.
    #[cfg(not(feature = "parallelism"))]
    pub fn build(self) -> SearchEngine<K, D, T> {
        self.build_with(|tokenizer, contents| {
            contents
                .iter()
                .map(|text| PreparedDocument::new(tokenizer.tokenize(text)))
                .collect()
        })
    }

    /// Builds the search engine with parallel corpus analysis when fitting.
    #[cfg(feature = "parallelism")]
    pub fn build(self) -> SearchEngine<K, D, T>
    where
        T: Sync,
    {
        self.build_with(|tokenizer, contents| {
            contents
                .par_iter()
                .map(|text| PreparedDocument::new(tokenizer.tokenize(text)))
                .collect()
        })
    }

    /// Builds the search engine using a single thread, including when
    /// the tokenizer is not shareable across threads.
    #[cfg(feature = "parallelism")]
    pub fn build_sequential(self) -> SearchEngine<K, D, T> {
        self.build_with(|tokenizer, contents| {
            contents
                .iter()
                .map(|text| PreparedDocument::new(tokenizer.tokenize(text)))
                .collect()
        })
    }

    fn build_with(
        self,
        prepare: impl FnOnce(&T, &[String]) -> Vec<PreparedDocument>,
    ) -> SearchEngine<K, D, T> {
        let Self {
            embedder_builder,
            documents,
            fit_avgdl,
        } = self;
        let count = documents.len();
        if !fit_avgdl {
            let mut engine = SearchEngine {
                embedder: embedder_builder.build(),
                scorer: Scorer::with_capacity(count),
                documents: HashMap::with_capacity(count),
            };
            for document in documents {
                engine.upsert(document);
            }
            return engine;
        }

        // Split out the contents so parallel analysis does not require document IDs to be Sync.
        let (ids, contents): (Vec<_>, Vec<_>) = documents
            .into_iter()
            .map(|Document { id, contents }| (id, contents))
            .unzip();
        let tokenizer = embedder_builder.tokenizer_ref();
        let prepared = prepare(tokenizer, &contents);

        let total = prepared.iter().map(|doc| doc.length as u128).sum();
        let mut engine = SearchEngine {
            embedder: embedder_builder.avgdl(mean_length(total, count)).build(),
            scorer: Scorer::with_capacity(count),
            documents: HashMap::with_capacity(count),
        };
        for ((id, contents), prepared) in ids.into_iter().zip(contents).zip(prepared) {
            engine
                .scorer
                .upsert_weights(&id, prepared.weights(&engine.embedder));
            engine.documents.insert(id, contents);
        }
        engine
    }
}

#[cfg(feature = "default_tokenizer")]
impl<K, D> SearchEngineBuilder<K, D, DefaultTokenizer>
where
    K: Hash + Eq + Clone,
    D: TokenEmbedder,
    D::EmbeddingSpace: Eq + Hash + Clone,
{
    /// Constructs a new SearchEngineBuilder with the given documents. The search engine will fit
    /// to the given documents, using the default tokenizer configured with the given language mode.
    /// When you call `build`, the builder will pre-populate the search engine with the given
    /// documents, and pass on the tokenizer.
    pub fn with_documents(
        language_mode: impl Into<crate::LanguageMode>,
        documents: impl IntoIterator<Item = impl Into<Document<K>>>,
    ) -> Self {
        Self::with_tokenizer_and_documents(DefaultTokenizer::new(language_mode), documents)
    }

    /// Constructs a new SearchEngineBuilder with the corpus. The search engine will fit
    /// to the given corpus, using the default tokenizer configured with the given language mode.
    /// When you call `build`, the builder will pre-populate the search engine with the given
    /// corpus and pass on the tokenizer. This function will automatically generate u32 ids for
    /// each entry in your corpus.
    pub fn with_corpus(
        language_mode: impl Into<crate::LanguageMode>,
        corpus: impl IntoIterator<Item = impl Into<String>>,
    ) -> SearchEngineBuilder<u32, D, DefaultTokenizer> {
        SearchEngineBuilder::<u32, D, DefaultTokenizer>::with_tokenizer_and_corpus(
            DefaultTokenizer::new(language_mode),
            corpus,
        )
    }

    /// Sets the tokenizer to the default tokenizer with the given language mode.
    pub fn language_mode(self, language_mode: impl Into<crate::LanguageMode>) -> Self {
        Self::tokenizer(self, DefaultTokenizer::new(language_mode))
    }
}
