use serde_json::json;

const DISPLAY: &str = "Name <a@example.com>";
const TAB: &str = "\"a\tb\"@example.com";
const ESCAPED_SPACE: &str = "\"a\\ b\"@example.com";
const PLAIN: &str = "a@example.com";

#[test]
fn runtime_email_draft_contract_without_codegen() {
    let schema = json!({"format": "email"});
    let legacy = jsonschema::draft7::new(&schema).unwrap();
    let modern_default = jsonschema::draft202012::new(&schema).unwrap();
    let modern_assertion = jsonschema::draft202012::options()
        .should_validate_formats(true)
        .build(&schema)
        .unwrap();

    for (input, legacy_valid, modern_valid) in [
        (DISPLAY, false, false),
        (TAB, true, false),
        (ESCAPED_SPACE, true, true),
        (PLAIN, true, true),
    ] {
        let value = json!(input);
        assert_eq!(legacy.is_valid(&value), legacy_valid, "{input:?}");
        assert_eq!(modern_assertion.is_valid(&value), modern_valid, "{input:?}");
        assert!(modern_default.is_valid(&value), "{input:?}");
    }
}

#[cfg(feature = "macros")]
mod generated {
    use super::{json, DISPLAY, ESCAPED_SPACE, PLAIN, TAB};

    #[jsonschema::validator(
        schema = r#"{"$schema":"http://json-schema.org/draft-07/schema#","format":"email"}"#
    )]
    struct Draft7;

    #[jsonschema::validator(
        schema = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","format":"email"}"#,
        validate_formats = true
    )]
    struct Draft202012;

    #[jsonschema::validator(
        schema = r#"{"format":"email"}"#,
        draft = Draft202012
    )]
    struct AnnotationOnly;

    #[jsonschema::validator(
        schema = r#"{"format":"email"}"#,
        draft = Draft202012,
        validate_formats = true,
        email_options = { allow_display_text = true }
    )]
    struct DisplayExtension;

    #[test]
    fn email_uses_the_schema_draft_for_all_generated_methods() {
        for (input, legacy_valid, modern_valid) in [
            (TAB, true, false),
            (DISPLAY, false, false),
            (ESCAPED_SPACE, true, true),
            (PLAIN, true, true),
        ] {
            let value = json!(input);
            assert_eq!(Draft7::is_valid(&value), legacy_valid, "{input:?}");
            assert_eq!(Draft7::validate(&value).is_ok(), legacy_valid, "{input:?}");
            assert_eq!(
                Draft7::iter_errors(&value).count(),
                usize::from(!legacy_valid)
            );

            assert_eq!(Draft202012::is_valid(&value), modern_valid, "{input:?}");
            assert_eq!(
                Draft202012::validate(&value).is_ok(),
                modern_valid,
                "{input:?}"
            );
            assert_eq!(
                Draft202012::iter_errors(&value).count(),
                usize::from(!modern_valid),
            );
            assert!(AnnotationOnly::is_valid(&value), "{input:?}");
        }
        assert_eq!(
            Draft202012::validate(&json!(TAB))
                .unwrap_err()
                .schema_path()
                .as_str(),
            "/format",
        );
        assert!(Draft202012::is_valid(&json!(42)));
        assert!(DisplayExtension::is_valid(&json!(DISPLAY)));
        assert!(!DisplayExtension::is_valid(&json!(
            "Name <\"a\tb\"@example.com>"
        )));
    }

    #[jsonschema::validator(
        schema = r#"{"$ref":"types.json#/$defs/counter"}"#,
        base_uri = "https://example.com/root.json",
        resources = {
            "https://example.com/types.json" => {
                schema = r#"{"$defs":{"counter":{"type":"integer"}}}"#
            },
        }
    )]
    struct RelativeReference;

    #[test]
    fn generated_validator_resolves_relative_resource_references() {
        assert!(RelativeReference::is_valid(&json!(1)));
        assert!(!RelativeReference::is_valid(&json!("1")));
    }

    #[jsonschema::validator(schema = r#"{"format":"idn-email"}"#, draft = Draft7)]
    struct Draft7Idn;

    #[jsonschema::validator(
        schema = r#"{"format":"idn-email"}"#,
        draft = Draft202012,
        validate_formats = true
    )]
    struct Draft202012Idn;

    #[test]
    fn idn_email_preserves_its_international_mailbox_grammar_and_feature_gate() {
        let international = "δοκιμή@bücher.de";
        let international_quoted = "\"é\\ b\"@bücher.de";
        for (input, valid) in [
            (international, true),
            (international_quoted, true),
            (DISPLAY, false),
            (TAB, false),
            (ESCAPED_SPACE, true),
        ] {
            let value = json!(input);
            // Without IDNA, this remains an unknown format, which accepts all inputs.
            let valid = !cfg!(feature = "idna") || valid;
            assert_eq!(Draft7Idn::is_valid(&value), valid, "{input:?}");
            assert_eq!(Draft202012Idn::is_valid(&value), valid, "{input:?}");
            assert_eq!(Draft202012Idn::validate(&value).is_ok(), valid, "{input:?}");
        }
        assert!(Draft202012Idn::is_valid(&json!(42)));
    }
}
