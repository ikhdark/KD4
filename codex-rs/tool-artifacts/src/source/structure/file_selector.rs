//! Owns the read_file selector wire format.

use serde::Deserialize;
use serde::Serialize;

use crate::ToolOutputSelector;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FileSelector {
    Structure(StructureSelector),
    Exact(ToolOutputSelector),
}

const FILE_SELECTOR_KINDS: &str =
    "bytes, lines, tail, search, section, json_pointer, structured, symbol or enclosing";

fn unsupported_selector_kind(kind: impl std::fmt::Display) -> String {
    format!("unsupported read_file selector kind `{kind}`; use one of {FILE_SELECTOR_KINDS} ({{\"kind\":\"section\",\"id\":\"outline\"}} lists Rust/Python/JavaScript/TypeScript/TSX/PowerShell items, Markdown headings or TOML tables)")
}

fn selector_kind_required() -> String {
    format!("read_file selectors need a string `kind`: one of {FILE_SELECTOR_KINDS}")
}

/// Decodes as `#[serde(untagged)]` did (structure, then exact), but a
/// rejection names the selector's own problem. Untagged decoding said only
/// "did not match any variant", so a guessed kind was retried blind.
impl<'de> Deserialize<'de> for FileSelector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let kind = value.get("kind").and_then(serde_json::Value::as_str);
        // The outline is advertised as a section; models also spell it as its
        // own kind. Only that bare spelling is an alias.
        if kind == Some("outline") && value.as_object().is_some_and(|fields| fields.len() == 1) {
            return Ok(Self::Exact(ToolOutputSelector::Section {
                id: "outline".to_string(),
            }));
        }
        let structure = match StructureSelector::deserialize(&value) {
            Ok(selector) => return Ok(Self::Structure(selector)),
            Err(error) => error,
        };
        let exact = match ToolOutputSelector::deserialize(&value) {
            Ok(selector) => return Ok(Self::Exact(selector)),
            Err(error) => error,
        };
        Err(serde::de::Error::custom(match kind {
            Some("symbol" | "enclosing") => structure.to_string(),
            Some("bytes" | "lines" | "tail" | "section" | "json_pointer" | "structured" | "search") => exact.to_string(),
            Some(other) => unsupported_selector_kind(other.chars().take(64).collect::<String>()),
            None => {
                selector_kind_required()
            }
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StructureSelector {
    Symbol {
        name: String,
    },
    Enclosing {
        line: usize,
    },
}
