use serde_json::{json, Value};

use crate::{canonical::CanonicalKind, canonicalize, validator_for};

fn check(before: &Value, after: &Value, cases: &[(Value, bool)]) {
    for schema in [before, after] {
        let validator = validator_for(schema).unwrap();
        for (instance, expected) in cases {
            assert_eq!(
                validator.is_valid(instance),
                *expected,
                "{schema} on {instance}"
            );
        }
    }
}

#[test]
fn nested_if_and_alternative_annotations_survive_canonicalization() {
    for condition in [
        json!({"if": true, "then": {"properties": {"a": true}}}),
        json!({"anyOf": [{"properties": {"a": true}}, {"properties": {"b": true}}]}),
    ] {
        let original = json!({"if": condition, "unevaluatedProperties": false});
        let canonical = canonicalize(&original).unwrap();
        assert_ne!(canonical.kind(), CanonicalKind::Raw);
        check(
            &original,
            &canonical.to_json_schema(),
            &[(json!({"a": 1}), true), (json!({"extra": 1}), false)],
        );
    }

    let original = json!({
        "if": {"if": true, "then": {"prefixItems": [{"type": "string"}]}},
        "unevaluatedItems": false
    });
    let canonical = canonicalize(&original).unwrap();
    assert_ne!(canonical.kind(), CanonicalKind::Raw);
    check(
        &original,
        &canonical.to_json_schema(),
        &[
            (json!(["ok"]), true),
            (json!(["ok", "extra"]), false),
            (json!([1]), false),
        ],
    );
}

#[test]
fn mentioning_the_same_custom_format_does_not_prove_containment() {
    use crate::canonical::{self, Containment};

    let outer = json!({"type": "string", "format": "custom-f"});
    let inner = json!({"anyOf": [outer.clone(), {"const": "x"}]});
    let validator = |schema: &Value| {
        crate::options()
            .should_validate_formats(true)
            .with_format("custom-f", |value| value != "x")
            .build(schema)
            .unwrap()
    };
    assert!(!validator(&outer).is_valid(&json!("x")));
    assert!(validator(&inner).is_valid(&json!("x")));
    let options = || canonical::options().should_validate_formats(true);
    let outer = options().canonicalize(&outer).unwrap();
    let inner = options().canonicalize(&inner).unwrap();
    assert_eq!(outer.covers(&inner).unwrap(), Containment::Unknown);
    assert_eq!(outer.covers(&outer).unwrap(), Containment::Yes);
    let universal = options().canonicalize(&json!(true)).unwrap();
    assert_eq!(universal.covers(&inner).unwrap(), Containment::Yes);
}

#[test]
fn draft4_object_violation_cannot_absorb_half_of_an_enum_equality_class() {
    for excluded in [
        json!({"additionalProperties": {"type": "integer"}}),
        json!({"patternProperties": {"^a": {"type": "integer"}}}),
    ] {
        let original = json!({
            "$schema": "http://json-schema.org/draft-04/schema#",
            "anyOf": [
                {"enum": [{"a": 1}]},
                {"type": "object", "not": excluded}
            ]
        });
        let canonical = canonicalize(&original).unwrap();
        assert_ne!(canonical.kind(), CanonicalKind::Raw);
        check(
            &original,
            &canonical.to_json_schema(),
            &[(json!({"a": 1}), true), (json!({"a": 1.0}), true), (json!({}), false)],
        );
    }
}

#[test]
fn canonicalization_keeps_the_validators_legacy_draft_contracts() {
    for draft in [
        "https://json-schema.org/draft/2019-09/schema",
        "https://json-schema.org/draft/2020-12/schema",
    ] {
        let original = json!({
            "$schema": draft,
            "contains": {"const": 1},
            "unevaluatedItems": false,
        });
        let canonical = canonicalize(&original).unwrap();
        check(
            &original,
            &canonical.to_json_schema(),
            &[(json!([1]), true), (json!([1, 2]), false), (json!([]), false)],
        );
    }
    let original = json!({
        "$schema": "http://json-schema.org/draft-06/schema#",
        "enum": ["!", "eg=="],
        "contentEncoding": "base64",
    });
    let canonical = canonicalize(&original).unwrap();
    check(
        &original,
        &canonical.to_json_schema(),
        &[(json!("!"), false), (json!("eg=="), true)],
    );
}
