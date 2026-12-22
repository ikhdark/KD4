use crate::embedder::{DefaultEmbeddingSpace, Embedding};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt::Debug,
    hash::Hash,
};

type PreparedQuery<'q, 's, D> = (
    HashMap<&'q D, Option<(&'s HashSet<usize>, f32)>>,
    Vec<(&'q D, f32)>,
);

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
    ) -> PreparedQuery<'q, '_, D>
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
