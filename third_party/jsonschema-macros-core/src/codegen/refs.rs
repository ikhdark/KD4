use crate::codegen::emit::ValueEmitter;
use std::{borrow::Cow, sync::Arc};

use referencing::Uri;
use serde_json::Value;

use super::{draft::DraftExt, CompileContext};

pub(crate) struct ResolvedRef {
    pub(crate) schema: Value,
    pub(crate) location: String,
    /// Bytes in the canonical pointer before the innermost resource starts.
    pub(crate) resource_start: usize,
    /// Base URI of the resolved schema (for resolving nested references)
    pub(crate) base_uri: Arc<Uri<String>>,
}

/// Resolve a short top-level `$ref` chain for schema-shape analysis.
pub(super) fn resolve_lone_top_level_ref<'b, E: ValueEmitter>(
    ctx: &mut CompileContext<'_, E>,
    schema: &'b Value,
) -> Cow<'b, Value> {
    let mut current = Cow::Borrowed(schema);
    // Bounded hop count: discriminator analysis is a best-effort optimization,
    // so give up on longer (or cyclic) $ref chains instead of tracking visited
    // locations. 8 hops covers realistic hand-written indirection.
    for _ in 0..8 {
        let Value::Object(obj) = current.as_ref() else {
            break;
        };
        let Some(reference) = obj.get("$ref").and_then(Value::as_str) else {
            break;
        };
        // Hopping discards `$ref` siblings; on drafts where siblings validate
        // alongside `$ref`, only a lone `$ref` can be followed.
        if ctx.draft.supports_adjacent_validation() && obj.len() > 1 {
            break;
        }
        let Ok(resolved) = resolve_ref(ctx, reference) else {
            break;
        };
        current = Cow::Owned(resolved.schema);
    }
    current
}

/// Resolve a reference using the Registry.
pub(crate) fn resolve_ref<E: ValueEmitter>(
    ctx: &mut CompileContext<'_, E>,
    reference: &str,
) -> Result<ResolvedRef, String> {
    let base_uri = ctx.current_base_uri.clone();

    let resolver = ctx.config.registry.resolver((*base_uri).clone());
    let resolved = resolver
        .lookup(reference)
        .map_err(|e| format!("Failed to resolve {reference}: {e}"))?;

    let resolved_base_uri = resolved.resolver().base_uri().clone();

    let (document, fragment) = if let Some(fragment) = reference.strip_prefix('#') {
        (base_uri, fragment)
    } else {
        let (name, fragment) = reference.rsplit_once('#').unwrap_or((reference, ""));
        let document = ctx
            .config
            .registry
            .resolve_uri(&base_uri.as_ref().borrow(), name)
            .map_err(|e| format!("Failed to resolve {reference}: {e}"))?;
        (document, fragment)
    };
    let (location_key, resource_start) = if fragment.starts_with('/') {
        let pointer = percent_encoding::percent_decode_str(fragment).decode_utf8_lossy();
        // The pointer counts from the named document, even when transit through an embedded
        // resource changes the base URI used for keyword locations and later references.
        let start = resource_start(ctx, &document, &resolved_base_uri, &pointer);
        (format!("{document}#{fragment}"), start)
    } else if fragment.is_empty() {
        (resolved_base_uri.to_string(), 0)
    } else {
        (format!("{resolved_base_uri}#{fragment}"), 0)
    };
    let (contents, _, _) = resolved.into_inner();

    Ok(ResolvedRef {
        schema: contents.clone(),
        location: location_key,
        resource_start,
        base_uri: resolved_base_uri,
    })
}

fn resource_start<E: ValueEmitter>(
    ctx: &CompileContext<'_, E>,
    document: &Uri<String>,
    resource: &Uri<String>,
    pointer: &str,
) -> usize {
    if document == resource {
        return 0;
    }
    let root = ctx.config.registry.resolver(document.clone()).lookup("");
    let site = ctx.config.registry.resolver(resource.clone()).lookup("");
    let (Ok(root), Ok(site)) = (root, site) else {
        return 0;
    };
    let mut current = root.contents();
    let mut offset = 0;
    for segment in pointer.split('/').skip(1) {
        offset += 1 + segment.len();
        let child = match current {
            Value::Array(array) => segment.parse::<usize>().ok().and_then(|idx| array.get(idx)),
            _ => current.get(referencing::unescape_segment(segment).as_ref()),
        };
        let Some(child) = child else { break };
        if std::ptr::eq(child, site.contents()) {
            return offset;
        }
        current = child;
    }
    0
}

/// The synthetic base supplies a resolver scope, not a reportable keyword URI.
pub(super) fn real_base(base: &Uri<String>) -> Option<&str> {
    (base.scheme().as_str() != "json-schema").then(|| base.as_str())
}
