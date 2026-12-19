use std::{collections::VecDeque, sync::Arc};

use crate::{compiler, options::ValidationOptions};
use ahash::AHashSet;
use jsonschema_value::Json;
#[cfg(feature = "resolve-async")]
use referencing::AsyncRetrieve;
use referencing::{Draft, Error, Registry, Resolver, Retrieve, Uri};
use serde_json::{Map, Value};

#[path = "transform.rs"]
pub(crate) mod transform;

use transform::{
    absolute_ref, canonical_context, classical, definitions, draft_uri, enter, failure,
    resource_uri, root_resolver, scoped_reference, Budget,
};

fn bundle_prepared(
    schema: &Value,
    draft: Draft,
    registry: &Registry<'_>,
    base_uri: &Uri<String>,
) -> Result<Value, Error> {
    let resolver = root_resolver(registry, base_uri, schema, draft)?;
    bundle_from_registry(schema, draft, &resolver, &mut Budget::default())
}

pub(crate) fn bundle_with_options<F: Json>(
    config: &ValidationOptions<'_, Arc<dyn Retrieve>, F>,
    schema: &Value,
) -> Result<Value, referencing::Error> {
    let draft = config.draft_for(schema)?;
    Budget::default().measure(schema, 0, compiler::DEFAULT_BASE_URI)?;
    let resource = draft.create_resource_ref(schema);
    if let Some(registry) = config.registry {
        let base_uri = compiler::resolve_base_uri(config.base_uri.as_ref(), None)?;
        let registry = registry
            .add(base_uri.as_str(), resource)?
            .retriever(config.retriever.clone())
            .draft(draft)
            .prepare()?;
        return bundle_prepared(schema, draft, &registry, &base_uri);
    }
    let (registry, base_uri) = compiler::build_registry(config, draft, resource, None)?;
    bundle_prepared(schema, draft, &registry, &base_uri)
}

#[cfg(feature = "resolve-async")]
pub(crate) async fn bundle_with_options_async<F: Json>(
    config: &ValidationOptions<'_, Arc<dyn AsyncRetrieve>, F>,
    schema: &Value,
) -> Result<Value, referencing::Error> {
    let draft = config.draft_for(schema).await?;
    Budget::default().measure(schema, 0, compiler::DEFAULT_BASE_URI)?;
    let resource = draft.create_resource_ref(schema);
    if let Some(registry) = config.registry {
        let base_uri = compiler::resolve_base_uri(config.base_uri.as_ref(), None)?;
        let registry = registry
            .add(base_uri.as_str(), resource)?
            .async_retriever(config.retriever.clone())
            .draft(draft)
            .async_prepare()
            .await?;
        return bundle_prepared(schema, draft, &registry, &base_uri);
    }
    let (registry, base_uri) =
        compiler::build_registry_async(config, draft, resource, None).await?;
    bundle_prepared(schema, draft, &registry, &base_uri)
}

pub(crate) fn bundle_from_registry(
    schema: &Value,
    draft: Draft,
    resolver: &Resolver<'_>,
    budget: &mut Budget,
) -> Result<Value, Error> {
    let base = resolver.base_uri();
    let mut work = Work::default();
    work.present.insert(base.clone());
    work.walk(schema, draft, resolver, 0, budget)?;
    let mut extras = Vec::new();

    // Pending entries identify resources, not the contents returned by a
    // fragment lookup. Scan the complete resource before following its edges so
    // aliases to its embedded resources never cause redundant embeddings.
    loop {
        while let Some(lookup_uri) = work.pending.pop_front() {
            if !work.present.insert(lookup_uri.clone()) {
                continue;
            }
            let (document, retrieval, document_draft) =
                resolver.lookup(lookup_uri.as_str())?.into_inner();
            let established = canonical_context(document, document_draft, &retrieval)?;
            let aliased = established.is_some();
            let canonical = established.as_ref().unwrap_or(&retrieval);
            let candidate_uri = canonical.base_uri();
            work.walk(document, document_draft, canonical, 0, budget)?;
            if aliased && work.present.insert(candidate_uri.clone()) {
                let embedded = embed(
                    document,
                    document_draft,
                    canonical,
                    &candidate_uri,
                    false,
                    budget,
                )?;
                extras.push((candidate_uri, document_draft, embedded));
            }
            let embedded = embed(
                document,
                document_draft,
                canonical,
                &lookup_uri,
                aliased,
                budget,
            )?;
            extras.push((lookup_uri, document_draft, embedded));
        }
        let Some((target, resolver, target_draft)) = work.pointers.pop_front() else {
            break;
        };
        if !work.structural.contains(&std::ptr::from_ref(target)) {
            // JSON Pointers can also select values outside standard schema
            // positions. Process those actual targets only after structural
            // descent has recovered the dialect and base of ordinary targets.
            work.walk(target, target_draft.detect(target), &resolver, 0, budget)?;
        }
    }

    let mut root = budget.copy(schema, 0, base.as_str())?;
    if extras.is_empty() {
        return Ok(root);
    }
    let object = root
        .as_object_mut()
        .expect("only objects can contain references");
    if let Some(reference) = object
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|_| classical(draft))
    {
        // Older drafts ignore an ID adjacent to a $ref. Do not return a
        // seemingly portable document if this edge still needs the caller's
        // retrieval base to resolve.
        let document = reference.split_once('#').map_or(reference, |(uri, _)| uri);
        if *resource_uri(resolver, reference)? != referencing::uri::from_str(document)? {
            return Err(failure(
                base.as_str(),
                "classic root $ref depends on the configured retrieval base",
            ));
        }
    } else if base.as_str() != compiler::DEFAULT_BASE_URI {
        let keyword = draft.id_keyword();
        if object.get(keyword).and_then(Value::as_str) != Some(base.as_str()) {
            budget.text(base.as_str(), base.as_str())?;
            object.insert(keyword.to_owned(), Value::String(base.to_string()));
        }
    }
    let preferred = definitions(draft);
    let storage = if object.get(preferred).is_some_and(Value::is_object) {
        preferred
    } else if !classical(draft) && object.get("definitions").is_some_and(Value::is_object) {
        "definitions"
    } else if object.contains_key(preferred) {
        return Err(failure(
            base.as_str(),
            "bundle has no usable definitions container",
        ));
    } else {
        object.insert(preferred.to_owned(), Value::Object(Map::new()));
        preferred
    };
    let definitions = object
        .get_mut(storage)
        .and_then(Value::as_object_mut)
        .expect("selected a definition map");
    for (uri, embedded_draft, mut schema) in extras {
        let uri = uri.as_str();
        budget.text(uri, base.as_str())?;
        let object = schema.as_object_mut().expect("embedded resources have IDs");
        if embedded_draft != draft {
            if !object.contains_key("$schema") {
                if let Some(meta) = draft_uri(embedded_draft) {
                    object.insert("$schema".to_owned(), Value::String(meta.to_owned()));
                }
            }
            if embedded_draft.id_keyword() != draft.id_keyword()
                && !object.contains_key(draft.id_keyword())
            {
                object.insert(draft.id_keyword().to_owned(), Value::String(uri.to_owned()));
            }
        }
        if definitions.contains_key(uri) {
            // The storage key is not an ID. Keep the caller's entry and choose
            // another key without changing the original reference string.
            let mut suffix = 1;
            loop {
                budget.visit(0, base.as_str())?;
                let name = format!("{uri}-{suffix}");
                if !definitions.contains_key(&name) {
                    definitions.insert(name, schema);
                    break;
                }
                suffix += 1;
            }
        } else {
            definitions.insert(uri.to_owned(), schema);
        }
    }
    Budget::default().measure(&root, 0, base.as_str())?;
    Ok(root)
}

#[derive(Default)]
struct Work<'r> {
    examined: AHashSet<Arc<Uri<String>>>,
    present: AHashSet<Arc<Uri<String>>>,
    pending: VecDeque<Arc<Uri<String>>>,
    structural: AHashSet<*const Value>,
    targets: AHashSet<(*const Value, Arc<Uri<String>>)>,
    pointers: VecDeque<(&'r Value, Resolver<'r>, Draft)>,
}
impl<'r> Work<'r> {
    fn enqueue(&mut self, uri: Arc<Uri<String>>) {
        if !self.present.contains(&uri) && self.examined.insert(uri.clone()) {
            self.pending.push_back(uri);
        }
    }

    fn walk(
        &mut self,
        schema: &Value,
        draft: Draft,
        resolver: &Resolver<'r>,
        depth: usize,
        budget: &mut Budget,
    ) -> Result<(), Error> {
        let base = resolver.base_uri();
        if !self
            .targets
            .insert((std::ptr::from_ref(schema), base.clone()))
        {
            return Ok(());
        }
        self.structural.insert(std::ptr::from_ref(schema));
        budget.visit(depth, base.as_str())?;
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let resolved = resolver.lookup_static(reference)?;
            self.enqueue(resource_uri(resolver, reference)?);
            if reference
                .split_once('#')
                .is_some_and(|(_, fragment)| {
                    percent_encoding::percent_decode_str(fragment).next() == Some(b'/')
                })
            {
                self.pointers.push_back(resolved.into_inner());
            }
        }
        for child in draft.subresources_of(schema) {
            let (draft, resolver) = enter(child, draft, resolver)?;
            if child.is_object() && draft.create_resource_ref(child).id().is_some() {
                self.present.insert(resolver.base_uri());
            }
            self.walk(child, draft, &resolver, depth + 1, budget)?;
        }
        Ok(())
    }
}

fn embed(
    schema: &Value,
    draft: Draft,
    canonical: &Resolver<'_>,
    uri: &Uri<String>,
    aliased: bool,
    budget: &mut Budget,
) -> Result<Value, Error> {
    let uri = uri.as_str();
    let mut object = match schema {
        Value::Bool(true) => Map::new(),
        Value::Bool(false) => Map::from_iter([("not".to_owned(), Value::Object(Map::new()))]),
        Value::Object(object) if classical(draft) && object.contains_key("$ref") => {
            // A classic $ref object ignores siblings, including a would-be
            // ID. Use a separate assertion object for the edge. If ignored
            // sibling values could themselves be schemas or contain pointer
            // targets, wrapping cannot preserve both the original paths and
            // their inactive semantics.
            if object.iter().any(|(key, value)| {
                key != "definitions"
                    && (value.is_object() || value.is_array() || value.is_boolean())
            }) {
                return Err(failure(
                    uri,
                    "cannot keep pointer locations and ignored siblings of a classic external $ref",
                ));
            }
            let mut wrapper = Map::new();
            for key in ["$schema", "definitions"] {
                if let Some(value) = object.get(key) {
                    wrapper.insert(key.to_owned(), budget.copy(value, 2, uri)?);
                }
            }
            let reference = object.get("$ref").expect("checked key");
            let child = Map::from_iter([("$ref".to_owned(), budget.copy(reference, 3, uri)?)]);
            wrapper.insert("allOf".to_owned(), Value::Array(vec![Value::Object(child)]));
            wrapper
        }
        Value::Object(_) if aliased => rewrite_alias(schema, draft, canonical, budget, 2)?
            .as_object_mut()
            .map(std::mem::take)
            .expect("object schema"),
        Value::Object(_) => {
            let Value::Object(object) = budget.copy(schema, 2, uri)? else {
                unreachable!("checked object")
            };
            object
        }
        _ => {
            return Err(failure(
                uri,
                "external reference does not identify a schema document",
            ))
        }
    };
    budget.text(uri, uri)?;
    object.insert(draft.id_keyword().to_owned(), Value::String(uri.to_owned()));
    Ok(Value::Object(object))
}

fn rewrite_alias(
    schema: &Value,
    draft: Draft,
    resolver: &Resolver<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Value, Error> {
    let base = resolver.base_uri();
    let Some(original) = schema.as_object() else {
        return budget.copy(schema, depth, base.as_str());
    };
    budget.visit(depth, base.as_str())?;
    if scoped_reference(draft, original)
        || original.contains_key("$dynamicAnchor")
        || original.contains_key("$recursiveAnchor")
    {
        return Err(failure(
            base.as_str(),
            "cannot preserve dynamic scope under a retrieval alias",
        ));
    }
    let mut result = transform::rewrite_children(
        schema,
        draft,
        resolver,
        budget,
        depth,
        |child, budget, depth| {
            let (draft, resolver) = enter(child, draft, resolver)?;
            rewrite_alias(child, draft, &resolver, budget, depth)
        },
    )?;
    if let Some(reference) = original.get("$ref").and_then(Value::as_str) {
        let absolute = absolute_ref(resolver, reference)?;
        budget.text(&absolute, base.as_str())?;
        result.insert("$ref".to_owned(), Value::String(absolute));
    }
    if draft.create_resource_ref(schema).id().is_some() {
        budget.text(base.as_str(), base.as_str())?;
        result.insert(
            draft.id_keyword().to_owned(),
            Value::String(base.to_string()),
        );
    }
    Ok(Value::Object(result))
}
