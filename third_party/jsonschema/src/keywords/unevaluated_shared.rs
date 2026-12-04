//! Shared coverage dispatch and arena storage for the unevaluated keywords.
use ahash::{AHashMap, AHashSet};
use referencing::{Draft, Resolved, Uri, Vocabulary};
use serde_json::{Map, Value};
use std::{collections::hash_map::Entry, ops::Index, sync::Arc};

use crate::{compiler::Context, Json, ValidationError};

/// Custom keyword factories supply validation, not the built-in's coverage annotations.
/// Under the legacy sibling rule, the compiler handles `$ref` before looking for overrides.
pub(super) fn builtin<F: Json>(ctx: &Context<'_, F>, keyword: &str) -> bool {
    (!ctx.is_keyword_overridden(keyword)
        || (keyword == "$ref" && !ctx.supports_adjacent_validation()))
        && super::get_for_draft(ctx, keyword).is_some()
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct MarkerId(usize);

#[derive(PartialEq, Eq, Hash)]
struct MarkerKey {
    schema: usize,
    base: Arc<Uri<String>>,
    draft: Draft,
    applicator: bool,
    unevaluated: bool,
    // The resolver's scope is innermost first and grows each time a reference crosses a
    // resource boundary. For dynamic anchors only the outermost occurrence of any URI
    // can win. For recursive anchors the first missing anchor is a barrier.
    dynamic: Vec<Uri<String>>,
    recursive: RecursiveScope,
}

#[derive(PartialEq, Eq, Hash)]
enum RecursiveScope {
    Open(Option<Uri<String>>),
    Blocked(Option<Uri<String>>),
    Error(Uri<String>),
}

#[derive(Clone, Copy)]
enum RecursiveAnchor {
    Present,
    Missing,
    Error,
}

/// All nodes live in the arena; both completed references and back edges are just indices.
/// Reserve the index before visiting children so that cycles do not need owning edges.
pub(super) struct Builder<T> {
    keys: AHashMap<MarkerKey, MarkerId>,
    nodes: Vec<Option<T>>,
    recursive_anchors: AHashMap<Uri<String>, RecursiveAnchor>,
}

pub(super) struct Graph<T>(Vec<T>);

impl<T> Default for Builder<T> {
    fn default() -> Self {
        Self {
            keys: AHashMap::new(),
            nodes: Vec::new(),
            recursive_anchors: AHashMap::new(),
        }
    }
}

impl<T> Builder<T> {
    /// `Err(existing)` reuses a pending or completed marker; `Ok(new)` must be filled.
    pub(super) fn reserve<F: Json>(
        &mut self,
        ctx: &Context<'_, F>,
        schema: &Map<String, Value>,
    ) -> Result<MarkerId, MarkerId> {
        let scope = ctx.resolver().dynamic_scope();
        let uris = scope.iter().collect::<Vec<_>>();
        let mut seen = AHashSet::with_capacity(uris.len());
        let dynamic = uris
            .iter()
            .rev()
            .copied()
            .filter(|uri| seen.insert(*uri))
            .cloned()
            .collect();
        let mut recursive = RecursiveScope::Open(None);
        for uri in uris {
            let anchor = *self
                .recursive_anchors
                .entry(uri.clone())
                .or_insert_with(|| match ctx.lookup(uri.as_str()) {
                    Ok(resolved) => {
                        if resolved.contents().get("$recursiveAnchor") == Some(&Value::Bool(true)) {
                            RecursiveAnchor::Present
                        } else {
                            RecursiveAnchor::Missing
                        }
                    }
                    Err(_) => RecursiveAnchor::Error,
                });
            match anchor {
                RecursiveAnchor::Present => recursive = RecursiveScope::Open(Some(uri.clone())),
                RecursiveAnchor::Missing => {
                    let RecursiveScope::Open(last) = recursive else {
                        unreachable!()
                    };
                    recursive = RecursiveScope::Blocked(last);
                    break;
                }
                RecursiveAnchor::Error => {
                    recursive = RecursiveScope::Error(uri.clone());
                    break;
                }
            }
        }
        match self.keys.entry(MarkerKey {
            schema: std::ptr::from_ref(schema) as usize,
            base: ctx.resolver().base_uri(),
            draft: ctx.draft(),
            applicator: ctx.has_vocabulary(&Vocabulary::Applicator),
            unevaluated: ctx.has_vocabulary(&Vocabulary::Unevaluated),
            dynamic,
            recursive,
        }) {
            Entry::Occupied(entry) => Err(*entry.get()),
            Entry::Vacant(entry) => {
                let index = MarkerId(self.nodes.len());
                entry.insert(index);
                self.nodes.push(None);
                Ok(index)
            }
        }
    }

    pub(super) fn fill(&mut self, id: MarkerId, node: T) {
        debug_assert!(self.nodes[id.0].is_none());
        self.nodes[id.0] = Some(node);
    }

    pub(super) fn finish(self) -> Graph<T> {
        Graph(
            self.nodes
                .into_iter()
                .map(|node| node.expect("a reserved coverage marker must be filled"))
                .collect(),
        )
    }
}

#[cfg(test)]
impl<T> Graph<T> {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }
}

impl<T> Index<MarkerId> for Graph<T> {
    type Output = T;

    fn index(&self, id: MarkerId) -> &Self::Output {
        &self.0[id.0]
    }
}

/// Coverage edges do not change the instance. This local stack can therefore stop cycles even
/// without a backend-provided instance identity; the validation context still tracks reentry
/// from ordinary validators for backends that expose an identity.
pub(super) type Active = Vec<MarkerId>;

pub(super) fn lookup<'a, F: Json>(
    ctx: &Context<'a, F>,
    parent: &Map<String, Value>,
    keyword: &str,
) -> Result<Option<Resolved<'a>>, ValidationError<'static>> {
    if !builtin(ctx, keyword) {
        return Ok(None);
    }
    let Some(Value::String(reference)) = parent.get(keyword) else {
        return Ok(None);
    };
    let resolved = if keyword == "$recursiveRef" {
        ctx.lookup_recursive_reference()
    } else {
        // In referencing 0.60, lookup dispatches dynamic anchors using the resolver's scope.
        ctx.lookup(reference)
    }?;
    // The ordinary reference compiler skips direct self references. This schema's own
    // applicators are already walked, so only distinct targets can add coverage.
    if keyword != "$recursiveRef"
        && resolved
            .contents()
            .as_object()
            .is_some_and(|target| std::ptr::eq(target, parent))
    {
        return Ok(None);
    }
    Ok(Some(resolved))
}
