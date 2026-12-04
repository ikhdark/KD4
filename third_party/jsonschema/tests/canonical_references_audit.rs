use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
};

use serde_json::{json, Map};

use crate::{
    canonical::{
        options, CanonicalKind, CanonicalSchema, CanonicalView, RawReason, Satisfiability,
    },
    validator_for,
};

#[test]
fn audit_reference_and_annotation_limits_are_bounded() {
    let aliases = |n: usize| {
        let mut definitions = Map::new();
        for i in 0..n {
            definitions.insert(i.to_string(), json!({"$ref": format!("#/$defs/{}", i + 1)}));
        }
        definitions.insert(n.to_string(), json!({"type": "integer", "minimum": 1}));
        json!({"$ref": "#/$defs/0", "$defs": definitions})
    };
    let short = aliases(12);
    let prepared = options().prepare(&short).unwrap();
    assert!(prepared.unsatisfiable().unwrap().is_empty());
    assert_eq!(
        prepared.canonicalize().unwrap().satisfiability(),
        Satisfiability::Yes
    );
    let long = aliases(56);
    let raw = options().canonicalize(&long).unwrap();
    assert_eq!(raw.kind(), CanonicalKind::Raw);
    assert_eq!(raw.to_json_schema(), long);

    for n in [65, 129] {
        let branches: Vec<_> = (0..n)
            .map(|i| json!({"properties": {format!("p{i}"): true}}))
            .collect();
        let schema = json!({"oneOf": branches, "unevaluatedProperties": false});
        let raw = options().canonicalize(&schema).unwrap();
        let CanonicalView::Raw(view) = raw.view() else {
            panic!("expected case-budget fallback");
        };
        assert_eq!(view.reason, RawReason::OutgrewCases);
        assert_eq!(raw.to_json_schema(), schema);
    }
}

#[test]
fn audit_referenced_hash_distinguishes_reachable_bodies() {
    let make = |minimum, unreachable| {
        options()
            .canonicalize(&json!({
                "$defs": {
                    "X": {"type": "integer", "minimum": minimum},
                    "Unused": {"const": unreachable}
                },
                "$ref": "#/$defs/X"
            }))
            .unwrap()
    };
    let fingerprint = |schema: &CanonicalSchema| {
        let mut h = DefaultHasher::new();
        schema.hash(&mut h);
        h.finish()
    };
    let hashes: HashSet<_> = (0..32).map(|n| fingerprint(&make(n, n))).collect();
    assert_eq!(hashes.len(), 32);
    let (same1, same2) = (make(20, 4), make(20, 7));
    assert_eq!(same1, same2);
    assert_eq!(fingerprint(&same1), fingerprint(&same2));
}

#[test]
fn audit_canonicalization_preserves_configured_legacy_keyword_behavior() {
    for (schema, witness) in [
        (
            json!({"$schema": "http://json-schema.org/draft-06/schema#",
                   "const": "!", "contentEncoding": "base64"}),
            json!("!"),
        ),
        (
            json!({"$schema": "https://json-schema.org/draft/2019-09/schema",
                   "contains": {"const": 1}, "unevaluatedItems": false}),
            json!([1]),
        ),
    ] {
        let result = options().canonicalize(&schema).unwrap().to_json_schema();
        let original = validator_for(&schema).unwrap().is_valid(&witness);
        assert_eq!(validator_for(&result).unwrap().is_valid(&witness), original);
    }
}

#[test]
fn audit_unique_external_holder_is_not_renamed() {
    let uri = "https://example.invalid/left";
    let target = "https://example.invalid/left#/$defs/K";
    let holder = "https://example.invalid/holder";
    let left = json!({"$id": uri, "$defs": {"K": {"const": 2}}, "$ref": holder});
    let right = json!({"$id": uri, "$defs": {"K": {"const": 1}}, "$ref": target});
    let external = json!({"$ref": target});
    let registry = crate::Registry::new()
        .add(
            holder,
            crate::Draft::Draft202012.create_resource_ref(&external),
        )
        .unwrap()
        // The prebuilt registry must be closed before canonicalization adds the live document.
        .add(uri, crate::Draft::Draft202012.create_resource_ref(&left))
        .unwrap()
        .prepare()
        .unwrap();
    let a = options()
        .with_registry(&registry)
        .offline()
        .canonicalize(&left)
        .unwrap();
    let b = options().offline().canonicalize(&right).unwrap();
    let union = a.union(&b).unwrap().to_json_schema();
    let validator = validator_for(&union).unwrap();
    assert!(validator.is_valid(&json!(1)));
    assert!(validator.is_valid(&json!(2)));
    assert!(!validator.is_valid(&json!(3)));
}

#[test]
fn audit_dynamic_diagnostic_omits_mixed_contexts() {
    let make = |refs| {
        json!({
            "$id": "https://example.invalid/doc",
            "$defs": {
                "Base": {
                    "$id": "base",
                    "$defs": {"I": {"$dynamicAnchor": "T", "type": "integer"}},
                    "properties": {
                        "next": {"allOf": [{"$dynamicRef": "#T"}, {"type": "integer"}]}
                    }
                },
                "Wrapper": {
                    "$id": "wrapper",
                    "$defs": {"S": {"$dynamicAnchor": "T", "type": "string"}},
                    "$ref": "base"
                }
            },
            "anyOf": refs
        })
    };
    let base = json!({"$ref": "base"});
    let wrapper = json!({"$ref": "wrapper"});
    let site = "/$defs/Base/properties/next";
    for refs in [vec![base.clone(), wrapper.clone()], vec![wrapper, base]] {
        let doc = make(refs);
        assert!(!options()
            .offline()
            .prepare(&doc)
            .unwrap()
            .unsatisfiable()
            .unwrap()
            .contains_key(site));
    }
}
