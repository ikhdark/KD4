use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::HashSet;

use bm25::Tokenizer;
use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use unicode_segmentation::UnicodeSegmentation;

use super::MIN_TOOL_ACTIVATION_RELEVANCE;
use super::normalize_tool_search_query;

#[derive(Debug, Default)]
pub(super) struct ToolSearchTokenizer;

impl Tokenizer for ToolSearchTokenizer {
    fn tokenize(&self, input_text: &str) -> Vec<String> {
        input_text.unicode_words().map(str::to_lowercase).collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct ToolSearchDocumentId(pub(super) usize);

impl ToolSearchDocumentId {
    pub(super) fn info(self, search_infos: &[ToolSearchInfo]) -> &ToolSearchInfo {
        &search_infos[self.0]
    }

    pub(super) fn name_index(self, name_indexes: &[ToolSearchNameIndex]) -> &ToolSearchNameIndex {
        &name_indexes[self.0]
    }
}

pub(super) struct ToolSearchIndex {
    postings: HashMap<String, Vec<(ToolSearchDocumentId, f32)>>,
    source_postings: HashMap<String, ToolSearchSourcePosting>,
    callable_terms: Vec<HashSet<String>>,
    document_count: usize,
}

#[derive(Default)]
struct ToolSearchSourcePosting {
    documents: Vec<ToolSearchDocumentId>,
    also_callable: bool,
}

pub(super) struct ToolSearchQueryTerms {
    pub(super) tokens: Vec<String>,
    pub(super) source_qualifiers: HashSet<String>,
    required_callable: Vec<String>,
}

pub(super) struct ToolSearchQueryEvidence<'a> {
    indexed_terms: Vec<&'a str>,
    minimum_matches: usize,
}

#[derive(Clone, Copy, Debug)]
struct RankedToolSearchDocument {
    id: ToolSearchDocumentId,
    score: f32,
}

impl PartialEq for RankedToolSearchDocument {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.score.total_cmp(&other.score).is_eq()
    }
}

impl Eq for RankedToolSearchDocument {}

impl PartialOrd for RankedToolSearchDocument {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedToolSearchDocument {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.score
            .total_cmp(&other.score)
            // Earlier inventory entries win score ties.
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl ToolSearchIndex {
    pub(super) fn query_terms(
        &self,
        query: &str,
        exact_names: &HashMap<String, Vec<ToolSearchDocumentId>>,
    ) -> ToolSearchQueryTerms {
        let required = required_query_terms(query)
            .into_iter()
            .collect::<HashSet<_>>();
        let tokens = ToolSearchTokenizer.tokenize(query);
        // A source label that also describes a callable stays a capability
        // term. Use the explicit source: scope to resolve that ambiguity.
        let source_qualifiers = query
            .split_whitespace()
            .filter(|term| !exact_names.contains_key(*term))
            .flat_map(|term| ToolSearchTokenizer.tokenize(term))
            .filter(|term| {
                self.source_postings
                    .get(term)
                    .is_some_and(|posting| !posting.also_callable)
            })
            .collect::<HashSet<_>>();
        let required_callable = required
            .into_iter()
            .filter(|term| !source_qualifiers.contains(term))
            .collect();
        ToolSearchQueryTerms {
            tokens,
            source_qualifiers,
            required_callable,
        }
    }

    pub(super) fn matches_source_qualifiers(
        &self,
        query: &ToolSearchQueryTerms,
        id: ToolSearchDocumentId,
    ) -> bool {
        query.source_qualifiers.iter().all(|term| {
            self.source_postings
                .get(term)
                .is_some_and(|posting| posting.documents.binary_search(&id).is_ok())
        })
    }

    pub(super) fn matches_required_callables(
        &self,
        query: &ToolSearchQueryTerms,
        id: ToolSearchDocumentId,
    ) -> bool {
        query.required_callable
            .iter()
            .all(|term| self.callable_terms[id.0].contains(term))
    }

    pub(super) fn query_evidence<'a>(
        &self,
        query: &'a ToolSearchQueryTerms,
        search_infos: &[ToolSearchInfo],
        source: Option<&str>,
    ) -> ToolSearchQueryEvidence<'a> {
        let terms = query
            .tokens
            .iter()
            .filter(|term| !query.source_qualifiers.contains(*term))
            .map(String::as_str)
            .collect::<HashSet<_>>();
        let indexed_terms = terms
            .iter()
            .copied()
            .filter(|term| {
                self.postings.get(*term).is_some_and(|postings| {
                    source.is_none()
                        || postings
                            .iter()
                            .any(|(id, _)| matches_source(id.info(search_infos), source))
                })
            })
            .collect::<Vec<_>>();
        // Unknown project/person names are not missing capabilities. Count
        // recognized inventory terms instead, globally so a source scope still
        // cannot erase a known capability belonging to another source.
        let minimum_matches = terms
            .iter()
            .filter(|term| self.postings.contains_key(**term))
            .count()
            .clamp(1, 2);
        ToolSearchQueryEvidence {
            indexed_terms,
            minimum_matches,
        }
    }

    pub(super) fn relevance(&self, evidence: &ToolSearchQueryEvidence<'_>, id: ToolSearchDocumentId) -> f32 {
        if evidence.indexed_terms.len() < evidence.minimum_matches {
            return 0.0;
        }
        let matches = evidence
            .indexed_terms
            .iter()
            .filter(|term| self.callable_terms[id.0].contains(**term))
            .count();
        if matches < evidence.minimum_matches {
            return 0.0;
        }
        matches as f32 / evidence.indexed_terms.len() as f32
    }

    pub(super) fn new(search_infos: &[ToolSearchInfo]) -> Self {
        Self::new_with_callable_texts(
            search_infos,
            search_infos
                .iter()
                .map(|info| info.entry.callable_search_text()),
        )
    }

    pub(super) fn new_with_callable_texts(
        search_infos: &[ToolSearchInfo],
        callable_texts: impl Iterator<Item = String>,
    ) -> Self {
        const K1: f32 = 1.2;
        const B: f32 = 0.75;
        const FALLBACK_AVERAGE_DOCUMENT_LENGTH: f32 = 256.0;

        let tokenizer = ToolSearchTokenizer;
        // Reuse the callable tokenization for both length normalization and
        // activation. Connector prose and output hints must not penalize the
        // operation merely by making the retrieval document longer.
        let mut callable_lengths = Vec::with_capacity(search_infos.len());
        let callable_terms = callable_texts
            .map(|text| {
                let tokens = tokenizer.tokenize(&text);
                callable_lengths.push(tokens.len());
                tokens.into_iter().collect::<HashSet<_>>()
            })
            .collect::<Vec<_>>();
        let average_document_length = {
            let total_document_length = callable_lengths.iter().sum::<usize>();
            let average = if callable_lengths.is_empty() {
                0.0
            } else {
                total_document_length as f64 / callable_lengths.len() as f64
            };
            let average = average as f32;
            if average > 0.0 {
                average
            } else {
                FALLBACK_AVERAGE_DOCUMENT_LENGTH
            }
        };

        let mut source_postings = HashMap::<String, ToolSearchSourcePosting>::new();
        for (index, info) in search_infos.iter().enumerate() {
            // Only explicit source identities qualify. Retrieval prose (including
            // provider metadata and unsupported operations) is not a source label.
            let source_name = info.source_info.as_ref().map(|source| source.name.as_str());
            let namespace_name = match info.entry.output.as_ref() {
                LoadableToolSpec::Namespace(namespace) => Some(namespace.name.as_str()),
                LoadableToolSpec::Function(_) => None,
            };
            let terms = source_name
                .into_iter()
                .chain(namespace_name)
                .flat_map(|name| tokenizer.tokenize(name))
                .collect::<HashSet<_>>();
            for term in terms {
                source_postings
                    .entry(term)
                    .or_default()
                    .documents
                    .push(ToolSearchDocumentId(index));
            }
        }
        if !source_postings.is_empty() {
            for term in callable_terms.iter().flatten() {
                if let Some(posting) = source_postings.get_mut(term) {
                    posting.also_callable = true;
                }
            }
        }

        let mut postings = HashMap::<String, Vec<(ToolSearchDocumentId, f32)>>::new();
        let mut term_frequencies = HashMap::<std::borrow::Cow<'_, str>, usize>::new();
        for (index, info) in search_infos.iter().enumerate() {
            let document_length = callable_lengths[index] as f32;
            // Borrow common lowercase tokens; only new vocabulary needs an
            // owned posting key. Keep Unicode lowercasing identical to queries.
            for word in info.entry.search_text.unicode_words() {
                let token =
                    if word.is_ascii() && !word.bytes().any(|byte| byte.is_ascii_uppercase()) {
                        std::borrow::Cow::Borrowed(word)
                    } else {
                        std::borrow::Cow::Owned(word.to_lowercase())
                    };
                *term_frequencies.entry(token).or_default() += 1;
            }
            for (token, term_frequency) in term_frequencies.drain() {
                let term_frequency = term_frequency as f32;
                let weight = term_frequency * (K1 + 1.0)
                    / (term_frequency
                        + K1 * (1.0 - B + B * document_length / average_document_length));
                let posting = (ToolSearchDocumentId(index), weight);
                if index == 0 {
                    // The first document has no existing vocabulary; avoid
                    // hashing each token twice on tiny/cold inventories.
                    postings.insert(token.into_owned(), vec![posting]);
                } else if let Some(entries) = postings.get_mut(token.as_ref()) {
                    entries.push(posting);
                } else {
                    postings.insert(token.into_owned(), vec![posting]);
                }
            }
        }

        Self {
            postings,
            source_postings,
            callable_terms,
            document_count: search_infos.len(),
        }
    }

    pub(super) fn top_matches(
        &self,
        query: &ToolSearchQueryTerms,
        limit: usize,
        search_infos: &[ToolSearchInfo],
        source: Option<&str>,
        exact_matches: &[ToolSearchDocumentId],
        admit: impl Fn(ToolSearchDocumentId) -> bool,
    ) -> (Vec<ToolSearchDocumentId>, Vec<ToolSearchDocumentId>) {
        if limit == 0 || self.document_count == 0 {
            return (Vec::new(), Vec::new());
        }

        let evidence = self.query_evidence(query, search_infos, source);
        let mut scores = HashMap::<ToolSearchDocumentId, f32>::new();
        for token in &query.tokens {
            let Some(postings) = self.postings.get(token) else {
                continue;
            };
            let document_frequency = postings.len() as f32;
            let inverse_document_frequency = (1.0
                + (self.document_count as f32 - document_frequency + 0.5)
                    / (document_frequency + 0.5))
                .ln();
            for (id, document_weight) in postings {
                *scores.entry(*id).or_default() += inverse_document_frequency * document_weight;
            }
        }

        // Source labels absent from BM25 text still support name hints.
        for term in &query.source_qualifiers {
            if let Some(posting) = self.source_postings.get(term) {
                for id in &posting.documents {
                    scores.entry(*id).or_default();
                }
            }
        }

        // Bound each source's admission before global truncation can erase a
        // smaller source. Total retained candidates never exceeds scored docs.
        let mut by_source = HashMap::<_, BinaryHeap<Reverse<RankedToolSearchDocument>>>::new();
        let mut weak_by_source = HashMap::<_, BinaryHeap<Reverse<RankedToolSearchDocument>>>::new();
        for (id, score) in scores {
            if !matches_source(id.info(search_infos), source) || !admit(id) {
                continue;
            }
            if !self.matches_source_qualifiers(query, id)
                || !self.matches_required_callables(query, id)
            {
                continue;
            }
            let candidate = RankedToolSearchDocument { id, score };
            // Eligibility must precede bounded admission: otherwise short weak
            // documents can evict a lower-scoring eligible capability.
            let eligible = exact_matches.contains(&id)
                || self.relevance(&evidence, id) >= MIN_TOOL_ACTIVATION_RELEVANCE;
            let heap = if eligible {
                &mut by_source
            } else {
                &mut weak_by_source
            };
            let best = heap
                .entry(tool_search_info_diversity_key(id.info(search_infos)))
                .or_default();
            if best.len() < limit {
                best.push(Reverse(candidate));
            } else if best.peek().is_some_and(|worst| candidate > worst.0) {
                best.pop();
                best.push(Reverse(candidate));
            }
        }

        let mut ranked = [by_source, weak_by_source].map(|heap| {
            let mut best = heap
                .into_values()
                .flatten()
                .map(|candidate| candidate.0)
                .collect::<Vec<_>>();
            best.sort_unstable_by(|left, right| right.cmp(left));
            diversify_search_result_ids(
                search_infos,
                best.into_iter().map(|candidate| candidate.id).collect(),
                limit,
            )
        });
        (
            std::mem::take(&mut ranked[0]),
            std::mem::take(&mut ranked[1]),
        )
    }
}

fn required_query_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter_map(|term| term.strip_prefix('+'))
        .flat_map(|term| ToolSearchTokenizer.tokenize(term))
        .collect()
}

pub(super) struct ToolSearchNameIndex {
    pub(super) entry_names: HashSet<String>,
    output_names: HashMap<String, HashSet<String>>,
}

impl ToolSearchNameIndex {
    pub(super) fn new(search_info: &ToolSearchInfo) -> Self {
        let mut entry_names = search_info
            .entry
            .tool_names
            .iter()
            .map(|name| normalize_tool_search_query(name))
            .collect::<HashSet<_>>();
        let mut output_names = HashMap::<String, HashSet<String>>::new();
        match search_info.entry.output.as_ref() {
            LoadableToolSpec::Function(tool) => {
                index_output_name(
                    &mut entry_names,
                    &mut output_names,
                    &ToolName::plain(tool.name.clone()),
                );
            }
            LoadableToolSpec::Namespace(namespace) => {
                for tool in &namespace.tools {
                    let ResponsesApiNamespaceTool::Function(tool) = tool;
                    index_output_name(
                        &mut entry_names,
                        &mut output_names,
                        &ToolName::namespaced(namespace.name.clone(), tool.name.clone()),
                    );
                }
            }
        }
        Self {
            entry_names,
            output_names,
        }
    }


    pub(super) fn output_names_for(&self, normalized_query: &str) -> Option<&HashSet<String>> {
        self.output_names.get(normalized_query)
    }
}

fn index_output_name(
    entry_names: &mut HashSet<String>,
    output_names: &mut HashMap<String, HashSet<String>>,
    tool_name: &ToolName,
) {
    let code_mode_name = codex_tools::code_mode_name_for_tool_name(tool_name);
    if code_mode_name.contains('.') {
        let normalized = normalize_tool_search_query(&code_mode_name);
        entry_names.insert(normalized.clone());
        output_names.entry(normalized).or_default().insert(tool_name.name.clone());
        return;
    }
    let aliases = [
        tool_name.name.clone(),
        code_mode_name,
        tool_name.to_string(),
        match &tool_name.namespace {
            Some(namespace) => format!("{namespace}.{}", tool_name.name),
            None => tool_name.name.clone(),
        },
    ];
    for alias in aliases {
        let normalized = normalize_tool_search_query(&alias);
        entry_names.insert(normalized.clone());
        output_names
            .entry(normalized)
            .or_default()
            .insert(tool_name.name.clone());
    }
}

pub(super) fn matches_source(info: &ToolSearchInfo, source: Option<&str>) -> bool {
    source.is_none_or(|source| match info.entry.output.as_ref() {
        LoadableToolSpec::Namespace(namespace) => namespace.name == source,
        LoadableToolSpec::Function(tool) => tool.name == source,
    })
}

pub(super) fn promote_exact_name_matches(
    search_infos: &[ToolSearchInfo],
    exact_matches: &[ToolSearchDocumentId],
    ranked_results: &[ToolSearchDocumentId],
    limit: usize,
) -> Vec<ToolSearchDocumentId> {
    let mut results = Vec::with_capacity(exact_matches.len().saturating_add(ranked_results.len()));
    let mut seen = HashSet::<ToolSearchDocumentId>::new();

    for result in exact_matches.iter().chain(ranked_results).copied() {
        if seen.insert(result) {
            results.push(result);
        }
    }

    diversify_search_result_ids(search_infos, results, limit)
}

fn diversify_search_result_ids(
    search_infos: &[ToolSearchInfo],
    results: Vec<ToolSearchDocumentId>,
    limit: usize,
) -> Vec<ToolSearchDocumentId> {
    if results.len() <= limit {
        return results;
    }

    let mut remaining = results;
    let mut diversified = Vec::with_capacity(limit);
    let mut seen_this_pass = HashSet::new();

    while !remaining.is_empty() && diversified.len() < limit {
        let mut deferred = Vec::new();
        let mut added_this_pass = false;

        for result_id in remaining {
            if diversified.len() >= limit {
                break;
            }
            let result = result_id.info(search_infos);
            if seen_this_pass.insert(tool_search_info_diversity_key(result)) {
                diversified.push(result_id);
                added_this_pass = true;
            } else {
                deferred.push(result_id);
            }
        }

        if !added_this_pass {
            diversified.extend(deferred.into_iter().take(limit - diversified.len()));
            break;
        }

        remaining = deferred;
        seen_this_pass.clear();
    }

    diversified
}

pub(super) fn tool_search_info_diversity_count<'a>(
    results: impl IntoIterator<Item = &'a ToolSearchInfo>,
) -> usize {
    results
        .into_iter()
        .map(tool_search_info_diversity_key)
        .collect::<HashSet<_>>()
        .len()
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum ToolSearchDiversityKey<'a> {
    Source(&'a str),
    Function(&'a str),
    Namespace(&'a str),
}

fn tool_search_info_diversity_key(search_info: &ToolSearchInfo) -> ToolSearchDiversityKey<'_> {
    search_info
        .source_info
        .as_ref()
        .map(|source| ToolSearchDiversityKey::Source(source.name.as_str()))
        .unwrap_or_else(|| loadable_tool_spec_diversity_key(&search_info.entry.output))
}

pub(super) fn loadable_tool_spec_diversity_count(specs: &[LoadableToolSpec]) -> usize {
    specs
        .iter()
        .map(loadable_tool_spec_diversity_key)
        .collect::<HashSet<_>>()
        .len()
}

fn loadable_tool_spec_diversity_key(spec: &LoadableToolSpec) -> ToolSearchDiversityKey<'_> {
    match spec {
        LoadableToolSpec::Function(tool) => ToolSearchDiversityKey::Function(tool.name.as_str()),
        LoadableToolSpec::Namespace(namespace) => {
            ToolSearchDiversityKey::Namespace(namespace.name.as_str())
        }
    }
}
