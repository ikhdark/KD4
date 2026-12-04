use std::sync::Arc;

use ahash::AHashSet;
use referencing::{Draft, Error, Registry, Resolved, Resolver, Uri, Vocabulary};
use serde_json::{Map, Value};

// Bound our own call stacks and the eagerly cloned output (including literal data).
// Reference chains are separately tracked by bundling's work queue.
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 262_144;
const MAX_TEXT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) struct Budget {
    nodes: usize,
    bytes: usize,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            nodes: MAX_NODES,
            bytes: MAX_TEXT_BYTES,
        }
    }
}
impl Budget {
    #[cfg(test)]
    pub(crate) fn with_nodes(nodes: usize) -> Self {
        Self {
            nodes,
            ..Self::default()
        }
    }

    pub(crate) fn visit(&mut self, depth: usize, uri: &str) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(failure(uri, "schema transformation nesting limit exceeded"));
        }
        self.nodes = self
            .nodes
            .checked_sub(1)
            .ok_or_else(|| failure(uri, "schema transformation node limit exceeded"))?;
        Ok(())
    }

    pub(crate) fn text(&mut self, text: &str, uri: &str) -> Result<(), Error> {
        self.bytes = self
            .bytes
            .checked_sub(text.len())
            .ok_or_else(|| failure(uri, "schema transformation string byte limit exceeded"))?;
        Ok(())
    }

    pub(crate) fn measure(&mut self, value: &Value, depth: usize, uri: &str) -> Result<(), Error> {
        self.visit(depth, uri)?;
        match value {
            Value::Array(items) => {
                for item in items {
                    self.measure(item, depth + 1, uri)?;
                }
            }
            Value::Object(object) => {
                for (key, value) in object {
                    self.text(key, uri)?;
                    self.measure(value, depth + 1, uri)?;
                }
            }
            Value::String(text) => self.text(text, uri)?,
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn copy(&mut self, value: &Value, depth: usize, uri: &str) -> Result<Value, Error> {
        self.measure(value, depth, uri)?;
        Ok(value.clone())
    }
}

pub(crate) fn failure(uri: &str, message: &'static str) -> Error {
    Error::unretrievable(uri, std::io::Error::other(message).into())
}

pub(crate) const fn classical(draft: Draft) -> bool {
    matches!(draft, Draft::Draft4 | Draft::Draft6 | Draft::Draft7)
}

pub(crate) fn definitions(draft: Draft) -> &'static str {
    if classical(draft) {
        "definitions"
    } else {
        "$defs"
    }
}

pub(crate) fn draft_uri(draft: Draft) -> Option<&'static str> {
    match draft {
        Draft::Draft4 => Some("http://json-schema.org/draft-04/schema#"),
        Draft::Draft6 => Some("http://json-schema.org/draft-06/schema#"),
        Draft::Draft7 => Some("http://json-schema.org/draft-07/schema#"),
        Draft::Draft201909 => Some("https://json-schema.org/draft/2019-09/schema"),
        Draft::Draft202012 => Some("https://json-schema.org/draft/2020-12/schema"),
        _ => None,
    }
}

pub(crate) fn root_resolver<'r>(
    registry: &'r Registry<'r>,
    base: &Uri<String>,
    schema: &Value,
    draft: Draft,
) -> Result<Resolver<'r>, Error> {
    let base = crate::compiler::normalize_base_uri(registry, base);
    registry
        .resolver(base)
        .in_subresource(draft.create_resource_ref(schema))
}

pub(crate) fn enter<'r>(
    schema: &Value,
    draft: Draft,
    resolver: &Resolver<'r>,
) -> Result<(Draft, Resolver<'r>), Error> {
    let draft = draft.detect(schema);
    Ok((
        draft,
        resolver.in_subresource(draft.create_resource_ref(schema))?,
    ))
}

pub(crate) fn resource_uri(
    resolver: &Resolver<'_>,
    reference: &str,
) -> Result<Arc<Uri<String>>, Error> {
    let base = resolver.base_uri();
    let document = reference
        .split_once('#')
        .map_or(reference, |(document, _)| document);
    if document.is_empty() {
        Ok(base)
    } else {
        resolver.resolve_uri(&base.borrow(), document)
    }
}

pub(crate) fn absolute_ref(resolver: &Resolver<'_>, reference: &str) -> Result<String, Error> {
    // Don't normalize the fragment: the referencing implementation interprets the
    // original escape sequences, and its decoded JSON Pointer is the authority.
    let uri = resource_uri(resolver, reference)?;
    let Some((_, fragment)) = reference.split_once('#') else {
        return Ok(uri.to_string());
    };
    Ok(format!("{}#{fragment}", uri.as_str()))
}

// The 0.60 resolver retains the retrieval URI when looking up a document
// root, even if the document declares a different canonical identifier.
// Conversely, looking up its canonical URI (or a pointer crossing an ID)
// already positions the resolver. Check identity before adopting a new base.
pub(crate) fn canonical_context<'r>(
    document: &Value,
    draft: Draft,
    retrieval: &Resolver<'r>,
) -> Result<Option<Resolver<'r>>, Error> {
    let candidate = retrieval.in_subresource(draft.create_resource_ref(document))?;
    let candidate_uri = candidate.base_uri();
    if candidate_uri != retrieval.base_uri()
        && retrieval
            .lookup(candidate_uri.as_str())
            .is_ok_and(|entry| std::ptr::eq(entry.contents(), document))
    {
        Ok(Some(candidate))
    } else {
        Ok(None)
    }
}

pub(crate) fn lookup_static<'r>(
    resolver: &Resolver<'r>,
    reference: &str,
) -> Result<Resolved<'r>, Error> {
    let document_uri = resource_uri(resolver, reference)?;
    let (document, retrieval, draft) = resolver.lookup(document_uri.as_str())?.into_inner();
    if let Some(canonical) = canonical_context(document, draft, &retrieval)? {
        let mut reference_at_canonical = canonical.base_uri().to_string();
        if let Some((_, fragment)) = reference.split_once('#') {
            reference_at_canonical.push('#');
            reference_at_canonical.push_str(fragment);
        }
        resolver.lookup(&reference_at_canonical)
    } else {
        resolver.lookup(reference)
    }
}

pub(crate) fn scoped_reference(draft: Draft, object: &Map<String, Value>) -> bool {
    match draft {
        Draft::Draft201909 => object.contains_key("$recursiveRef"),
        Draft::Draft202012 | Draft::Unknown => object.contains_key("$dynamicRef"),
        _ => false,
    }
}

// Use referencing's draft-specific position rules. Walk through exactly one
// container level to reach those positions; never interpret the map or array
// holding child schemas as a schema itself.
pub(crate) fn rewrite_children(
    schema: &Value,
    draft: Draft,
    resolver: &Resolver<'_>,
    budget: &mut Budget,
    depth: usize,
    mut rewrite: impl FnMut(&Value, &mut Budget, usize) -> Result<Value, Error>,
) -> Result<Map<String, Value>, Error> {
    let object = schema.as_object().expect("called with schema object");
    let uri = resolver.base_uri();
    let mut children = AHashSet::new();
    for child in draft.subresources_of(schema) {
        budget.visit(depth, uri.as_str())?;
        children.insert(std::ptr::from_ref(child));
    }
    let vocabulary = (draft == Draft::Unknown).then(|| resolver.find_vocabularies(draft, schema));
    let mut result = Map::new();
    for (key, value) in object {
        budget.text(key, uri.as_str())?;
        let enabled = vocabulary.as_ref().is_none_or(|active| match key.as_str() {
            "$defs" | "definitions" => true,
            "unevaluatedItems" | "unevaluatedProperties" => {
                active.contains(&Vocabulary::Unevaluated)
            }
            "contentSchema" => active.contains(&Vocabulary::Content),
            _ => active.contains(&Vocabulary::Applicator),
        });
        let transformed = if !enabled {
            budget.copy(value, depth + 1, uri.as_str())?
        } else if children.contains(&std::ptr::from_ref(value)) {
            rewrite(value, budget, depth + 1)?
        } else if let Some(items) = value.as_array() {
            budget.visit(depth + 1, uri.as_str())?;
            let mut output = Vec::new();
            for item in items {
                output.push(if children.contains(&std::ptr::from_ref(item)) {
                    rewrite(item, budget, depth + 2)?
                } else {
                    budget.copy(item, depth + 2, uri.as_str())?
                });
            }
            Value::Array(output)
        } else if let Some(map) = value.as_object() {
            budget.visit(depth + 1, uri.as_str())?;
            let mut output = Map::new();
            for (name, child) in map {
                budget.text(name, uri.as_str())?;
                let child = if children.contains(&std::ptr::from_ref(child)) {
                    rewrite(child, budget, depth + 2)?
                } else {
                    budget.copy(child, depth + 2, uri.as_str())?
                };
                output.insert(name.clone(), child);
            }
            Value::Object(output)
        } else {
            budget.copy(value, depth + 1, uri.as_str())?
        };
        result.insert(key.clone(), transformed);
    }
    Ok(result)
}
