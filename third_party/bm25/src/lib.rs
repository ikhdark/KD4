#![warn(missing_docs)]
#![cfg_attr(feature = "language_detection", doc = include_str!("../README.md"))]
// Suppress missing docs warning for this file
//!

#[cfg(test)]
mod test_data_loader;

mod embedder;
mod scorer;
mod search;
mod tokenizer;

#[cfg(feature = "default_tokenizer")]
mod default_tokenizer;

#[cfg(feature = "default_tokenizer")]
pub use default_tokenizer::{DefaultTokenizerBuilder, Language, LanguageMode};

pub use embedder::{
    DefaultTokenizer, Embedder, EmbedderBuilder, Embedding, TokenEmbedder, TokenEmbedding,
};
pub use scorer::{ScoredDocument, Scorer};
pub use search::{Document, SearchEngine, SearchEngineBuilder, SearchResult};
pub use tokenizer::Tokenizer;

#[cfg(test)]
mod api_tests {
    use std::cell::Cell;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct Coordinate(u64);

    #[test]
    fn generic_embeddings_and_default_scorer_support_custom_coordinates() {
        let mut embedding = Embedding::<Coordinate>(Vec::new());
        let token = TokenEmbedding {
            index: Coordinate(5),
            value: 1.0,
        };
        assert!(format!("{token}").contains("Coordinate(5)"));
        embedding.push(token);
        let mut scorer = Scorer::<Coordinate, Coordinate>::default();
        scorer.upsert(&Coordinate(1), embedding.clone());
        assert_eq!(scorer.matches(&embedding)[0].id, Coordinate(1));
    }

    #[derive(Default)]
    struct LocalTokenizer(Cell<usize>);

    impl Tokenizer for LocalTokenizer {
        fn tokenize(&self, input: &str) -> Vec<String> {
            self.0.set(self.0.get() + 1);
            input.split_whitespace().map(str::to_owned).collect()
        }
    }

    #[test]
    fn non_sync_tokenizer_can_fit_and_index_sequentially() {
        use crate::embedder::DefaultTokenEmbedder;

        let builder = SearchEngineBuilder::<u32, DefaultTokenEmbedder, _>::with_tokenizer_and_corpus(
            LocalTokenizer::default(),
            ["one two", "two three four"],
        );
        #[cfg(not(feature = "parallelism"))]
        let engine = builder.build();
        #[cfg(feature = "parallelism")]
        let engine = builder.build_sequential();
        assert_eq!(*engine.search_ids("four", 1)[0].0, 1);

        #[cfg(not(feature = "parallelism"))]
        {
            let embedder =
                EmbedderBuilder::<DefaultTokenEmbedder, _>::with_tokenizer_and_fit_to_corpus(
                    LocalTokenizer::default(),
                    &["one two", "three four"],
                )
                .build();
            assert_eq!(embedder.avgdl(), 2.0);
        }
    }

    #[cfg(feature = "default_tokenizer")]
    #[test]
    fn default_tokenizer_builder_is_publicly_nameable() {
        let builder: DefaultTokenizerBuilder = DefaultTokenizer::builder();
        assert!(!builder.build().tokenize("Running").is_empty());
    }
}
