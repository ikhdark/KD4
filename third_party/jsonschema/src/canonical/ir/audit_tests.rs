//! Regressions for canonical numeric and array invariants and their runtime consumers.
use std::cell::Cell;

use referencing::Vocabulary;
use serde_json::{json, Number, Value};

use super::*;
use crate::canonical::{emit, options, DefinitionMap};

fn step(text: &str) -> BoundRational {
    BoundRational::new(&text.parse().unwrap()).unwrap()
}

#[test]
fn lcm_requires_exact_round_trip() {
    let left = step("9007199254740994");
    let right = step("9007199254740996");
    let lcm = left.checked_lcm(&right);
    let original = Divisors::one(left).intersect(Divisors::one(right));
    #[cfg(not(feature = "arbitrary-precision"))]
    {
        assert!(lcm.is_none(), "a rounded number cannot replace the LCM");
        let rounded: Number = "40564819207303367869492266795012".parse().unwrap();
        assert!(!original.divide(&rounded));
        assert!(!original.as_slice().iter().all(|step| step.divides(&rounded)));
    }
    #[cfg(feature = "arbitrary-precision")]
    {
        let exact: Number = "40564819207303367869492266795012".parse().unwrap();
        assert_eq!(lcm.unwrap().to_number(), exact);
        assert_eq!(original.as_slice(), &[step("40564819207303367869492266795012")]);
    }
    assert_eq!(step("6").checked_lcm(&step("10")), Some(step("30")));
}

fn window(minimum: Option<u64>, maximum: Option<u64>) -> LengthBounds {
    LengthBounds {
        minimum: minimum.map(BoundCardinality::from),
        maximum: maximum.map(BoundCardinality::from),
    }
}

fn items(ty: JsonType, minimum: u64) -> ArrayLeaf {
    ArrayLeaf {
        lengths: window(Some(minimum), None),
        items: Some(type_set_schema(JsonTypeSet::from(ty))),
        ..ArrayLeaf::default()
    }
}

fn short_windows() -> [ArrayLeaf; 2] {
    [
        ArrayLeaf {
            lengths: window(None, Some(1)),
            ..ArrayLeaf::default()
        },
        ArrayLeaf {
            lengths: window(Some(2), None),
            distinctness: Distinctness::AllDistinct,
            ..ArrayLeaf::default()
        },
    ]
}

fn repeated_without_minimum() -> ArrayLeaves {
    let mut leaves = ArrayLeaves::default();
    for leaf in short_windows() {
        leaves.insert(leaf);
    }
    leaves.insert(ArrayLeaf {
        distinctness: Distinctness::SomeRepeated,
        ..items(JsonType::Integer, 2)
    });
    let _ = leaves.as_slice();
    leaves.retain(|leaf| leaf.distinctness == Distinctness::SomeRepeated);
    assert_eq!(leaves.as_slice()[0].lengths.minimum, None);
    leaves
}

fn array_validator(leaves: &[ArrayLeaf]) -> crate::Validator {
    let branches: Vec<Value> = leaves
        .iter()
        .map(|leaf| {
            let root = Schema::new(SchemaKind::Array(NonEmpty::new(leaf.clone()).unwrap()));
            emit::to_json_schema(&root, Draft::Draft202012, &DefinitionMap::default())
        })
        .collect();
    crate::draft202012::new(&json!({"anyOf": branches})).unwrap()
}

#[test]
fn repeated_items_cannot_donate_empty_array() {
    let mut leaves = repeated_without_minimum();
    leaves.insert(items(JsonType::String, 1));
    let validator = array_validator(leaves.as_slice());
    for (instance, valid) in [
        (json!([]), false),
        (json!([1, 1]), true),
        (json!(["string"]), true),
        (json!([1, 2]), false),
    ] {
        assert_eq!(validator.is_valid(&instance), valid, "{instance}");
    }
}

#[test]
fn repeated_items_cannot_absorb_empty_array() {
    let mut leaves = repeated_without_minimum();
    leaves.insert(ArrayLeaf {
        lengths: window(None, Some(0)),
        ..ArrayLeaf::default()
    });
    let validator = array_validator(leaves.as_slice());
    for (instance, valid) in [
        (json!([]), true),
        (json!([1, 1]), true),
        (json!([1]), false),
        (json!(["string"]), false),
    ] {
        assert_eq!(validator.is_valid(&instance), valid, "{instance}");
    }
}

#[test]
fn array_reads_preserve_the_original_insert_batch() {
    let [bare, distinct] = short_windows();
    let input = [bare, distinct, items(JsonType::Integer, 2)];
    let expected: Vec<_> = {
        let mut leaves = ArrayLeaves::default();
        for leaf in &input {
            leaves.insert(leaf.clone());
        }
        leaves.into_iter().collect()
    };
    let original = array_validator(&input);
    let normalized = array_validator(&expected);
    for length in 0..4 {
        for mut index in 0_usize..3_usize.pow(length) {
            let values = [json!(0), json!(1), json!("text")];
            let mut array = Vec::new();
            for _ in 0..length {
                array.push(values[index % 3].clone());
                index /= 3;
            }
            let instance = Value::Array(array);
            assert_eq!(original.is_valid(&instance), normalized.is_valid(&instance));
        }
    }
    for order in [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]] {
        for reads in 0..4 {
            let mut leaves = ArrayLeaves::default();
            for (position, index) in order.into_iter().enumerate() {
                leaves.insert(input[index].clone());
                if reads & (1 << position) != 0 {
                    let _ = leaves.as_slice();
                    leaves.retain(|_| true);
                }
            }
            assert_eq!(leaves.as_slice(), expected, "order {order:?}, reads {reads}");
        }
    }
}

#[test]
fn nested_and_flat_array_unions_use_the_same_short_coverage() {
    let bare = json!({"type": "array", "maxItems": 1});
    let distinct = json!({"type": "array", "uniqueItems": true, "minItems": 2});
    let integers = json!({"type": "array", "items": {"type": "integer"}, "minItems": 2});
    let flat = json!({"anyOf": [bare, distinct, integers]});
    let nested = json!({"anyOf": [{"anyOf": [bare, distinct]}, integers]});
    let canonicalize = |schema| options().canonicalize(schema).unwrap().to_json_schema();
    assert_eq!(canonicalize(&flat), canonicalize(&nested));
}

#[test]
fn format_order_respects_variant_and_builtin_identity() {
    let forms = [
        StringFormat::from_name(Draft::Draft4, "hostname"),
        StringFormat::from_name(Draft::Draft202012, "hostname"),
        StringFormat::from_name(Draft::Draft4, "duration"),
        StringFormat::from_name(Draft::Draft202012, "duration"),
        StringFormat::from_name(Draft::Draft202012, "email"),
    ];
    for left in &forms {
        for right in &forms {
            assert_eq!(left.cmp(right).is_eq(), left == right);
        }
    }
    let ordered = AtLeastTwo::new(forms.iter().cloned().chain(forms.iter().cloned()).collect())
        .unwrap();
    assert_eq!(ordered.as_slice().len(), forms.len());
}

#[test]
fn inclusive_integer_span_uses_full_unsigned_range() {
    for (start, end, count) in [
        (0, i64::MAX, Some(1 << 63)),
        (i64::MIN, -1, Some(1 << 63)),
        (i64::MIN, i64::MAX - 1, Some(u64::MAX)),
        (i64::MIN, i64::MAX, None),
        (4, 6, Some(3)),
        (6, 4, None),
    ] {
        let start = BoundInteger::from_number(&Number::from(start)).unwrap();
        let end = BoundInteger::from_number(&Number::from(end)).unwrap();
        assert_eq!(start.span_to(&end), count);
    }
}

#[test]
fn empty_bare_type_set_folds_to_false() {
    assert_eq!(type_set_schema(JsonTypeSet::empty()), Schema::falsy());
    let incompatible = json!({"allOf": [{"type": "string"}, {"type": "number"}]});
    let canonical = options().canonicalize(&incompatible).unwrap();
    let boolean_false = options().canonicalize(&json!(false)).unwrap();
    assert_eq!(canonical, boolean_false);
    let emitted = crate::draft202012::new(&canonical.to_json_schema()).unwrap();
    for instance in [json!("text"), json!(1), json!(null)] {
        assert!(!emitted.is_valid(&instance));
    }
}

#[test]
fn format_assertion_resource_matches_the_runtime_vocabulary() {
    let resource: Value = serde_json::from_str(include_str!(
        "../../../metaschemas/draft2020-12/meta/format-assertion.json"
    ))
    .unwrap();
    let vocabulary = "https://json-schema.org/draft/2020-12/vocab/format-assertion";
    assert_eq!(resource["$vocabulary"][vocabulary], json!(true));
    assert_eq!(&resource, referencing::meta::DRAFT202012_FORMAT_ASSERTION.as_ref());
    // The component is not itself a complete custom dialect; add the required core vocabulary
    // in a disposable registry, without changing the built-in annotation dialect.
    let custom_uri = "https://example.test/audit-format-assertion";
    let mut custom = resource;
    custom["$id"] = json!(custom_uri);
    custom["$vocabulary"]["https://json-schema.org/draft/2020-12/vocab/core"] = json!(true);
    let registry = referencing::Registry::new()
        .add(custom_uri, Draft::Draft202012.create_resource(custom))
        .unwrap()
        .prepare()
        .unwrap();
    let document = json!({"$schema": custom_uri, "format": "email"});
    assert!(registry
        .find_vocabularies(Draft::Draft202012, &document)
        .contains(&Vocabulary::FormatAssertion));
    let asserted = crate::options().with_registry(&registry).build(&document).unwrap();
    assert!(asserted.is_valid(&json!("name@example.com")));
    assert!(!asserted.is_valid(&json!("not an email")));
    let standard = json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "format": "email"});
    assert!(!registry
        .find_vocabularies(Draft::Draft202012, &standard)
        .contains(&Vocabulary::FormatAssertion));
    assert!(crate::draft202012::new(&standard).unwrap().is_valid(&json!("not an email")));
}

#[test]
fn range_index_skips_disjoint_windows_and_stops_after_a_cover() {
    let key = |window: &(Option<i32>, Option<i32>)| Some(*window);
    let mut intervals: Vec<_> = (0..1_000)
        .map(|i| (Some(4 * i), Some(4 * i + 1)))
        .collect();
    let probes = Cell::new(0);
    drop_subsumed(&mut intervals, key, |_, _, _, _| {
        probes.set(probes.get() + 1);
        true
    });
    assert_eq!(intervals.len(), 1_000);
    assert_eq!(probes.get(), 0);
    intervals.insert(0, (None, None));
    drop_subsumed(&mut intervals, key, |_, _, _, _| {
        probes.set(probes.get() + 1);
        true
    });
    assert_eq!(intervals, [(None, None)]);
    assert_eq!(probes.get(), 1_000);
}

#[test]
fn range_index_matches_exhaustive_cover_checks() {
    type Window = (Option<u8>, Option<u8>);
    let ends = [None, Some(0), Some(2), Some(4)];
    let input: Vec<(Window, u8)> = ends
        .into_iter()
        .flat_map(|minimum| ends.into_iter().map(move |maximum| (minimum, maximum)))
        .filter(|(minimum, maximum)| minimum.zip(*maximum).is_none_or(|(lo, hi)| lo <= hi))
        .flat_map(|window| [0, 1, 2].into_iter().map(move |facet| (window, facet)))
        .collect();
    let covers = |((lo, hi), outer): &(Window, u8), ((min, max), inner): &(Window, u8)| {
        lo <= min && !end_cmp(hi, max).is_lt() && outer <= inner
    };
    let mut expected = vec![true; input.len()];
    for (inner, value) in input.iter().enumerate() {
        expected[inner] = !input
            .iter()
            .enumerate()
            .any(|(outer, candidate)| outer != inner && expected[outer] && covers(candidate, value));
    }
    let expected: Vec<_> = input
        .iter()
        .copied()
        .zip(expected)
        .filter_map(|(leaf, keep)| keep.then_some(leaf))
        .collect();
    let mut actual = input;
    drop_subsumed(&mut actual, |leaf| Some(leaf.0), |_, outer, _, inner| covers(outer, inner));
    assert_eq!(actual, expected);
}

#[test]
fn subsumption_only_drops_matching_contains_demands() {
    let facet = |value| ContainsFacet {
        schema: Schema::new(SchemaKind::Const(CanonicalJson::from_value(&json!(value)))),
        minimum: None,
        maximum: None,
    };
    // Reversed insertion also ensures that a leaf cannot bypass the sort boundary.
    let shared: Vec<_> = (0..127).rev().map(facet).collect();
    let mut stricter = shared.clone();
    stricter.push(facet(128));
    let mut different = shared.clone();
    different.push(facet(129));
    let mut pool = ArrayLeaves::default();
    for (lengths, contains) in [
        (window(Some(130), Some(131)), shared),
        (window(Some(130), Some(130)), stricter.clone()),
        (window(Some(140), Some(141)), different),
    ] {
        pool.insert(ArrayLeaf {
            lengths,
            contains,
            ..ArrayLeaf::default()
        });
    }
    let canonical = pool.as_slice();
    assert_eq!(canonical.len(), 2);
    assert!(canonical.iter().all(|leaf| leaf.contains.is_sorted()));
    assert!(canonical.iter().any(|leaf| leaf.contains.len() == 127));
    assert!(canonical.iter().any(|leaf| leaf.lengths.contains(&140.into())));
}

#[test]
fn divisor_intersections_keep_their_original_members() {
    let mut sequential = Divisors::default();
    let mut grouped = Divisors::default();
    for text in ["6", "10", "15", "2"] {
        let divisor = Divisors::one(step(text));
        sequential = sequential.intersect(divisor.clone());
        let _ = sequential.as_slice();
        grouped = divisor.intersect(grouped);
    }
    assert_eq!(sequential, grouped);
    assert_eq!(sequential.as_slice(), &[step("30")]);
    for value in 0_u64..=100 {
        assert_eq!(sequential.divide(&Number::from(value)), value % 30 == 0);
    }

    #[cfg(not(feature = "arbitrary-precision"))]
    {
        let mut many = Divisors::default();
        for offset in 0..100 {
            let odd = step(&(9_007_199_254_740_993_u64 + 2 * offset).to_string());
            assert!(odd.exact_value().is_none());
            many = many.intersect(Divisors::one(odd));
        }
        assert_eq!(many.as_slice().len(), 100);
    }
}

#[test]
fn cardinality_conversion_does_not_limit_the_bound_itself() {
    let fits = |text: &str| BoundCardinality::from_number(&text.parse().unwrap());
    assert_eq!(fits("0").unwrap().to_usize(), Some(0));
    assert_eq!(fits(&usize::MAX.to_string()).unwrap().to_usize(), Some(usize::MAX));
    let above = (usize::MAX as u128 + 1).to_string();
    assert_eq!(fits(&above).and_then(|bound| bound.to_usize()), None);
    #[cfg(feature = "arbitrary-precision")]
    assert_eq!(fits(&"9".repeat(1_000)).unwrap().to_usize(), None);
}
