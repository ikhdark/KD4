//! Owns the append-only sequence of per-item provenance.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::category::PromptContextCategory;

#[derive(Clone, Debug, Default)]
pub(crate) struct PromptItemProvenance {
    pub(super) categories: Arc<[Option<PromptContextCategory>]>,
    pub(super) exact_categories: Option<Arc<[Option<PromptContextCategory>]>>,
    pub(super) current_input: bool,
}

impl PromptItemProvenance {
    pub(super) fn new(categories: Vec<Option<PromptContextCategory>>, current_input: bool) -> Self {
        Self {
            categories: categories.into(),
            exact_categories: None,
            current_input,
        }
    }

    pub(super) fn categories(&self) -> &[Option<PromptContextCategory>] {
        self.exact_categories.as_deref().unwrap_or(&self.categories)
    }
}

#[derive(Debug)]
enum AlignedPromptChunk {
    Items(Arc<[PromptItemProvenance]>),
    Pair { older: Arc<Self>, newer: Arc<Self> },
}

/// Keep the assembled prefix and append chunks immutable across snapshots.
/// Equal-rank chunks merge by sharing their children, not copying entries.
/// The root list and traversal stack are logarithmic in the number of appends.
#[derive(Clone, Debug, Default)]
pub(super) struct AlignedPromptItems {
    pub(super) base: Arc<[PromptItemProvenance]>,
    suffix: Arc<[(usize, Arc<AlignedPromptChunk>)]>,
    // Exact built-in fragments change only a few aligned positions. Keep the
    // prepared base and append chunks shared instead of flattening them.
    pub(super) replacements: Option<Arc<BTreeMap<usize, PromptItemProvenance>>>,
    pub(super) len: usize,
}

impl From<Vec<PromptItemProvenance>> for AlignedPromptItems {
    fn from(items: Vec<PromptItemProvenance>) -> Self {
        Self {
            len: items.len(),
            base: items.into(),
            ..Self::default()
        }
    }
}

impl AlignedPromptItems {
    pub(super) fn appended(&self, items: Arc<[PromptItemProvenance]>) -> Self {
        if items.is_empty() {
            return self.clone();
        }
        let len = self.len + items.len();
        if self.len == 0 {
            return Self {
                base: items,
                len,
                ..Self::default()
            };
        }
        let mut suffix = self.suffix.to_vec();
        let mut rank = 0;
        let mut chunk = Arc::new(AlignedPromptChunk::Items(items));
        while let Some((_, older)) = suffix.pop_if(|(older_rank, _)| *older_rank == rank) {
            chunk = Arc::new(AlignedPromptChunk::Pair {
                older,
                newer: chunk,
            });
            rank += 1;
        }
        suffix.push((rank, chunk));
        Self {
            base: Arc::clone(&self.base),
            suffix: suffix.into(),
            replacements: self.replacements.clone(),
            len,
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &PromptItemProvenance> {
        // Readers walk aligned positions in request order. Visit each chunk
        // once, without flattening entries or descending the tree per item.
        let mut pending = self
            .suffix
            .iter()
            .rev()
            .map(|(_, chunk)| chunk.as_ref())
            .collect::<Vec<_>>();
        let suffix = std::iter::from_fn(move || {
            while let Some(chunk) = pending.pop() {
                match chunk {
                    AlignedPromptChunk::Items(items) => return Some(items.iter()),
                    AlignedPromptChunk::Pair { older, newer } => {
                        pending.push(newer.as_ref());
                        pending.push(older.as_ref());
                    }
                }
            }
            None
        });
        let mut replacements = self.replacements.iter().flat_map(|items| items.iter());
        let mut next_replacement = replacements.next();
        self.base
            .iter()
            .chain(suffix.flatten())
            .enumerate()
            .map(move |(index, provenance)| {
                if let Some((replacement_index, replacement)) = next_replacement
                    && *replacement_index == index
                {
                    next_replacement = replacements.next();
                    replacement
                } else {
                    provenance
                }
            })
    }
}
