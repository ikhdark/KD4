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
