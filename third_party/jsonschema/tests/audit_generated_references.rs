#![cfg(feature = "macros")]

use jsonschema::{ValidationError, Validator};
use serde_json::{json, Value};

const LOCAL: &str = r##"{"$id":"https://example.test/root","properties":{"value":{"$ref":"#/$defs/limit"}},"$defs":{"limit":{"minLength":2}}}"##;

#[jsonschema::validator(
    schema = r##"{"$id":"https://example.test/root","properties":{"value":{"$ref":"#/$defs/limit"}},"$defs":{"limit":{"minLength":2}}}"##
)]
struct Local;

const EXTERNAL: &str =
    r#"{"$id":"https://example.test/root","properties":{"value":{"$ref":"limits"}}}"#;
const LIMITS: &str = r#"{"$id":"https://example.test/limits","minLength":2}"#;

#[jsonschema::validator(
    schema = r#"{"$id":"https://example.test/root","properties":{"value":{"$ref":"limits"}}}"#,
    resources = {"https://example.test/limits" => {schema = r#"{"$id":"https://example.test/limits","minLength":2}"#}}
)]
struct External;

const SHARED: &str = r##"{
    "properties": {
        "left/~": {"$ref": "#/$defs/shared"},
        "right": {"$ref": "#/$defs/shared"}
    },
    "$defs": {
        "shared": {"$ref": "#/$defs/leaf"},
        "leaf": {"minLength": 2}
    }
}"##;

#[jsonschema::validator(schema = r##"{
    "properties": {
        "left/~": {"$ref": "#/$defs/shared"},
        "right": {"$ref": "#/$defs/shared"}
    },
    "$defs": {
        "shared": {"$ref": "#/$defs/leaf"},
        "leaf": {"minLength": 2}
    }
}"##)]
struct Shared;

const EMBEDDED: &str = r##"{
    "$id":"https://example.test/root",
    "$ref":"limits#/$defs/inner"
}"##;
const EMBEDDED_LIMITS: &str = r#"{
    "$id":"https://example.test/limits",
    "$defs":{"inner": {"$id":"https://example.test/inner","minLength": 2}}
}"#;

#[jsonschema::validator(
    schema = r##"{"$id":"https://example.test/root","$ref":"limits#/$defs/inner"}"##,
    resources = {"https://example.test/limits" => {schema = r#"{
        "$id":"https://example.test/limits",
        "$defs":{"inner": {"$id":"https://example.test/inner","minLength": 2}}
    }"#}}
)]
struct Embedded;

const DYNAMIC: &str = r##"{
    "$id":"https://example.test/dynamic",
    "$dynamicRef":"#limit",
    "$defs":{"limit":{"$dynamicAnchor":"limit","minLength":2}}
}"##;

#[jsonschema::validator(schema = r##"{
    "$id":"https://example.test/dynamic",
    "$dynamicRef":"#limit",
    "$defs":{"limit":{"$dynamicAnchor":"limit","minLength":2}}
}"##)]
struct Dynamic;

const RECURSIVE: &str = r##"{
    "$schema":"https://json-schema.org/draft/2019-09/schema",
    "$id":"https://example.test/recursive",
    "$recursiveAnchor":true,
    "properties":{
        "name":{"minLength":2},
        "child":{"$recursiveRef":"#"}
    }
}"##;

#[jsonschema::validator(schema = r##"{
    "$schema":"https://json-schema.org/draft/2019-09/schema",
    "$id":"https://example.test/recursive",
    "$recursiveAnchor":true,
    "properties":{
        "name":{"minLength":2},
        "child":{"$recursiveRef":"#"}
    }
}"##)]
struct Recursive;

type Locations = (String, String, String, Option<String>);

fn locations(error: &ValidationError<'_>) -> Locations {
    (
        error.instance_path().to_string(),
        error.schema_path().to_string(),
        error.evaluation_path().to_string(),
        error.absolute_keyword_location().map(ToString::to_string),
    )
}

fn json_value(source: &str) -> Value {
    serde_json::from_str(source).unwrap()
}

fn with_limits(schema: &str, limits: &str) -> Validator {
    let limits = json_value(limits);
    let registry = jsonschema::Registry::new()
        .add("https://example.test/limits", &limits)
        .unwrap()
        .prepare()
        .unwrap();
    jsonschema::options()
        .with_registry(&registry)
        .build(&json_value(schema))
        .unwrap()
}

fn expected(instance: &str, schema: &str, evaluation: &str, uri: Option<&str>) -> Locations {
    (
        instance.to_owned(),
        schema.to_owned(),
        evaluation.to_owned(),
        uri.map(str::to_owned),
    )
}

macro_rules! assert_diagnostics {
    ($generated:ident, $runtime:expr, $valid:expr, $invalid:expr, $locations:expr) => {{
        let runtime = $runtime;
        let valid = $valid;
        let invalid = $invalid;
        let expected: Vec<Locations> = $locations;
        for instance in [&valid, &invalid] {
            assert_eq!($generated::is_valid(instance), runtime.is_valid(instance));
        }
        assert!($generated::is_valid(&valid));
        assert!(!$generated::is_valid(&invalid));
        assert!($generated::validate(&valid).is_ok());
        assert_eq!($generated::iter_errors(&valid).count(), 0);

        let generated_first = locations(&$generated::validate(&invalid).unwrap_err());
        let runtime_first = locations(&runtime.validate(&invalid).unwrap_err());
        assert_eq!(generated_first, runtime_first);
        assert!(expected.contains(&generated_first));

        let mut generated_all: Vec<_> = $generated::iter_errors(&invalid)
            .map(|e| locations(&e))
            .collect();
        let mut runtime_all: Vec<_> = runtime
            .iter_errors(&invalid)
            .map(|e| locations(&e))
            .collect();
        generated_all.sort();
        runtime_all.sort();
        assert_eq!(generated_all, runtime_all);
        assert_eq!(generated_all, expected);
        println!("{}: {generated_all:?}", stringify!($generated));
    }};
}

#[test]
fn reports_local_reference_locations() {
    assert_diagnostics!(
        Local,
        jsonschema::validator_for(&json_value(LOCAL)).unwrap(),
        json!({"value":"abc"}),
        json!({"value":"a"}),
        vec![expected(
            "/value",
            "/$defs/limit/minLength",
            "/properties/value/$ref/minLength",
            Some("https://example.test/root#/$defs/limit/minLength"),
        )]
    );
}

#[test]
fn reports_registered_resource_locations() {
    assert_diagnostics!(
        External,
        with_limits(EXTERNAL, LIMITS),
        json!({"value":"abc"}),
        json!({"value":"a"}),
        vec![expected(
            "/value",
            "/minLength",
            "/properties/value/$ref/minLength",
            Some("https://example.test/limits#/minLength"),
        )]
    );
}

#[test]
fn shared_target_reports_the_distinct_paths_taken_to_it() {
    assert_diagnostics!(
        Shared,
        jsonschema::validator_for(&json_value(SHARED)).unwrap(),
        json!({"left/~":"abc","right":"abc"}),
        json!({"left/~":"a","right":"a"}),
        vec![
            expected(
                "/left~1~0",
                "/$defs/leaf/minLength",
                "/properties/left~1~0/$ref/$ref/minLength",
                None,
            ),
            expected(
                "/right",
                "/$defs/leaf/minLength",
                "/properties/right/$ref/$ref/minLength",
                None,
            ),
        ]
    );
}

#[test]
fn reports_keyword_uri_relative_to_the_embedded_resource() {
    assert_diagnostics!(
        Embedded,
        with_limits(EMBEDDED, EMBEDDED_LIMITS),
        json!("abc"),
        json!("a"),
        vec![expected(
            "",
            "/$defs/inner/minLength",
            "/$ref/minLength",
            Some("https://example.test/inner#/minLength"),
        )]
    );
}

#[test]
fn reports_named_dynamic_reference_locations() {
    assert_diagnostics!(
        Dynamic,
        jsonschema::validator_for(&json_value(DYNAMIC)).unwrap(),
        json!("abc"),
        json!("a"),
        vec![expected(
            "",
            "/$defs/limit/minLength",
            "/$dynamicRef/minLength",
            Some("https://example.test/dynamic#/$defs/limit/minLength"),
        )]
    );
}

#[test]
fn reports_recursive_reference_locations() {
    assert_diagnostics!(
        Recursive,
        jsonschema::validator_for(&json_value(RECURSIVE)).unwrap(),
        json!({"child":{"name":"abc"}}),
        json!({"child":{"name":"a"}}),
        vec![expected(
            "/child/name",
            "/properties/name/minLength",
            "/properties/child/$recursiveRef/properties/name/minLength",
            Some("https://example.test/recursive#/properties/name/minLength"),
        )]
    );
}
