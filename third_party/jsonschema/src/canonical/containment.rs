//! Containment queries over canonical IR nodes.
use crate::canonical::{
    algebra,
    context::CanonicalizationContext,
    ir::{Schema, SchemaKind, Verdict},
};

/// Whether `outer` admits every value `inner` admits.
///
/// Intersecting the two and getting `inner` back proves it. Anything else is `Unknown`, since two
/// schemas can accept the same values in different forms.
pub(crate) fn covers(outer: &Schema, inner: &Schema, ctx: &CanonicalizationContext) -> Verdict {
    if outer == inner || matches!(outer.kind(), SchemaKind::True) || matches!(inner.kind(), SchemaKind::False) {
        return Verdict::Admits;
    }
    // A custom predicate can occur in different branches, polarities or locations, even
    // when both operands mention its name. The default checker cannot prove this relation.
    if algebra::has_uncheckable_string_facet(outer, ctx)
        || algebra::has_uncheckable_string_facet(inner, ctx)
    {
        return Verdict::Unknown;
    }
    let (intersection, inexact) =
        ctx.probe(|| algebra::intersect(outer.clone(), inner.clone(), ctx));
    // An intersection this call could only approximate may be wider than the real one, which would
    // make the equality below prove nothing.
    if inexact {
        return Verdict::Unknown;
    }
    // Both sides are compared through what their pointers name, or a pointer would never be found
    // to cover what it names - itself included.
    let intersection = algebra::resolved(intersection, ctx);
    let inner = algebra::resolved(inner.clone(), ctx);
    if intersection == inner {
        Verdict::Admits
    } else {
        Verdict::Unknown
    }
}
