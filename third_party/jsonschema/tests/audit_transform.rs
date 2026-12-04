use crate::{bundle, dereference, options, validator_for, Draft, Retrieve, Uri};
use serde_json::{json, Value};
use std::{collections::HashMap, error::Error};

const ROOT: &str = "https://test.invalid/root";
const REMOTE: &str = "https://test.invalid/remote";

#[derive(Clone, Default)]
struct Documents(HashMap<&'static str, Value>);

impl Retrieve for Documents {
    fn retrieve(&self, uri: &Uri<String>) -> Result<Value, Box<dyn Error + Send + Sync>> {
        self.0
            .get(uri.as_str())
            .cloned()
            .ok_or_else(|| format!("offline fixture has no resource at {uri}").into())
    }
}

fn verify(before: &Value, documents: Documents, after: &Value, cases: &[(Value, bool)]) {
    let original = options().with_retriever(documents).build(before).unwrap();
    let transformed = options()
        .with_retriever(Documents::default())
        .build(after)
        .unwrap();
    for (instance, expected) in cases {
        assert_eq!(
            original.is_valid(instance),
            *expected,
            "original {instance}"
        );
        assert_eq!(
            transformed.is_valid(instance),
            *expected,
            "transformed {instance}"
        );
    }
}

#[test]
fn literal_values_and_schema_container_keys_are_not_schemas() {
    let literal = json!({"$ref": "https://unavailable.invalid/schema", "$id": "literal"});
    let root = json!({
        "const": literal,
        "enum": [literal],
        "default": literal,
        "examples": [literal],
        "properties": {
            "$ref": {"$ref": "#/$defs/value"},
            "$id": {"const": "literal"}
        },
        "$defs": {"value": {"type": "string"}}
    });
    let transformed = dereference(&root).unwrap();
    for key in ["const", "enum", "default", "examples"] {
        assert_eq!(transformed[key], root[key]);
    }
    assert_eq!(transformed["properties"]["$ref"], json!({"type": "string"}));
    assert_eq!(bundle(&root).unwrap(), root);
    verify(
        &root,
        Documents::default(),
        &transformed,
        &[
            (literal, true),
            (json!({"$ref": 0, "$id": "literal"}), false),
        ],
    );
}

#[test]
fn modern_duplicate_boolean_sibling_and_scope_constraints() {
    let cases = [
        (
            json!({"type":"integer"}),
            json!({"type":"string"}),
            json!(1),
            false,
        ),
        (
            json!({"type":"integer"}),
            json!({"type":"number", "minimum":0}),
            json!(1),
            true,
        ),
        (
            json!(true),
            json!({"type":"integer", "description":"kept"}),
            json!("x"),
            false,
        ),
        (
            json!(false),
            json!({"type":"integer", "description":"kept"}),
            json!(1),
            false,
        ),
        (
            json!({"additionalProperties":false}),
            json!({"properties":{"x":true}}),
            json!({"x":1}),
            false,
        ),
        (
            json!({"if":{"type":"integer"}}),
            json!({"then":false}),
            json!(1),
            true,
        ),
        (
            json!({"items":false}),
            json!({"prefixItems":[true]}),
            json!([1]),
            false,
        ),
        (
            json!({"properties":{"x":true}}),
            json!({"unevaluatedProperties":false}),
            json!({"x":1}),
            true,
        ),
    ];
    for (target, siblings, instance, expected) in cases {
        let mut root = siblings.clone();
        root["$defs"] = json!({"target":target});
        root["$ref"] = json!("#/$defs/target");
        let transformed = dereference(&root).unwrap();
        assert!(transformed.get("$ref").is_none(), "{transformed}");
        assert_eq!(transformed.get("description"), siblings.get("description"));
        verify(
            &root,
            Documents::default(),
            &transformed,
            &[(instance, expected)],
        );
    }
}

#[test]
fn all_classic_drafts_leave_ignored_assertions_inactive() {
    for draft in [Draft::Draft4, Draft::Draft6, Draft::Draft7] {
        let root =
            json!({"definitions":{"T":{"type":"integer"}},"$ref":"#/definitions/T","minimum":10});
        let options = options().with_draft(draft);
        let transformed = options.dereference(&root).unwrap();
        assert!(transformed.get("$ref").is_none());
        assert!(options.build(&root).unwrap().is_valid(&json!(1)));
        let compiled = options.build(&transformed).unwrap();
        assert!(compiled.is_valid(&json!(1)), "{draft:?}: {transformed}");
        assert!(!compiled.is_valid(&json!("x")));
    }
}

#[test]
fn recursive_external_fragment_is_kept_at_its_document_uri() {
    let uri = format!("{REMOTE}#/$defs/Tree");
    let remote = json!({
        "$defs": {"Tree":{"type":"object", "properties":{"next":{"$ref":"#/$defs/Tree"}}}}
    });
    let documents = Documents(HashMap::from([(REMOTE, remote)]));
    for root in [
        json!({"properties":{"tree":{"$ref":uri}}}),
        json!({"$defs":{"Tree":false},"properties":{"tree":{"$ref":uri}}}),
    ] {
        let transformed = options()
            .with_retriever(documents.clone())
            .dereference(&root)
            .unwrap();
        assert!(transformed["properties"]["tree"].get("$ref").is_none());
        verify(
            &root,
            documents.clone(),
            &transformed,
            &[
                (json!({"tree":{"next":{"next":{}}}}), true),
                (json!({"tree":{"next":{"next":1}}}), false),
            ],
        );
    }
}

#[test]
fn relative_id_is_entered_once_and_cycle_identity_is_the_target() {
    let root = json!({
        "$id": ROOT, "$ref":"#/$defs/X",
        "$defs":{"X":{"$id":"child/", "$ref":"#/$defs/X", "$defs":{"X":{"type":"string"}}}}
    });
    // Both written pointer fragments are /$defs/X and both lookups end
    // at /child/. Their actual targets are different.
    let transformed = dereference(&root).unwrap();
    assert_eq!(
        transformed["allOf"][0]["allOf"][0],
        json!({"type":"string"})
    );
    verify(
        &root,
        Documents::default(),
        &transformed,
        &[(json!("x"), true), (json!(1), false)],
    );
}

#[test]
fn bundles_complete_multi_target_document_and_preserves_storage_collision() {
    let uri = "https://test.invalid/folder/main.json";
    let documents = Documents(HashMap::from([(
        uri,
        json!({
            "$id":"main.json",
            "$defs":{"T":{"type":"string"}, "U":{"$anchor":"number", "type":"integer"}}
        }),
    )]));
    for keyword in ["$defs", "definitions"] {
        let mut root = json!({
            "$id":"https://different.invalid/root",
            "properties":{
                "text":{"$ref":format!("{uri}#/$defs/T")},
                "number":{"$ref":format!("{uri}#number")}
            }
        });
        root[keyword] = json!({(uri):{"type":"null"}});
        let bundled = options()
            .with_retriever(documents.clone())
            .bundle(&root)
            .unwrap();
        assert_eq!(bundled["properties"], root["properties"]);
        assert_eq!(bundled[keyword][uri], root[keyword][uri]);
        assert_eq!(bundled[keyword].as_object().unwrap().len(), 2);
        verify(
            &root,
            documents.clone(),
            &bundled,
            &[
                (json!({"text":"x","number":1}), true),
                (json!({"text":1,"number":"x"}), false),
            ],
        );
    }
}

#[test]
fn boolean_resources_are_addressable_in_offline_bundles() {
    for boolean in [true, false] {
        let documents = Documents(HashMap::from([(REMOTE, json!(boolean))]));
        for draft in [Draft::Draft7, Draft::Draft202012] {
            let root = json!({"$ref":REMOTE});
            let options = options()
                .with_draft(draft)
                .with_retriever(documents.clone());
            let bundled = options.bundle(&root).unwrap();
            assert_eq!(bundled["$ref"], REMOTE);
            let after = crate::options()
                .with_draft(draft)
                .with_retriever(Documents::default())
                .build(&bundled)
                .unwrap();
            assert_eq!(
                options.build(&root).unwrap().is_valid(&json!(null)),
                boolean
            );
            assert_eq!(after.is_valid(&json!(null)), boolean);
        }
    }
}

#[test]
fn retrieval_alias_keeps_fragment_addresses_and_canonical_base() {
    let canonical = "https://canonical.invalid/schema";
    let contents = json!({
        "$id":canonical,
        "$defs":{"T":{"type":"string"}}
    });
    let documents = Documents(HashMap::from([(REMOTE, contents)]));
    let root = json!({"$ref":format!("{REMOTE}#/$defs/T")});
    let bundled = options()
        .with_retriever(documents.clone())
        .bundle(&root)
        .unwrap();
    assert_eq!(bundled["$ref"], root["$ref"]);
    verify(
        &root,
        documents,
        &bundled,
        &[(json!("x"), true), (json!(2), false)],
    );
}

#[test]
fn embedded_dialects_walk_draft7_tuple_items_and_draft4_ids() {
    let child4 = "https://test.invalid/draft4/";
    let root = json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema", "$id":ROOT,
        "properties":{
            "list":{"$ref":"#/$defs/legacy_tuple"},
            "entry":{"$ref":child4}
        },
        "$defs":{
            "legacy_tuple":{
                "$schema":"http://json-schema.org/draft-07/schema#",
                "$id":"tuple/",
                "items":[{"$ref":REMOTE}]
            },
            "legacy_id":{
                "$schema":"http://json-schema.org/draft-04/schema#", "id":child4,
                "properties":{"label":{"$ref":"#/definitions/Name"}},
                "definitions":{"Name":{"type":"string"}}
            }
        }
    });
    let documents = Documents(HashMap::from([(REMOTE, json!({"type":"string"}))]));
    let opts = options().with_retriever(documents.clone());
    for after in [
        opts.bundle(&root).unwrap(),
        opts.dereference(&root).unwrap(),
    ] {
        verify(
            &root,
            documents.clone(),
            &after,
            &[
                (json!({"list":["x"], "entry":{"label":"x"}}), true),
                (json!({"list":[1], "entry":{"label":"x"}}), false),
                (json!({"list":["x"], "entry":{"label":1}}), false),
            ],
        );
    }
}

#[test]
fn ordinary_deep_input_returns_a_limit_error() {
    let mut schema = json!({"type":"string"});
    for _ in 0..40 {
        schema = json!({"properties":{"next":schema}});
    }
    for result in [bundle(&schema), dereference(&schema)] {
        assert!(result.unwrap_err().to_string().contains("nesting limit"));
    }
}

#[test]
fn non_reference_documents_and_standalone_inlining_keep_shape() {
    assert_eq!(bundle(&json!(true)).unwrap(), json!(true));
    assert_eq!(dereference(&json!(false)).unwrap(), json!(false));
    let root = json!({
        "$defs":{"text":{"type":"string"}},
        "properties":{"x":{"$ref":"#/$defs/text"}}
    });
    let transformed = dereference(&root).unwrap();
    assert_eq!(transformed["properties"]["x"], json!({"type":"string"}));
    assert!(validator_for(&transformed)
        .unwrap()
        .is_valid(&json!({"x":"ok"})));
}

#[test]
fn a_small_shared_reference_tree_obeys_its_work_budget() {
    use super::{transform::Budget, Walk};
    let document = json!({
        "$defs": {
            "leaf": {"type":"string"},
            "pair": {"allOf":[{"$ref":"#/$defs/leaf"},{"$ref":"#/$defs/leaf"}]}
        }
    });
    let schema = json!({"allOf":[{"$ref":"#/$defs/pair"},{"$ref":"#/$defs/pair"}]});
    let no_expansion = json!({"allOf":[{"description":"first"},{"description":"second"}]});
    let registry = crate::Registry::new()
        .add(ROOT, &document)
        .unwrap()
        .prepare()
        .unwrap();
    let resolver = registry.resolver(crate::uri::from_str(ROOT).unwrap());
    for (input, expects_error) in [(&no_expansion, false), (&schema, true)] {
        let result = Walk::default().schema(
            input,
            Draft::default(),
            &resolver,
            false,
            0,
            &mut Budget::with_nodes(12),
        );
        if expects_error {
            assert!(result.unwrap_err().to_string().contains("node limit"));
        } else {
            assert_eq!(result.unwrap(), *input);
        }
    }
    let mut schema = schema;
    schema["$defs"] = document["$defs"].clone();
    let ordinary = dereference(&schema).unwrap();
    verify(
        &schema,
        Documents::default(),
        &ordinary,
        &[(json!("x"), true), (json!(1), false)],
    );
}

#[test]
fn classic_definitions_collision_and_configured_modern_base() {
    let draft_uri = "http://json-schema.org/draft-07/schema#";
    let root = json!({"$schema":draft_uri, "$ref":REMOTE, "definitions":{(REMOTE):false}});
    let documents = Documents(HashMap::from([(REMOTE, json!({"type":"integer"}))]));
    let output = options()
        .with_retriever(documents.clone())
        .bundle(&root)
        .unwrap();
    assert_eq!(output["definitions"][REMOTE], json!(false));
    verify(
        &root,
        documents.clone(),
        &output,
        &[(json!(1), true), (json!("x"), false)],
    );

    let root = json!({"$ref":"remote","minimum":3});
    let opts = options().with_base_uri(ROOT).with_retriever(documents);
    let original = opts.build(&root).unwrap();
    let output = opts.bundle(&root).unwrap();
    assert_eq!(output["$ref"], root["$ref"]);
    let bundled = options()
        .with_retriever(Documents::default())
        .build(&output)
        .unwrap();
    for (instance, expected) in [(json!(2), false), (json!(3), true), (json!("3"), false)] {
        assert_eq!(original.is_valid(&instance), expected);
        assert_eq!(bundled.is_valid(&instance), expected);
    }
}

#[cfg(feature = "resolve-async")]
#[tokio::test(flavor = "current_thread")]
async fn async_transformations_use_the_same_reference_logic() {
    struct AsyncDocuments;
    #[async_trait::async_trait]
    impl crate::AsyncRetrieve for AsyncDocuments {
        async fn retrieve(&self, uri: &Uri<String>) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Documents(HashMap::from([(
                REMOTE,
                json!({"$defs":{"T":{"type":"integer"}}}),
            )]))
            .retrieve(uri)
        }
    }
    let schema = json!({"$ref":"remote#/$defs/T", "minimum":3});
    let opts = crate::async_options()
        .with_retriever(AsyncDocuments)
        .with_base_uri(ROOT);
    for after in [
        opts.bundle(&schema).await.unwrap(),
        opts.dereference(&schema).await.unwrap(),
    ] {
        let validator = options()
            .with_retriever(Documents::default())
            .build(&after)
            .unwrap();
        assert!(!validator.is_valid(&json!(1)));
        assert!(validator.is_valid(&json!(3)));
        assert!(!validator.is_valid(&json!("3")));
    }
}

#[test]
fn classic_recursive_root_can_reference_a_location_under_an_ignored_sibling() {
    let root = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$ref": "#/properties/tree",
        "properties": {
            "tree": {
                "type": "object",
                "properties": {"next": {"$ref": "#/properties/tree"}}
            }
        }
    });
    let transformed = dereference(&root).unwrap();
    verify(
        &root,
        Documents::default(),
        &transformed,
        &[(json!({"next":{}}), true), (json!({"next":1}), false)],
    );
}

#[test]
fn bundle_does_not_silently_drop_pointer_locations_in_a_classic_ref_document() {
    let root = json!({"$ref": format!("{REMOTE}#/properties/T")});
    let document = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$ref": "#/definitions/ordinary",
        "definitions": {"ordinary": {}},
        "properties": {"T": {"type": "string"}}
    });
    let docs = Documents(HashMap::from([(REMOTE, document)]));
    let error = options().with_retriever(docs).bundle(&root).unwrap_err();
    assert!(error.to_string().contains("cannot keep pointer locations"));
}
