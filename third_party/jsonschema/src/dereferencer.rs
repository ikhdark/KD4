use std::sync::Arc;

use ahash::AHashSet;
use jsonschema_value::Json;
#[cfg(feature = "resolve-async")]
use referencing::AsyncRetrieve;
use referencing::{Draft, Registry, Resolver, Retrieve, Uri};
use serde_json::{Map, Value};

use crate::{
    bundler::{bundle_from_registry, transform},
    compiler,
    options::ValidationOptions,
};

use transform::{absolute_ref, classical, enter, failure, root_resolver, scoped_reference, Budget};

fn dereference_from_registry(
    schema: &Value,
    draft: Draft,
    registry: &Registry<'_>,
    base_uri: &Uri<String>,
) -> Result<Value, referencing::Error> {
    let resolver = root_resolver(registry, base_uri, schema, draft)?;
    let mut budget = Budget::default();
    let mut walk = Walk::default();
    let output = walk.schema(schema, draft, &resolver, false, 0, &mut budget)?;
    if walk.retained_reference {
        // A retained edge can still point at an external resource. Embed the
        // complete document at its original URI, rather than returning a
        // relocated, non-resolving fragment.
        let document = if classical(draft) && schema.get("$ref").is_some() {
            // Ignored classic siblings can still be pointer targets. When a
            // cycle survives, do not discard their original locations.
            schema
        } else {
            &output
        };
        bundle_from_registry(document, draft, &resolver, &mut budget)
    } else {
        Budget::default().measure(&output, 0, resolver.base_uri().as_str())?;
        Ok(output)
    }
}

pub(crate) fn dereference_with_options<F: Json>(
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
        return dereference_from_registry(schema, draft, &registry, &base_uri);
    }
    let (registry, base_uri) = compiler::build_registry(config, draft, resource, None)?;
    dereference_from_registry(schema, draft, &registry, &base_uri)
}

#[cfg(feature = "resolve-async")]
pub(crate) async fn dereference_with_options_async<F: Json>(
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
        return dereference_from_registry(schema, draft, &registry, &base_uri);
    }
    let (registry, base_uri) =
        compiler::build_registry_async(config, draft, resource, None).await?;
    dereference_from_registry(schema, draft, &registry, &base_uri)
}

#[derive(Default)]
struct Walk {
    // The address belongs to an immutable, live Registry value, and distinguishes
    // different targets under one URI. Include the base because one value can be
    // exposed under aliases with different reference resolution contexts.
    active: AHashSet<(*const Value, Arc<Uri<String>>)>,
    retained_reference: bool,
}

impl Walk {
    fn schema(
        &mut self,
        schema: &Value,
        draft: Draft,
        resolver: &Resolver<'_>,
        relocated: bool,
        depth: usize,
        budget: &mut Budget,
    ) -> Result<Value, referencing::Error> {
        let Some(object) = schema.as_object() else {
            return budget.copy(schema, depth, resolver.base_uri().as_str());
        };
        let base = resolver.base_uri();
        budget.visit(depth, base.as_str())?;
        if relocated && scoped_reference(draft, object) {
            return Err(failure(
                base.as_str(),
                "dereferencing this target would change the scope of a dynamic reference",
            ));
        }

        let Some(reference) = object.get("$ref").and_then(Value::as_str) else {
            return self.siblings(schema, draft, resolver, relocated, depth, budget);
        };

        let resolved = transform::lookup_static(resolver, reference)?;
        let (target, target_resolver, tagged_draft) = resolved.into_inner();
        let target_draft = tagged_draft.detect(target);
        let key = (std::ptr::from_ref(target), target_resolver.base_uri());
        // allOf cannot switch the dialect of its target. Keep the original edge
        // to the indicated resource for dialect changes (including custom meta-
        // schemas whose vocabulary might not implement allOf).
        if draft != target_draft || draft == Draft::Unknown || !self.active.insert(key.clone()) {
            self.retained_reference = true;
            let mut kept = if classical(draft) || draft == Draft::Unknown {
                budget.copy(schema, depth, base.as_str())?
            } else {
                self.siblings(schema, draft, resolver, relocated, depth, budget)?
            };
            if relocated {
                let absolute = absolute_ref(resolver, reference)?;
                budget.text(&absolute, base.as_str())?;
                let kept_object = kept.as_object_mut().expect("retained object schema");
                kept_object.remove(draft.id_keyword());
                kept_object.insert("$ref".to_owned(), Value::String(absolute));
            }
            return Ok(kept);
        }

        // lookup already positioned the resolver: applying the target ID again
        // would redirect the relative references of an identified fragment.
        let inlined = self.schema(
            target,
            target_draft,
            &target_resolver,
            true,
            depth + 1,
            budget,
        )?;
        self.active.remove(&key);

        if classical(draft) {
            // Classic drafts ignore all adjacent assertions. Retain the original
            // definitions as storage for any surviving reference into the root.
            if !relocated {
                if let Some(definitions) = object.get("definitions") {
                    let mut result = Map::new();
                    result.insert(
                        "definitions".to_owned(),
                        budget.copy(definitions, depth + 1, base.as_str())?,
                    );
                    if let Some(meta) = object.get("$schema") {
                        result.insert(
                            "$schema".to_owned(),
                            budget.copy(meta, depth + 1, base.as_str())?,
                        );
                    }
                    append_all_of(&mut result, inlined);
                    return Ok(Value::Object(result));
                }
                if let Some(meta) = object.get("$schema") {
                    let mut result = Map::new();
                    result.insert(
                        "$schema".to_owned(),
                        budget.copy(meta, depth + 1, base.as_str())?,
                    );
                    append_all_of(&mut result, inlined);
                    return Ok(Value::Object(result));
                }
            }
            return Ok(inlined);
        }

        let Value::Object(mut siblings) =
            self.siblings(schema, draft, resolver, relocated, depth, budget)?
        else {
            unreachable!("walking object siblings returns an object")
        };
        siblings.remove("$ref");
        if siblings.is_empty() {
            return Ok(inlined);
        }
        // Keep the reference target a separate schema so its applicators never
        // become adjacent to different sibling keywords. Like $ref, allOf also
        // contributes the target's evaluation coverage to unevaluated*.
        append_all_of(&mut siblings, inlined);
        Ok(Value::Object(siblings))
    }

    fn siblings(
        &mut self,
        schema: &Value,
        draft: Draft,
        resolver: &Resolver<'_>,
        relocated: bool,
        depth: usize,
        budget: &mut Budget,
    ) -> Result<Value, referencing::Error> {
        let mut result = transform::rewrite_children(
            schema,
            draft,
            resolver,
            budget,
            depth,
            |child, budget, depth| {
                let (draft, resolver) = enter(child, draft, resolver)?;
                self.schema(child, draft, &resolver, relocated, depth, budget)
            },
        )?;
        if relocated {
            // The original resource keeps its identifiers and anchors. The
            // copied assertions must not register a second resource/anchor.
            result.remove(draft.id_keyword());
            if matches!(
                draft,
                Draft::Draft201909 | Draft::Draft202012 | Draft::Unknown
            ) {
                result.remove("$anchor");
                result.remove("$dynamicAnchor");
                result.remove("$recursiveAnchor");
            }
        }
        Ok(Value::Object(result))
    }
}

fn append_all_of(object: &mut Map<String, Value>, target: Value) {
    match object.get_mut("allOf") {
        Some(Value::Array(existing)) => existing.push(target),
        _ => {
            object.insert("allOf".to_owned(), Value::Array(vec![target]));
        }
    }
}

#[cfg(test)]
#[path = "../tests/audit_transform.rs"]
mod audit_transform;
