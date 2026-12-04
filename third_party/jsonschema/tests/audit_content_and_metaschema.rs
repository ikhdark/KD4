use jsonschema::{draft4, draft7, Draft};
use serde_json::{json, Value};

#[test]
fn draft4_enum_requires_nonempty_unique_members() {
    for invalid in [
        json!({"enum": []}),
        json!({"enum": [1, 1]}),
        json!({"enum": [1, 1.0]}),
        json!({"enum": [{"x": 1, "y": 2}, {"y": 2, "x": 1}]}),
        json!({"properties": {"field": {"enum": []}}}),
        json!({"definitions": {"field": {"enum": [1, 1]}}}),
    ] {
        assert!(!draft4::meta::is_valid(&invalid), "{invalid}");
        assert!(draft4::new(&invalid).is_err(), "{invalid}");
    }
    assert!(draft4::new(&json!({"enum": [false, 0]})).is_ok());
    assert!(draft4::new(&json!({"enum": [1, 2]})).is_ok());
    for draft in [Draft::Draft6, Draft::Draft7, Draft::Draft201909, Draft::Draft202012] {
        assert!(jsonschema::options().with_draft(draft).build(&json!({"enum": []})).is_ok());
        assert!(jsonschema::options().with_draft(draft).build(&json!({"enum": [1, 1]})).is_ok());
    }
}

#[test]
fn bundled_format_assertion_is_not_annotation_only() {
    for meta in [
        "https://json-schema.org/draft/2020-12/meta/format-assertion",
        "https://json-schema.org/draft/2020-12/schema",
    ] {
        let validator = jsonschema::validator_for(&json!({"$schema": meta, "format": "ipv4"})).unwrap();
        assert!(validator.is_valid(&json!("192.0.2.1")));
        assert_eq!(validator.is_valid(&json!("999.999.999.999")), meta.ends_with("/schema"));
    }

    let resource: Value = serde_json::from_str(include_str!(
        "../metaschemas/draft2020-12/meta/format-assertion.json"
    )).unwrap();
    assert_eq!(resource["$vocabulary"]["https://json-schema.org/draft/2020-12/vocab/format-assertion"], true);
}

#[test]
fn base16_accepts_only_ascii_hex() {
    let encoding = draft7::new(&json!({"contentEncoding": "base16"})).unwrap();
    let json_content = draft7::new(&json!({"contentEncoding": "base16", "contentMediaType": "application/json"})).unwrap();
    for input in ["223\u{fb00}09F988022", "g0", "0", " C"] {
        assert!(!encoding.is_valid(&json!(input)), "{input}");
        assert!(!json_content.is_valid(&json!(input)), "{input}");
    }
    for input in ["22f09f988022", "22F09F988022", "22f09F988022"] {
        assert!(encoding.is_valid(&json!(input)), "{input}");
        assert!(json_content.is_valid(&json!(input)), "{input}");
    }
    assert!(encoding.is_valid(&json!("fF"))); // Valid hex need not decode to UTF-8.
    assert!(!json_content.is_valid(&json!("fF")));
}

#[test]
fn bounded_encoding_checks_match_the_decoder_across_chunks() {
    use data_encoding::{BASE32, BASE32HEX, BASE64, BASE64URL};

    let input = (0..10_000).map(|value| (value % 256) as u8).collect::<Vec<_>>();
    for (name, codec) in [("base64", BASE64), ("base64url", BASE64URL), ("base32", BASE32), ("base32hex", BASE32HEX)] {
        let validator = draft7::new(&json!({"contentEncoding": name})).unwrap();
        let valid = codec.encode(&input);
        let mut wrong_symbol = valid.clone().into_bytes();
        wrong_symbol[1024] = b'!';
        let bad_unused_bits = if name.starts_with("base64") { "Zh==" } else if name == "base32" { "MZ======" } else { "CP======" };
        let padded = codec.encode(b"z").repeat(260);
        let missing_symbol = &valid[..valid.len() - 1];
        for case in ["", &valid, missing_symbol, std::str::from_utf8(&wrong_symbol).unwrap(), bad_unused_bits, &padded] {
            assert_eq!(validator.is_valid(&json!(case)), codec.decode(case.as_bytes()).is_ok(), "{name}, length {}", case.len());
        }
    }
}

#[test]
fn json_media_check_preserves_value_parser_policy() {
    let validator = draft7::new(&json!({"contentMediaType": "application/json"})).unwrap();
    let large = format!(r#"{{"values":[{}null],"text":"{}"}}"#, "123,true,{},".repeat(2000), "é".repeat(4096));
    let depth_126 = format!("{}null{}", "[".repeat(126), "]".repeat(126));
    let depth_130 = format!("{}null{}", "[".repeat(130), "]".repeat(130));
    for input in [
        "null", "true", "1.234e400", "-18446744073709551616", "1e", "012", "[] null",
        r#"["\uDE00"]"#, r#"{"\uD83D\uDE00": 5}"#, r#"{"$serde_json::private::Number":[]}"#,
        r#"{"\u0024serde_json::private::RawValue":"null"}"#, r#"{"a":1,"a":2}"#,
        r#"[{"a":[1,{"b":true}]},false,"λ"]"#,
        &large, &depth_126, &depth_130, &large[..large.len() - 1],
    ] {
        assert_eq!(validator.is_valid(&json!(input)), serde_json::from_str::<Value>(input).is_ok(), "{input:.150}");
    }
}

#[cfg(feature = "macros")]
mod generated {
    use serde_json::{json, Value};

    #[jsonschema::validator(
        schema = r#"{"contentEncoding":"base64","contentMediaType":"image/png"}"#,
        draft = Draft7
    )]
    struct UnknownMediaType;

    #[test]
    fn unknown_media_type_does_not_disable_content_encoding() {
        let runtime = jsonschema::draft7::new(
            &json!({"contentEncoding":"base64","contentMediaType":"image/png"}),
        )
        .unwrap();
        for (input, valid) in [(json!("e30="), true), (json!("plain"), false), (json!(3), true)] {
            assert_eq!(runtime.is_valid(&input), valid);
            assert_eq!(UnknownMediaType::is_valid(&input), valid);
            assert_eq!(UnknownMediaType::validate(&input).is_ok(), valid);
            assert_eq!(UnknownMediaType::iter_errors(&input).count(), usize::from(!valid));
        }
        let input = json!("plain");
        assert_eq!(UnknownMediaType::validate(&input).unwrap_err().schema_path().as_str(), "/contentEncoding");
    }

    const COMBINED: &str = r##"{
        "$id":"https://example.test/contents",
        "properties":{"payload":{"$ref":"#/definitions/payload"}},
        "definitions":{"payload":{"contentEncoding":"base16","contentMediaType":"application/json"}}
    }"##;

    #[jsonschema::validator(
        schema = r##"{
            "$id":"https://example.test/contents",
            "properties":{"payload":{"$ref":"#/definitions/payload"}},
            "definitions":{"payload":{"contentEncoding":"base16","contentMediaType":"application/json"}}
        }"##,
        draft = Draft7
    )]
    struct Combined;

    #[test]
    fn combined_media_reports_content_errors_in_their_context() {
        let runtime = jsonschema::draft7::new(&serde_json::from_str::<Value>(COMBINED).unwrap()).unwrap();
        let valid = json!({"payload":"7b7d"});
        assert!(runtime.is_valid(&valid));
        assert!(Combined::is_valid(&valid));
        for (encoded, keyword) in [
            ("gg", "contentEncoding"),
            ("ff", "contentEncoding"),
            ("31ff", "contentEncoding"),
            ("78", "contentMediaType"),
        ] {
            let instance = json!({"payload":encoded});
            let expected = runtime.validate(&instance).unwrap_err();
            assert!(!Combined::is_valid(&instance), "{encoded}");
            let collected = Combined::iter_errors(&instance).collect::<Vec<_>>();
            assert_eq!(collected.len(), 1, "{encoded}");
            for generated in [Combined::validate(&instance).unwrap_err(), collected.into_iter().next().unwrap()] {
                assert!(expected.schema_path().as_str().ends_with(keyword), "{encoded}");
                assert_eq!(generated.schema_path(), expected.schema_path(), "{encoded}");
                assert_eq!(generated.evaluation_path(), expected.evaluation_path(), "{encoded}");
                assert_eq!(generated.instance_path().as_str(), "/payload", "{encoded}");
                assert_eq!(generated.absolute_keyword_location(), expected.absolute_keyword_location(), "{encoded}");
                assert_eq!(std::mem::discriminant(generated.kind()), std::mem::discriminant(expected.kind()), "{encoded}");
            }
        }
    }

    #[jsonschema::validator(
        schema = r#"{"$schema":"https://json-schema.org/draft/2019-09/schema","format":"ipv4"}"#
    )]
    struct DefaultDraft201909;

    #[jsonschema::validator(
        schema = r#"{"$schema":"https://example.test/required-format","format":"ipv4"}"#,
        draft = Draft201909,
        resources = {
            "https://example.test/required-format" => {schema = r#"{
                "$id":"https://example.test/required-format",
                "$schema":"https://json-schema.org/draft/2019-09/schema",
                "$vocabulary":{
                    "https://json-schema.org/draft/2019-09/vocab/core":true,
                    "https://json-schema.org/draft/2019-09/vocab/format":true
                }
            }"#}
        }
    )]
    struct RequiredDraft201909Format;

    #[test]
    fn legacy_format_vocabulary_respects_the_required_flag() {
        let runtime = jsonschema::draft201909::new(&json!({"format":"ipv4"})).unwrap();
        let valid = json!("192.0.2.1");
        let invalid = json!("not an IPv4 address");
        assert!(runtime.is_valid(&valid));
        assert!(runtime.is_valid(&invalid));
        assert!(DefaultDraft201909::is_valid(&valid));
        assert!(DefaultDraft201909::is_valid(&invalid));
        assert!(DefaultDraft201909::validate(&invalid).is_ok());
        assert_eq!(DefaultDraft201909::iter_errors(&invalid).count(), 0);
        assert!(RequiredDraft201909Format::is_valid(&valid));
        assert!(!RequiredDraft201909Format::is_valid(&invalid));
        assert_eq!(RequiredDraft201909Format::validate(&invalid).unwrap_err().schema_path().as_str(), "/format");
    }
}
