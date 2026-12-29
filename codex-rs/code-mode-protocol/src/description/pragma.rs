//! Owns the `// @exec:` first line of a cell.

use serde::Deserialize;
use std::collections::BTreeMap;

const EMPTY_SOURCE: &str =
    "exec expects raw JavaScript source text (non-empty). Provide JS only, optionally with first-line `// @exec: {\"max_output_tokens\": 40000}`.";

const PERSIST_ONLY_FALSE: &str = "`persist` accepts only false; stored state is kept without it";
const PRAGMA_FIELDS: &str = "`max_output_tokens`, `deliver`, and `persist`";
pub const CODE_MODE_PRAGMA_PREFIX: &str = "// @exec:";

#[derive(Debug, Default, Deserialize)]
struct CodeModeExecPragma {
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default, deserialize_with = "explicit_bool")]
    deliver: Option<bool>,
    #[serde(default, deserialize_with = "no_persist")]
    persist: Option<False>,
    #[serde(flatten)]
    unknown_fields: BTreeMap<String, serde::de::IgnoredAny>,
}

// Distinguish an omitted directive from an explicit override. JSON null is still invalid.
fn explicit_bool<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(de).map(Some)
}

/// State is kept unless the cell opts out, so only `false` says anything.
#[derive(Debug)]
struct False;

fn no_persist<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<False>, D::Error> {
    if bool::deserialize(de)? {
        return Err(serde::de::Error::custom(PERSIST_ONLY_FALSE));
    }
    Ok(Some(False))
}

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedExecSource<'a> {
    pub code: &'a str,
    pub max_output_tokens: Option<usize>,
    pub deliver: bool,
    pub allow_checked_answer: bool,
    pub persist: bool,
}

pub fn parse_exec_source(input: &str) -> Result<ParsedExecSource<'_>, String> {
    if input.trim().is_empty() {
        return Err(
            EMPTY_SOURCE.to_string(),
        );
    }

    // Leading blank lines and a byte-order mark are not source, so the pragma
    // is still the first line. Otherwise an incidental leading newline turned
    // the directive into an ordinary comment and silently dropped its options.
    let source = input.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let (first_line, rest) = match source.split_once('\n') {
        Some(parts) => parts,
        None => (source, ""),
    };
    let Some(pragma) = first_line.strip_prefix(CODE_MODE_PRAGMA_PREFIX) else {
        return Ok(ParsedExecSource {
            code: input,
            max_output_tokens: None,
            deliver: false,
            allow_checked_answer: true,
            persist: true,
        });
    };

    let directive = pragma.trim();
    if !directive.starts_with('{') {
        return Err(format!(
            "exec pragma must be a JSON object with supported fields {PRAGMA_FIELDS}"
        ));
    }
    let pragma: CodeModeExecPragma = serde_json::from_str(directive).map_err(|err| {
        if err.is_syntax() || err.is_eof() {
            format!(
                "exec pragma must be valid JSON with supported fields {PRAGMA_FIELDS}: {err}"
            )
        } else {
            // The directive is one line. Its column says nothing about the field.
            let text = err.to_string();
            let position = format!(" at line {} column {}", err.line(), err.column());
            format!("exec pragma has an invalid field value: {}", text.strip_suffix(&position).unwrap_or(&text))
        }
    })?;
    if let Some(key) = pragma.unknown_fields.keys().next() {
        return Err(format!(
            "exec pragma only supports {PRAGMA_FIELDS}; got `{key}`"
        ));
    }
    if pragma.max_output_tokens.is_some_and(|max_output_tokens| {
        u64::try_from(max_output_tokens)
            .map(|max_output_tokens| max_output_tokens > crate::MAX_JS_SAFE_INTEGER)
            .unwrap_or(true)
    }) {
        return Err(
            "exec pragma field `max_output_tokens` must be a non-negative safe integer".to_string(),
        );
    }
    // An empty body is meaningful only for delivery: once a refused answer's
    // evidence is recovered, a deliver cell that prints nothing delivers it.
    if rest.trim().is_empty() && pragma.deliver != Some(true) {
        return Err(
            "exec pragma must be followed by JavaScript source on subsequent lines".to_string(),
        );
    }

    Ok(ParsedExecSource {
        code: rest,
        max_output_tokens: pragma.max_output_tokens,
        deliver: pragma.deliver.unwrap_or_default(),
        allow_checked_answer: pragma.deliver.is_none(),
        persist: pragma.persist.is_none(),
    })
}
