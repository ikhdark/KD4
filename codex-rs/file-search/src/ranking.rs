use super::FileMatch;
use super::IndexedPath;
use nucleo::Config;
use nucleo::Matcher;
use nucleo::pattern::Atom;
use nucleo::pattern::AtomKind;
use nucleo::pattern::CaseMatching;
use nucleo::pattern::Normalization;
use nucleo::pattern::Pattern;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use unicode_segmentation::UnicodeSegmentation;

/// A session appends immutable paths. Only a query change invalidates their
/// literal relevance tiers; scores and highlights use each current snapshot.
pub(super) struct Ranker {
    literal: Option<(String, Atom)>,
    literal_tiers: HashMap<u32, u8>,
    rank_matcher: Matcher,
    indices_matcher: Option<Matcher>,
}

impl Ranker {
    pub(super) fn new(compute_indices: bool) -> Self {
        let config = Config::DEFAULT.match_paths();
        let indices_matcher = compute_indices.then(|| Matcher::new(config.clone()));
        Self {
            literal: None,
            literal_tiers: HashMap::new(),
            rank_matcher: Matcher::new(config),
            indices_matcher,
        }
    }

    pub(super) fn set_pattern(&mut self, pattern_text: &str) {
        self.literal = Pattern::single_literal_text(pattern_text).map(|literal| {
            let exact = Atom::new(
                &literal,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Exact,
                false,
            );
            (literal, exact)
        });
        self.literal_tiers.clear();
    }

    pub(super) fn top_matches(
        &mut self,
        snapshot: &nucleo::Snapshot<IndexedPath>,
        limit: usize,
        search_directories: &[PathBuf],
    ) -> Vec<FileMatch> {
        let Self {
            literal,
            literal_tiers,
            rank_matcher,
            indices_matcher,
        } = self;
        let limit = limit.min(snapshot.matched_item_count() as usize);
        let pattern = snapshot.pattern().column_pattern(0);
        // Select within the retained matcher snapshot, not the
        // filesystem walk. Nucleo's insertion-index tie breaker
        // must not determine membership at the cutoff.
        let mut ranked = snapshot
            .matches()
            .iter()
            .filter_map(|matched| {
                let item = snapshot.get_item(matched.idx)?;
                let tier = if let Some((literal, exact)) = literal.as_ref() {
                    *literal_tiers.entry(matched.idx).or_insert_with(|| {
                        literal_rank(&item, literal, exact, rank_matcher)
                    })
                } else {
                    3
                };
                Some((
                    matched,
                    item.matcher_columns[0].slice(..).len(),
                    item.data.full_path.as_ref(),
                    tier,
                ))
            })
            .collect::<Vec<_>>();
        let rank = |a: &(&nucleo::Match, usize, &str, u8),
                    b: &(&nucleo::Match, usize, &str, u8)| {
            a.3.cmp(&b.3)
                .then(b.0.score.cmp(&a.0.score))
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(b.2))
        };
        if limit < ranked.len() {
            ranked.select_nth_unstable_by(limit, rank);
            ranked.truncate(limit);
        }
        ranked.sort_unstable_by(rank);
        ranked
            .into_iter()
            .map(|(matched, _, _, _)| matched)
            .filter_map(|match_| {
                let item = snapshot.get_item(match_.idx)?;
                let relative_path = &item.data.full_path[item.data.relative_start..];
                let indices = if let Some(indices_matcher) = indices_matcher.as_mut() {
                    let mut idx_vec = Vec::<u32>::new();
                    let haystack = item.matcher_columns[0].slice(..);
                    let _ = pattern.indices(haystack, indices_matcher, &mut idx_vec);
                    idx_vec.sort_unstable();
                    idx_vec.dedup();
                    if !haystack.is_ascii() {
                        idx_vec = grapheme_indices_to_char_indices(relative_path, &idx_vec);
                    }
                    Some(idx_vec)
                } else {
                    None
                };
                Some(FileMatch {
                    score: match_.score,
                    path: PathBuf::from(relative_path),
                    match_type: item.data.match_type,
                    root: if item.data.explicit_file {
                        search_directories[item.data.root_idx]
                            .parent()
                            .unwrap_or_else(|| Path::new(""))
                            .to_path_buf()
                    } else {
                        search_directories[item.data.root_idx].clone()
                    },
                    indices,
                })
            })
            .collect()
    }
}

fn literal_rank(
    item: &nucleo::Item<'_, IndexedPath>,
    literal: &str,
    exact: &Atom,
    matcher: &mut Matcher,
) -> u8 {
    let relative = &item.data.full_path[item.data.relative_start..];
    let same_path = relative
        .chars()
        .map(|c| if cfg!(windows) && c == '\\' { '/' } else { c })
        .eq(literal.chars());
    if same_path {
        return 0;
    }
    let basename = Path::new(relative)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(relative);
    if basename == literal {
        return 1;
    }
    let column = item.matcher_columns[0].slice(..);
    let start = column
        .chars()
        .enumerate()
        .filter_map(|(index, c)| (c == '/').then_some(index + 1))
        .next_back()
        .unwrap_or(0);
    if exact.score(column.slice(start..), matcher).is_some() {
        2
    } else {
        3
    }
}

/// Maps sorted nucleo match positions to the character positions documented
/// on [`FileMatch::indices`].
///
/// nucleo indexes non-ASCII haystacks by extended grapheme cluster, so each
/// matched cluster expands to every character it contains.
fn grapheme_indices_to_char_indices(haystack: &str, grapheme_indices: &[u32]) -> Vec<u32> {
    let mut char_indices = Vec::with_capacity(grapheme_indices.len());
    let mut remaining = grapheme_indices.iter().copied().peekable();
    let mut char_start = 0u32;
    for (grapheme_index, grapheme) in (0u32..).zip(haystack.graphemes(/*is_extended*/ true)) {
        let Some(&next) = remaining.peek() else {
            break;
        };
        let char_count = grapheme.chars().count() as u32;
        if next == grapheme_index {
            remaining.next();
            char_indices.extend(char_start..char_start + char_count);
        }
        char_start += char_count;
    }
    char_indices
}
