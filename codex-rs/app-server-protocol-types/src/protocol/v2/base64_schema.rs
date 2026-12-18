use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;

/// The process and command writers share the PTY owner's 4 MiB decoded limit.
pub(super) struct StdinDeltaBase64;

impl JsonSchema for StdinDeltaBase64 {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "StdinDeltaBase64".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        bounded_base64_schema(generator, 4 * 1024 * 1024)
    }
}

/// Schema-only representation of bytes encoded by base64's STANDARD engine.
pub(super) struct ExactOutputBase64;

impl JsonSchema for ExactOutputBase64 {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "ExactOutputBase64".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = String::json_schema(generator).into_object();
        // Spell out the quartet so V8 compiles the greedy loop as fixed-width
        // text without pushing a stack frame per iteration. A nested {4}
        // exceeded the regexp stack on valid multi-megabyte payloads.
        // The optional tail requires zero unused bits; empty bytes encode as "".
        schema.string().pattern = Some(
            concat!(
                "^(?:[A-Za-z0-9+/][A-Za-z0-9+/][A-Za-z0-9+/][A-Za-z0-9+/])*",
                "(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$",
            )
            .to_owned(),
        );

        // Some regex engines let $ match before a final newline. Exclude every
        // non-alphabet character explicitly without requiring regex lookaround.
        // The string type on the negated schema keeps Option's null valid.
        let mut invalid_characters = String::json_schema(generator).into_object();
        invalid_characters.string().pattern = Some("[^A-Za-z0-9+/=]".to_owned());
        schema.subschemas().not = Some(Box::new(invalid_characters.into()));
        schema.into()
    }
}

pub(super) fn bounded_base64_schema(generator: &mut SchemaGenerator, max_decoded_bytes: usize) -> Schema {
    let max_base64_chars = (max_decoded_bytes.div_ceil(3) * 4) as u32;
    let mut schema = ExactOutputBase64::json_schema(generator).into_object();
    schema.string().max_length = Some(max_base64_chars);

    // Only strings in the last quartet's length bucket need extra padding.
    let required_padding = match max_decoded_bytes % 3 {
        1 => Some("==$"),
        2 => Some("=$"),
        _ => None,
    };
    if let Some(pattern) = required_padding {
        let mut shorter = SchemaObject::default();
        shorter.string().max_length = Some(max_base64_chars - 4);
        let mut at_limit = SchemaObject::default();
        at_limit.string().pattern = Some(pattern.to_owned());
        schema.subschemas().any_of = Some(vec![shorter.into(), at_limit.into()]);
    }

    schema.into()
}
