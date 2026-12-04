use crate::embedder::{DefaultEmbeddingSpace, Embedding};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt::Debug,
    hash::Hash,
};

/// A document scored by the BM25 algorithm. K is the type of the document id.
#[derive(PartialEq, Debug)]
pub struct ScoredDocument<K> {
    /// The id of the document.
    pub id: K,
    /// The BM25 score of the document.
    pub score: f32,
}

/// Efficiently scores the relevance of a query embedding to document embeddings using BM25.
/// K is the type of the document id and D is the type of the embedding space.
pub struct Scorer<K, D = DefaultEmbeddingSpace> {
    documents: HashMap<K, IndexedDocument<D>>,
    ids: HashMap<usize, K>,
    // Compact handles avoid cloning an owned document ID for every distinct term.
    postings: HashMap<D, HashSet<usize>>,
    next_handle: usize,
    free_handles: Vec<usize>,
}

struct IndexedDocument<D> {
    handle: usize,
    weights: HashMap<D, f32>,
}

/// Compute IDF without losing small positive values to rounding of `1 + ratio`.
fn idf(document_count: usize, document_frequency: usize) -> f32 {
    let remaining = (document_count - document_frequency) as f64;
    ((remaining + 0.5) / (document_frequency as f64 + 0.5)).ln_1p() as f32
}

fn descending_score<K>(a: &(&K, f32), b: &(&K, f32)) -> Ordering {
    b.1.total_cmp(&a.1)
}

impl<K, D> Default for Scorer<K, D> {
    fn default() -> Self {
        Self::with_capacity(0)
    }
}

impl<K, D> Scorer<K, D> {
    pub(crate) fn with_capacity(documents: usize) -> Self {
        Self {
            documents: HashMap::with_capacity(documents),
            ids: HashMap::with_capacity(documents),
            postings: HashMap::new(),
            next_handle: 0,
            free_handles: Vec::new(),
        }
    }
}

impl<K, D> Scorer<K, D>
where
    D: Eq + Hash + Clone,
    K: Eq + Hash + Clone,
{
    /// Creates a new `Scorer`.
    pub fn new() -> Scorer<K, D> {
        Self::default()
    }

    /// Upserts a document embedding into the scorer, replacing any previous embedding with the
    /// same id. If the embedding contains duplicate coordinates, the first weight is used.
    ///
    /// This updates document frequency, not the `avgdl` used to compute document weights.
    pub fn upsert(&mut self, document_id: &K, embedding: Embedding<D>) {
        let mut weights = HashMap::new();
        for token in embedding.0 {
            weights.entry(token.index).or_insert(token.value);
        }
        self.upsert_weights(document_id, weights);
    }

    pub(crate) fn upsert_weights(&mut self, document_id: &K, weights: HashMap<D, f32>) {
        if let Some(document) = self.documents.get_mut(document_id) {
            let handle = document.handle;
            for token in document
                .weights
                .keys()
                .filter(|token| !weights.contains_key(*token))
            {
                Self::remove_posting(&mut self.postings, token, handle);
            }
            for token in weights
                .keys()
                .filter(|token| !document.weights.contains_key(*token))
            {
                self.postings
                    .entry(token.clone())
                    .or_default()
                    .insert(handle);
            }
            document.weights = weights;
            self.ids.insert(handle, document_id.clone());
        } else {
            let handle = self.free_handles.pop().unwrap_or_else(|| {
                let handle = self.next_handle;
                self.next_handle = handle
                    .checked_add(1)
                    .expect("BM25 document handles exhausted");
                handle
            });
            for token in weights.keys() {
                self.postings
                    .entry(token.clone())
                    .or_default()
                    .insert(handle);
            }
            self.ids.insert(handle, document_id.clone());
            self.documents
                .insert(document_id.clone(), IndexedDocument { handle, weights });
        }
    }

    /// Removes a document embedding from the scorer if it exists.
    pub fn remove(&mut self, document_id: &K) {
        if let Some(document) = self.documents.remove(document_id) {
            for token in document.weights.keys() {
                Self::remove_posting(&mut self.postings, token, document.handle);
            }
            self.ids.remove(&document.handle);
            self.free_handles.push(document.handle);
        }
    }

    fn remove_posting(postings: &mut HashMap<D, HashSet<usize>>, token: &D, handle: usize) {
        if let Some(matches) = postings.get_mut(token) {
            matches.remove(&handle);
            if matches.is_empty() {
                postings.remove(token);
            }
        }
    }

    /// Scores the embedding for the given document against the query. Returns `None` only
    /// for a missing document. Query weights are ignored; repeated coordinates contribute
    /// once per occurrence. Custom document weights are used as provided, including nonfinite
    /// values; use [Self::matches] to retrieve only finite, positive scores.
    pub fn score(&self, document_id: &K, query_embedding: &Embedding<D>) -> Option<f32> {
        let document = self.documents.get(document_id)?;
        let (_, terms) = self.prepare_query(query_embedding.indices());
        Some(Self::score_terms(&document.weights, &terms))
    }

    /// Returns documents with finite scores greater than zero, sorted by descending score.
    /// Query weights are ignored; repeated coordinates contribute once per occurrence.
    /// Order among equal scores is unspecified.
    pub fn matches(&self, query_embedding: &Embedding<D>) -> Vec<ScoredDocument<K>> {
        self.matches_indices(query_embedding.indices(), usize::MAX)
            .into_iter()
            .map(|(id, score)| ScoredDocument {
                id: id.clone(),
                score,
            })
            .collect()
    }

    pub(crate) fn matches_indices<'q>(
        &self,
        query: impl IntoIterator<Item = &'q D>,
        limit: usize,
    ) -> Vec<(&K, f32)>
    where
        D: 'q,
    {
        if limit == 0 || self.documents.is_empty() {
            return Vec::new();
        }
        let (posting_sets, terms) = self.prepare_query(query);
        let candidates: HashSet<_> = posting_sets
            .values()
            .flatten()
            .flat_map(|(postings, _)| postings.iter().copied())
            .collect();
        let mut scores: Vec<_> = candidates
            .into_iter()
            .filter_map(|handle| {
                let id = &self.ids[&handle];
                let score = Self::score_terms(&self.documents[id].weights, &terms);
                (score.is_finite() && score > 0.0).then_some((id, score))
            })
            .collect();

        if limit < scores.len() {
            scores.select_nth_unstable_by(limit, descending_score);
            scores.truncate(limit);
        }
        scores.sort_unstable_by(descending_score);
        scores
    }

    fn prepare_query<'q>(
        &self,
        query: impl IntoIterator<Item = &'q D>,
    ) -> (
        HashMap<&'q D, Option<(&HashSet<usize>, f32)>>,
        Vec<(&'q D, f32)>,
    )
    where
        D: 'q,
    {
        let mut posting_sets = HashMap::new();
        let mut terms = Vec::new();
        for token in query {
            let entry = posting_sets.entry(token).or_insert_with(|| {
                let postings = self.postings.get(token)?;
                Some((postings, idf(self.documents.len(), postings.len())))
            });
            if let Some((_, idf)) = *entry {
                // Preserve the original query order and repeated f32 addition, not just the
                // mathematical weight of a repeated term.
                terms.push((token, idf));
            }
        }
        (posting_sets, terms)
    }

    fn score_terms(weights: &HashMap<D, f32>, terms: &[(&D, f32)]) -> f32 {
        let mut score = 0.0;
        for &(token, idf) in terms {
            if let Some(weight) = weights.get(token) {
                score += idf * weight;
            }
        }
        score
    }
}

#[cfg(test)]
mod tests {
    use crate::TokenEmbedding;

    use super::*;

    fn term(index: u32, value: f32) -> TokenEmbedding {
        TokenEmbedding { index, value }
    }

    fn scorer_with_embeddings(embeddings: &[Embedding]) -> Scorer<usize> {
        let mut scorer = Scorer::<usize>::new();

        for (i, document_embedding) in embeddings.iter().enumerate() {
            scorer.upsert(&i, document_embedding.clone());
        }

        scorer
    }

    #[test]
    fn it_scores_missing_document_as_none() {
        let scorer = Scorer::<usize>::new();
        let query_embedding = Embedding(vec![term(1, 1.0)]);
        let score = scorer.score(&12345, &query_embedding);
        let matches = scorer.matches(&query_embedding);
        assert_eq!(score, None);
        assert!(matches.is_empty());
    }

    #[test]
    fn it_scores_mutually_exclusive_indices_as_zero() {
        let document_embeddings = vec![Embedding(vec![term(1, 1.0)])];
        let scorer = scorer_with_embeddings(&document_embeddings);

        let query_embedding = Embedding(vec![term(0, 1.0)]);
        let score = scorer.score(&0, &query_embedding);

        assert_eq!(score, Some(0.0));
    }

    #[test]
    fn it_scores_rare_indices_higher_than_common_ones() {
        // BM25 should score rare token matches higher than common token matches.
        let document_embeddings = vec![
            Embedding(vec![term(0, 1.0)]),
            Embedding(vec![term(0, 1.0)]),
            Embedding(vec![term(1, 1.0)]),
        ];
        let scorer = scorer_with_embeddings(&document_embeddings);

        let score_1 = scorer.score(&0, &Embedding(vec![term(0, 1.0)]));
        let score_2 = scorer.score(&2, &Embedding(vec![term(1, 1.0)]));

        assert!(score_1.unwrap() < score_2.unwrap());
    }

    #[test]
    fn it_scores_longer_embeddings_lower_than_shorter_ones() {
        let document_embeddings = vec![
            // Longer embeddings will have a lower value for unique tokens.
            Embedding(vec![term(0, 0.9), term(1, 0.9)]),
            Embedding(vec![term(0, 1.0)]),
        ];
        let scorer = scorer_with_embeddings(&document_embeddings);

        let score_1 = scorer.score(&0, &Embedding(vec![term(0, 1.0)]));
        let score_2 = scorer.score(&1, &Embedding(vec![term(0, 1.0)]));

        assert!(score_1.unwrap() < score_2.unwrap());
    }

    #[test]
    fn it_only_matches_embeddings_with_non_zero_score() {
        let document_embeddings =
            vec![Embedding(vec![term(0, 1.0)]), Embedding(vec![term(1, 1.0)])];
        let scorer = scorer_with_embeddings(&document_embeddings);

        let query_embedding = Embedding(vec![term(0, 1.0)]);
        let matches = scorer.matches(&query_embedding);

        assert_eq!(
            matches,
            vec![ScoredDocument {
                id: 0,
                score: 0.6931472
            }]
        );
    }

    #[test]
    fn it_does_not_score_frequent_terms_negatively() {
        // In versions 2.2.1 and earlier, the IDF considered the total occurrences of a token where
        // it should have considered the total number of documents containing the token. In
        // instances where the occurrences exceeded the number of documents, the IDF (and therefore
        // the score) would be negative.
        // See this bug report for more information: https://github.com/Michael-JB/bm25/pull/20
        let document_embeddings = vec![Embedding(vec![term(0, 1.5), term(0, 1.5)])];
        let scorer = scorer_with_embeddings(&document_embeddings);
        let query_embedding = Embedding(vec![term(0, 1.0)]);

        let matches = scorer.matches(&query_embedding);

        assert!(matches[0].score >= 0.0);
    }

    #[test]
    fn it_sorts_matches_by_score() {
        let document_embeddings = vec![
            Embedding(vec![term(0, 0.9), term(1, 0.9)]),
            Embedding(vec![term(0, 1.0)]),
        ];
        let scorer = scorer_with_embeddings(&document_embeddings);

        let query_embedding = Embedding(vec![term(0, 1.0)]);
        let matches = scorer.matches(&query_embedding);

        assert_eq!(
            matches,
            vec![
                ScoredDocument {
                    id: 1,
                    score: 0.18232156
                },
                ScoredDocument {
                    id: 0,
                    score: 0.18232156 * 0.9
                }
            ]
        );
    }

    #[test]
    fn matches_excludes_nonpositive_nonfinite_and_overflowing_scores() {
        let mut scorer = Scorer::new();
        for (id, weight) in [
            0.0,
            -1.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            0.5,
            1.0,
        ]
        .into_iter()
        .enumerate()
        {
            scorer.upsert(&id, Embedding(vec![term(1, weight)]));
        }
        // Multiple occurrences can overflow a score even when all weights are finite.
        let query = Embedding(vec![term(1, f32::NAN); 100]);
        assert!(scorer.score(&2, &query).unwrap().is_nan());
        assert!(scorer.score(&5, &query).unwrap().is_infinite());
        let matches = scorer.matches(&query);
        assert_eq!(matches.iter().map(|doc| doc.id).collect::<Vec<_>>(), [7, 6]);
        assert!(matches[0].score > matches[1].score);
    }

    #[test]
    fn idf_retains_common_term_weight_with_large_document_counts() {
        for (n, expected) in [
            (1_000_000, 4.999996250002916e-7_f32),
            (8_388_608, 5.96046394463206e-8_f32),
            (16_777_216, 2.9802321055427746e-8_f32),
        ] {
            let actual = idf(n, n);
            assert!(actual > 0.0);
            assert!((actual - expected).abs() <= f32::EPSILON * expected);
        }
        assert!(idf(16_777_217, 16_777_216) > idf(16_777_217, 16_777_217));
    }

    #[test]
    fn queries_preserve_occurrence_order_ignore_values_and_use_first_document_weight() {
        let mut scorer = Scorer::new();
        scorer.upsert(
            &"doc",
            Embedding(vec![
                term(1, 1.0e8),
                term(1, 8.0),
                term(2, -1.0e8),
                term(3, 1.0),
            ]),
        );
        let query = Embedding(vec![
            term(1, 0.0),
            term(3, 99.0),
            term(2, f32::NAN),
            term(3, -22.0),
        ]);
        let weight = idf(1, 1);
        let expected = (((weight * 1.0e8) + weight) + (weight * -1.0e8)) + weight;
        assert_eq!(scorer.score(&"doc", &query), Some(expected));
        assert_eq!(
            scorer.matches(&query),
            [ScoredDocument {
                id: "doc",
                score: expected
            }]
        );
    }

    #[test]
    fn top_k_matches_full_ranking_for_long_documents_and_repeated_and_absent_query_terms() {
        let mut scorer = Scorer::new();
        for id in 0..128usize {
            let mut terms: Vec<_> = (100..1_100).map(|index| term(index, 1.0)).collect();
            terms.push(term(2, id as f32 + 1.0));
            terms.push(term(3, 1.0));
            scorer.upsert(&id, Embedding(terms));
        }
        let query = [2, 0, 2, 3, 1, 2];
        let full = scorer.matches_indices(&query, usize::MAX);
        assert_eq!(full.len(), 128);
        assert!(full.windows(2).all(|pair| pair[0].1 > pair[1].1));
        assert_eq!(scorer.matches_indices(&query, 5), full[..5]);
        assert!(scorer.matches_indices(&query, 0).is_empty());
        let query = Embedding(query.into_iter().map(|index| term(index, 0.0)).collect());
        for (id, score) in full {
            assert_eq!(scorer.score(id, &query), Some(score));
            let repeated = idf(128, 128) * (*id as f32 + 1.0);
            assert_eq!(score, ((repeated + repeated) + idf(128, 128)) + repeated);
        }
    }

    #[test]
    fn posting_and_candidate_work_does_not_clone_owned_ids() {
        use std::cell::Cell;

        struct Id<'a>(&'a Cell<usize>);
        impl PartialEq for Id<'_> {
            fn eq(&self, other: &Self) -> bool {
                std::ptr::eq(self.0, other.0)
            }
        }

        impl Eq for Id<'_> {}

        impl Hash for Id<'_> {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                std::ptr::hash(self.0, state);
            }
        }

        impl Clone for Id<'_> {
            fn clone(&self) -> Self {
                self.0.set(self.0.get() + 1);
                Self(self.0)
            }
        }

        let clones = Cell::new(0);
        let mut scorer = Scorer::new();
        let weights = (0..1_000).map(|index| term(index, 1.0)).collect();
        scorer.upsert(&Id(&clones), Embedding(weights));
        assert_eq!(clones.get(), 2); // Two document maps, not one clone per posting.
        assert_eq!(scorer.matches_indices(&[1], 1).len(), 1);
        assert_eq!(clones.get(), 2); // Borrowed ranking never clones an ID.
        assert_eq!(scorer.matches(&Embedding(vec![term(1, 1.0)])).len(), 1);
        assert_eq!(clones.get(), 3); // Owned output clones only selected IDs.
    }

    #[test]
    fn overlapping_replacements_refresh_weights_and_churn_reclaims_empty_postings() {
        let mut scorer = Scorer::new();
        scorer.upsert(
            &1,
            Embedding(vec![term(0, 1.0), term(1, 1.0), term(1, 2.0)]),
        );
        scorer.upsert(&2, Embedding(vec![term(0, 1.0)]));
        let common = Embedding(vec![term(0, 0.0)]);
        for index in 2..1_002 {
            scorer.upsert(&1, Embedding(vec![term(0, 2.0), term(index, 1.0)]));
            assert_eq!(scorer.postings.len(), 2);
            assert_eq!(scorer.score(&1, &common), Some(2.0 * idf(2, 2)));
            assert_eq!(scorer.matches_indices(&[index - 1], usize::MAX).len(), 0);
        }
        let old_handle = scorer.documents[&1].handle;
        scorer.remove(&1);
        assert_eq!(scorer.postings.len(), 1);
        assert_eq!(scorer.score(&2, &common), Some(idf(1, 1)));
        scorer.upsert(&3, Embedding(vec![term(5, 1.0)]));
        assert_eq!(scorer.documents[&3].handle, old_handle);
        assert!(scorer.matches_indices(&[1_001], usize::MAX).is_empty());
        scorer.remove(&2);
        scorer.remove(&3);
        assert!(scorer.postings.is_empty());
        assert!(scorer.ids.is_empty());
        assert!(scorer.documents.is_empty());
    }
}
