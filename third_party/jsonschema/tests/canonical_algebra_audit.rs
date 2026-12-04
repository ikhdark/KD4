//! Regression checks for finite-value proofs and exact bounded algebra rewrites.
use serde_json::{json, Value};

use super::{
    has_duplicate_elements, union, CanonicalJson, CanonicalizationContext, Schema, SchemaKind,
    StringLeaf, StringLeaves,
};
use crate::{canonical, Draft};

fn canonicalize(schema: &Value, draft: Draft) -> canonical::CanonicalSchema {
    let canonical = canonical::options()
        .with_draft(draft)
        .canonicalize(schema)
        .unwrap();
    assert!(
        !matches!(canonical.schema_kind(), SchemaKind::Raw(_)),
        "{schema}"
    );
    canonical
}

fn validates(schema: &Value, draft: Draft, instance: &Value) -> bool {
    crate::options()
        .with_draft(draft)
        .build(schema)
        .unwrap()
        .is_valid(instance)
}

fn assert_equivalent(source: &Value, emitted: &Value, draft: Draft, cases: &[(Value, bool)]) {
    for (value, expected) in cases {
        assert_eq!(
            validates(source, draft, value),
            *expected,
            "source on {value}"
        );
        assert_eq!(
            validates(emitted, draft, value),
            *expected,
            "{emitted} on {value}"
        );
    }
}

fn wide_symbolic_predicate() -> Value {
    let branches: Vec<_> = (0..5)
        .map(|i| json!({"type": "object", "required": [format!("a{i}"), format!("b{i}")]}))
        .collect();
    json!({"not": {"anyOf": branches}})
}

#[test]
fn symbolic_contains_retains_the_finite_array_and_exact_intersection() {
    let draft = Draft::Draft202012;
    let constraint = json!({"contains": wide_symbolic_predicate()});
    let pin = json!({"const": ["x"]});
    let source = json!({"allOf": [pin.clone(), constraint.clone()]});
    let cases = [
        (json!(["x"]), true),
        (json!(["y"]), false),
        (json!([]), false),
    ];
    let direct = canonicalize(&source, draft);
    assert_equivalent(&source, &direct.to_json_schema(), draft, &cases);

    let result = canonicalize(&pin, draft)
        .intersect(&canonicalize(&constraint, draft))
        .unwrap();
    assert_equivalent(&source, &result.to_json_schema(), draft, &cases);
}

#[test]
fn zero_max_contains_retains_its_symbolic_check_and_unabsorbed_array_pin() {
    let draft = Draft::Draft202012;
    let no_match = json!({
        "type": "array",
        "contains": wide_symbolic_predicate(),
        "minContains": 0,
        "maxContains": 0
    });
    let pin = json!({"const": ["x"]});
    let witness = json!({"a0": true, "b0": true});

    for (source, cases) in [
        (
            json!({"allOf": [no_match.clone(), pin.clone()]}),
            vec![(json!(["x"]), false), (json!([witness.clone()]), false)],
        ),
        (
            json!({"anyOf": [no_match, pin]}),
            vec![
                (json!(["x"]), true),
                (json!(["y"]), false),
                (json!([witness]), true),
            ],
        ),
    ] {
        let emitted = canonicalize(&source, draft).to_json_schema();
        assert_equivalent(&source, &emitted, draft, &cases);
    }
}

#[test]
fn nested_symbolic_contains_keeps_the_exact_finite_object() {
    let draft = Draft::Draft202012;
    let member = json!({"payload": ["x"]});
    let source = json!({
        "const": member.clone(),
        "properties": {"payload": {"contains": wide_symbolic_predicate()}}
    });
    assert_equivalent(
        &source,
        &canonicalize(&source, draft).to_json_schema(),
        draft,
        &[
            (member, true),
            (json!({"payload": ["y"]}), false),
            (json!({}), false),
        ],
    );
}

#[test]
fn draft4_object_violations_distinguish_partial_numeric_classes() {
    let draft = Draft::Draft4;
    for violation in [
        json!({"additionalProperties": {"type": "integer"}}),
        json!({"patternProperties": {"^a": {"type": "integer"}}}),
    ] {
        let negated = json!({"type": "object", "not": violation});
        let enumeration = json!({"enum": [{"a": 1}]});
        for (source, cases) in [
            (
                json!({"anyOf": [enumeration.clone(), negated.clone()]}),
                [
                    (json!({"a": 1}), true),
                    (json!({"a": 1.0}), true),
                    (json!({"a": 2}), false),
                ],
            ),
            (
                json!({"allOf": [enumeration, negated]}),
                [
                    (json!({"a": 1}), false),
                    (json!({"a": 1.0}), true),
                    (json!({"a": 2}), false),
                ],
            ),
        ] {
            let emitted = canonicalize(&source, draft).to_json_schema();
            assert_equivalent(&source, &emitted, draft, &cases);
        }
    }
}

#[test]
fn finite_array_duplicate_check_retains_deep_numeric_equality() {
    let duplicate = CanonicalJson::from_value(&json!([{"a": [0, 1]}, {"a": [-0.0, 1.0]}]));
    let different = CanonicalJson::from_value(&json!([{"a": [0, 1]}, {"a": [0, 2]}]));
    assert!(has_duplicate_elements(
        duplicate.as_value().as_array().unwrap()
    ));
    assert!(!has_duplicate_elements(
        different.as_value().as_array().unwrap()
    ));

    let draft = Draft::Draft202012;
    for member in [
        json!([{"a": [0, 1]}, {"a": [-0.0, 1.0]}]),
        json!([{"a": [0, 1]}, {"a": [0, 2]}]),
    ] {
        let source = json!({"const": member.clone(), "uniqueItems": true});
        let expected = validates(&source, draft, &member);
        let emitted = canonicalize(&source, draft).to_json_schema();
        assert_equivalent(&source, &emitted, draft, &[(member, expected)]);
    }
}

#[test]
fn named_and_pattern_maps_preserve_both_demands_when_merged() {
    let draft = Draft::Draft202012;
    let source = json!({
        "type": "object",
        "propertyNames": {"enum": ["ab", "ac", "z"]},
        "allOf": [
            {"properties": {"ab": {"minLength": 2}}, "patternProperties": {"^a": {"type": "string"}}},
            {"patternProperties": {"^a": {"maxLength": 4}, "^z": {"type": "integer"}}}
        ]
    });
    let emitted = canonicalize(&source, draft).to_json_schema();
    assert_equivalent(
        &source,
        &emitted,
        draft,
        &[
            (json!({"ab": "xy", "ac": "y", "z": 1}), true),
            (json!({"ab": "x"}), false),
            (json!({"ac": "abcde"}), false),
            (json!({"ac": 1}), false),
            (json!({"z": "y"}), false),
            (json!({"unknown": "y"}), false),
        ],
    );
}

#[test]
fn required_and_property_differences_on_one_key_are_seen_once() {
    let draft = Draft::Draft202012;
    let source = json!({
        "anyOf": [
            {"type": "object", "required": ["a", "shared"], "properties": {"a": {"type": "string"}}},
            {"type": "object", "required": ["shared"], "properties": {"a": {"type": "number"}}}
        ]
    });
    let emitted = canonicalize(&source, draft).to_json_schema();
    assert_equivalent(
        &source,
        &emitted,
        draft,
        &[
            (json!({"shared": true}), true),
            (json!({"shared": true, "a": 1}), true),
            (json!({"shared": true, "a": "x"}), true),
            (json!({"a": "x"}), false),
            (json!({"shared": true, "a": false}), false),
        ],
    );
}

#[test]
fn large_string_alternative_set_retains_its_facet_groups_in_sorted_order() {
    let mut leaves = StringLeaves::default();
    for i in (0..257).rev() {
        leaves.insert(StringLeaf {
            patterns: vec![format!("^example{i:03}").into()],
            ..StringLeaf::default()
        });
    }
    let leaves = leaves.as_slice();
    assert_eq!(leaves.len(), 257);
    assert_eq!(leaves[0].patterns[0].as_ref(), "^example000");
    assert_eq!(leaves[256].patterns[0].as_ref(), "^example256");
}

#[test]
fn same_custom_format_name_does_not_prove_containment() {
    let outer = json!({"type": "string", "format": "audit-custom"});
    let inner = json!({"anyOf": [outer.clone(), {"const": "x"}]});
    let custom = || {
        crate::options()
            .with_draft(Draft::Draft202012)
            .should_validate_formats(true)
            .with_format("audit-custom", |text| text == "ok")
    };
    let canonical = |input: &Value| {
        canonical::options()
            .with_draft(Draft::Draft202012)
            .should_validate_formats(true)
            .canonicalize(input)
            .unwrap()
    };
    let outer = canonical(&outer);
    let inner = canonical(&inner);
    assert!(!custom()
        .build(&outer.to_json_schema())
        .unwrap()
        .is_valid(&json!("x")));
    assert!(custom()
        .build(&inner.to_json_schema())
        .unwrap()
        .is_valid(&json!("x")));
    assert_eq!(
        outer.covers(&inner).unwrap(),
        canonical::Containment::Unknown
    );
    assert_eq!(outer.covers(&outer).unwrap(), canonical::Containment::Yes);
}

#[test]
fn progression_snapping_retains_integer_intersection_at_signed_bound() {
    let draft = Draft::Draft202012;
    let endpoint = 1_u64 << 63;
    let source = json!({
        "allOf": [
            {"type": "number", "minimum": endpoint - 1024, "multipleOf": 2048},
            {"type": "integer"}
        ]
    });
    let emitted = canonicalize(&source, draft).to_json_schema();
    assert_equivalent(
        &source,
        &emitted,
        draft,
        &[
            (json!(endpoint - 2048), false),
            (json!(endpoint), true),
            (json!(endpoint + 2048), true),
        ],
    );
}

#[test]
fn symbolic_reference_choice_makes_a_sound_contains_count() {
    let draft = Draft::Draft202012;
    let source = json!({
        "$defs": {
            "short": {"type": "string", "pattern": "^x"},
            "long": {"type": "string", "pattern": "^xy"}
        },
        "enum": [["x"], ["xy"]],
        "contains": {"oneOf": [{"$ref": "#/$defs/short"}, {"$ref": "#/$defs/long"}]}
    });
    let emitted = canonicalize(&source, draft).to_json_schema();
    assert_equivalent(
        &source,
        &emitted,
        draft,
        &[
            (json!(["x"]), true),
            (json!(["xy"]), false),
            (json!(["z"]), false),
        ],
    );
}

#[test]
fn uniting_symbolic_references_sorts_and_deduplicates_without_resolving_them() {
    let context = CanonicalizationContext::new(
        Draft::Draft202012,
        crate::options::PatternEngineOptions::default(),
        false,
    );
    let branch = |key: &str| Schema::new(SchemaKind::Reference(key.into()));
    let first = branch("#/$defs/a");
    let second = branch("#/$defs/b");
    let schema = union(
        vec![second.clone(), first.clone(), second.clone()],
        &context,
    );
    let SchemaKind::AnyOf(ordered) = schema.kind() else {
        panic!("different references must retain their symbolic union");
    };
    assert_eq!(ordered.as_slice(), &[first, second]);
}
