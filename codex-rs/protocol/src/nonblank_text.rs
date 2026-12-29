//! Owns the schema rule for text that must not be blank after trimming.

use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;

/// JSON Schema pattern for values that must not be blank after str::trim.
/// TypeScript declarations print it as `nonblank`.
// Match Rust's char::is_whitespace without relying on JSON Schema engines'
// differing interpretations of \s (notably U+0085 and U+FEFF).
pub const NONBLANK_TEXT_SCHEMA_PATTERN: &str =
    r"[^\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]";

pub fn nonblank_text_schema_pattern() -> String {
    NONBLANK_TEXT_SCHEMA_PATTERN.to_owned()
}

pub fn nonblank_text_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = String::json_schema(generator).into_object();
    schema.string().pattern = Some(nonblank_text_schema_pattern());
    schema.into()
}