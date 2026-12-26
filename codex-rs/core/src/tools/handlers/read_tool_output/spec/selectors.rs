//! Owns the advertised JSON shape of artifact or file selectors.

use std::collections::BTreeMap;

use codex_tool_artifacts::structured::Format;
use codex_tool_artifacts::structured::MalformedRows;
use codex_tool_artifacts::structured::Operator;
use codex_tools::JsonSchema;
use serde_json::Number;

use crate::tools::command_output_artifact::ARTIFACT_REGEX_MAX_SEARCH_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_CONTEXT_LINES;
use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_QUERY_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_SEARCH_MAX_RESULTS;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_DEFAULT_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_DEFAULT_LINES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_MAX_BYTES;
use crate::tools::command_output_artifact::ARTIFACT_TAIL_MAX_LINES;

const SELECTOR_JSON_POINTER_DESCRIPTION: &str =
    "RFC 6901 pointer; the empty string selects the root.";
const SELECTOR_FORMAT_DESCRIPTION: &str =
    "Input format. JSON selects an array or one object; JSONL uses physical lines (blank lines are malformed); CSV/TSV require unique nonempty headers and return strings. JSON/CSV/TSV are limited to 16 MiB; JSONL streams with an 8 MiB per-line limit.";
const SELECTOR_FIELDS_DESCRIPTION: &str =
    "RFC 6901 pointers to project; omitted/empty returns whole rows. Projected objects use pointer strings as keys and omit missing fields (explicit null is preserved).";
const SELECTOR_FILTER_POINTER_DESCRIPTION: &str =
    "RFC 6901 pointer within each row; empty selects the row.";
const SELECTOR_FILTER_VALUE_DESCRIPTION: &str =
    "Required JSON operand except for exists/missing, where it must be omitted. eq/ne use typed JSON equality; ordering compares strings or numbers without coercion; contains accepts string substrings or array members. Missing fields fail every comparison, including ne. Numbers are ordered exactly as decimals; a numeric operand over 4096 bytes or with an exponent beyond +/-4096 rejects the selector.";
const SELECTOR_FILTERS_DESCRIPTION: &str =
    "All predicates must match; applied before projection, after row-range selection.";
const SELECTOR_START_ROW_DESCRIPTION: &str =
    "One-based input row before filtering; default 1. CSV/TSV exclude the header and count parsed records (quoted newlines stay in one record).";
const SELECTOR_END_ROW_DESCRIPTION: &str = "Inclusive input row; omitted reads to EOF.";
const SELECTOR_MAX_ROWS_DESCRIPTION: &str =
    "Maximum returned rows plus reported malformed rows; default 100. Response budgets may shorten a page. complete means this page was delivered; follow continuation until value.rows_exhausted. Counts describe only scanned rows in this page, not the whole source.";
const SELECTOR_MALFORMED_ROWS_DESCRIPTION: &str =
    "Default error rejects the current selection with its row number; skip counts malformed rows; report also returns row/error entries. Applies to selected input rows, before filters. Invalid documents/headers and I/O failures always reject; successful sibling selectors survive.";
const SELECTOR_STRUCTURED_POINTER_DESCRIPTION: &str =
    "JSON-only RFC 6901 pointer selecting the input array/object; default root. Must be omitted/empty for JSONL/CSV/TSV.";
const SELECTOR_EXACT_MATCH_COUNT_DESCRIPTION: &str =
    "Literal search counts all remaining matches by default. Set false for a bounded page; total_matches and remaining_match_count are lower bounds when match_count_complete is false. Regex always uses bounded counting.";
const SELECTOR_CASE_INSENSITIVE_DESCRIPTION: &str =
    "Match ASCII letters without regard to case; defaults to false. Non-ASCII bytes remain exact unless a regex explicitly enables Unicode.";
const SELECTOR_START_BYTE_DESCRIPTION: &str = "Zero-based byte at which to begin searching.";
const SELECTOR_DESCRIPTION: &str =
    "Ordered search or exact-select operations over the original artifact.";
pub(crate) const READ_TOOL_OUTPUT_MAX_SELECTORS: usize = 64;

pub(crate) const ITEM_LANGUAGES: &str = "Rust/Python/JavaScript/TypeScript/TSX/PowerShell";

fn tool_output_section_description() -> String {
    format!(
        concat!(
            "Stable section ID advertised by the original projection. ",
            "A {ITEM_LANGUAGES}, Markdown or TOML snapshot with retained structural metadata supports id outline for source-bound item IDs; ",
            "select a returned ID for exact source. ",
            "Standalone symbol and enclosing selectors require read_file.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn file_section_description() -> String {
    format!(
        concat!(
            "Use outline to list {ITEM_LANGUAGES} items, Markdown headings or explicit TOML tables, then a returned ID for exact source. ",
            "TOML (.toml ≤256 KiB) spans each header to the next header or EOF; ",
            "repeated array members have distinct IDs. ",
            "An outline page gives names, signatures, lines, tests, explicit module paths and unverified linked_path_candidates, or heading titles, levels, parent IDs and exact heading/section byte ranges. ",
            "Duplicate Markdown titles have distinct IDs; ",
            "ATX/Setext headings are recognized outside code blocks. ",
            "Imports are not listed as definitions; ",
            "the first page summarizes up to 16 indexed import runs as import_ranges. ",
            "Only when following one, pass linked_path or a linked_path_candidates entry to read_file with intent:exact. ",
            "For historical source, keep the original Git commit as revision. ",
            "A file read does not prove module binding. ",
            "IDs are source-hash-bound; ",
            "read_tool_output preserves them on the original snapshot. ",
            "Ordinary reads do not parse code.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn symbol_name_description() -> String {
    format!(
        concat!(
            "Unique {ITEM_LANGUAGES} item name, optionally qualified (Type::method, <Type as Trait>::method, module::Type::method, or Class.method). ",
            "PowerShell (.ps1/.psm1) names ignore case; ",
            "use Outer.Inner or Class.Member and retain scope prefixes. ",
            "Exact qualified names precede suffix matches. ",
            "Rust impl blocks use impl Type or impl Trait for Type, optionally module-qualified; ",
            "duplicate blocks remain ambiguous. ",
            "Batch known symbols and enclosing searches to avoid search-then-read calls. ",
            "No type resolution or macro expansion; ",
            "text hits are not semantic references.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn enclosing_line_description() -> String {
    format!(
        concat!(
            "One-based line in the smallest enclosing {ITEM_LANGUAGES} item. ",
            "Resolves to the item's byte range, including Rust docs/attributes or Python decorators, not necessarily whole lines. ",
            "Use a symbol or another line if ambiguous.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn search_query_description() -> String {
    format!(
        "Fixed string by default, or byte-regex pattern with regex:true; at most {ARTIFACT_SEARCH_MAX_QUERY_BYTES} UTF-8 bytes."
    )
}

fn search_regex_description() -> String {
    format!("Defaults to false; Rust byte-regex syntax without lookaround or backreferences, with (?m) needed for ^/$ line anchors. ASCII classes/case folding by default (inline Unicode flags allowed). At most {ARTIFACT_REGEX_MAX_SEARCH_BYTES} regex subject bytes. For larger snapshots up to 16 MiB, mandatory literals can select finite-width starts or windows bounded by line breaks or non-whitespace bytes within this same aggregate verification budget (4096 candidates); unsupported or dense searches fail explicitly. 1 MiB compiled/DFA limits and nesting limit 64. Non-overlapping matches; encountering a zero-width match rejects the selector. Anchors/boundaries refer to the original subject, not start_byte. Examines at most max_results+1 matches per page; match_count_complete:false makes total_matches/remaining_match_count lower bounds. Follow continuation, not the producer.")
}

fn search_enclosing_description() -> String {
    format!(
        concat!(
            "Also hydrate complete enclosing {ITEM_LANGUAGES} items for this bounded page; ",
            "defaults to false. ",
            "Continuations preserve this option. ",
            "Non-item hits retain ordinary context; ",
            "check enclosing_complete and selector errors.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn search_max_results_description() -> String {
    format!(
        "Maximum matches to index; defaults to 20 and is capped at {ARTIFACT_SEARCH_MAX_RESULTS}."
    )
}

fn search_context_lines_description() -> String {
    format!(
        "Lines of context to include in returned exact line selectors; defaults to 3 and is capped at {ARTIFACT_SEARCH_MAX_CONTEXT_LINES}."
    )
}

fn tail_lines_description() -> String {
    format!("Last LF-delimited lines; default {ARTIFACT_TAIL_DEFAULT_LINES}, cap {ARTIFACT_TAIL_MAX_LINES}. Nonempty unterminated EOF counts as a line; a final LF adds no empty line. CRLF bytes are preserved.")
}

fn tail_max_bytes_description() -> String {
    format!("Maximum suffix source bytes; default {ARTIFACT_TAIL_DEFAULT_BYTES}, cap {ARTIFACT_TAIL_MAX_BYTES}, also limited by the call's remaining max_bytes. Command logs seek to this EOF window plus at most one lookbehind byte; snapshots reuse authenticated bytes. A clipped first line is returned, with exact canonical_range and base64 for split UTF-8/binary. value reports lines_returned, first_line_partial, last_line_unterminated, requested_lines_complete and window_bytes. complete means the bounded suffix was delivered, not that all requested lines fit. child_selectors address the preceding prefix without auto-fetching it.")
}

pub(crate) fn tool_output_selector_schema() -> JsonSchema {
    selector_schema(tool_output_section_description())
}

pub(crate) fn file_selector_schema() -> JsonSchema {
    let mut schema = selector_schema(file_section_description());
    if let Some(variants) = &mut schema.one_of {
        variants.push(selector_variant(
            "symbol",
            BTreeMap::from([("name".to_string(), JsonSchema::string(Some(
                symbol_name_description(),
            )))]),
            vec!["name"],
        ));
        variants.push(selector_variant(
            "enclosing",
            BTreeMap::from([("line".to_string(), bounded_integer(1, u64::MAX,
                enclosing_line_description(),
            ))]),
            vec!["line"],
        ));
    }
    schema
}

pub(in super::super::super) fn enum_values<T: serde::Serialize>(
    values: impl IntoIterator<Item = T>,
) -> Vec<serde_json::Value> {
    values.into_iter().map(|value| serde_json::json!(value)).collect()
}

pub(super) fn selector_schema(section_help: String) -> JsonSchema {
    let mut variants = vec![
        selector_variant(
            "bytes",
            BTreeMap::from([
                (
                    "start".to_string(),
                    bounded_integer(0, u64::MAX, "Zero-based start byte.".to_string()),
                ),
                (
                    "end".to_string(),
                    bounded_integer(0, u64::MAX, "Exclusive end byte.".to_string()),
                ),
            ]),
            vec!["start", "end"],
        ),
        selector_variant(
            "lines",
            BTreeMap::from([
                (
                    "start".to_string(),
                    bounded_integer(1, u64::MAX, "One-based first line.".to_string()),
                ),
                (
                    "end".to_string(),
                    bounded_integer(1, u64::MAX, "Inclusive last line.".to_string()),
                ),
            ]),
            vec!["start", "end"],
        ),
    ];
    variants.push(selector_variant(
        "section",
        BTreeMap::from([(
            "id".to_string(),
            JsonSchema::string(Some(section_help)),
        )]),
        vec!["id"],
    ));
    variants.push(selector_variant(
        "json_pointer",
        BTreeMap::from([(
            "pointer".to_string(),
            JsonSchema::string(Some(SELECTOR_JSON_POINTER_DESCRIPTION.to_string())),
        )]),
        vec!["pointer"],
    ));
    variants.push(selector_variant(
        "structured",
        BTreeMap::from([
            ("format".into(), JsonSchema::string_enum(enum_values([Format::Json, Format::Jsonl, Format::Csv, Format::Tsv]), Some(SELECTOR_FORMAT_DESCRIPTION.into()))),
            ("fields".into(), bounded_array(JsonSchema::string(None), 0, 64, SELECTOR_FIELDS_DESCRIPTION.into())),
            ("filters".into(), bounded_array(JsonSchema::object(BTreeMap::from([
                ("pointer".into(), JsonSchema::string(Some(SELECTOR_FILTER_POINTER_DESCRIPTION.into()))),
                ("op".into(), JsonSchema::string_enum(enum_values([Operator::Eq, Operator::Ne, Operator::Lt, Operator::Le, Operator::Gt, Operator::Ge, Operator::Contains, Operator::Exists, Operator::Missing]), None)),
                ("value".into(), JsonSchema { description: Some(SELECTOR_FILTER_VALUE_DESCRIPTION.into()), ..Default::default() }),
            ]), Some(vec!["pointer".into(), "op".into()]), Some(false.into())), 0, 64, SELECTOR_FILTERS_DESCRIPTION.into())),
            ("start_row".into(), bounded_integer(1, u64::MAX, SELECTOR_START_ROW_DESCRIPTION.into())),
            ("end_row".into(), bounded_integer(1, u64::MAX, SELECTOR_END_ROW_DESCRIPTION.into())),
            ("max_rows".into(), bounded_integer(1, 1000, SELECTOR_MAX_ROWS_DESCRIPTION.into())),
            ("malformed_rows".into(), JsonSchema::string_enum(enum_values([MalformedRows::Error, MalformedRows::Skip, MalformedRows::Report]), Some(SELECTOR_MALFORMED_ROWS_DESCRIPTION.into()))),
            ("pointer".into(), JsonSchema::string(Some(SELECTOR_STRUCTURED_POINTER_DESCRIPTION.into()))),
        ]),
        vec!["format"],
    ));
    variants.push(
            selector_variant(
                "search",
                BTreeMap::from([
                    (
                        "query".to_string(),
                        JsonSchema::string(Some(search_query_description())),
                    ),
                    (
                        "regex".to_string(),
                        JsonSchema::boolean(Some(search_regex_description())),
                    ),
                    (
                        "exact_match_count".to_string(),
                        JsonSchema::boolean(Some(SELECTOR_EXACT_MATCH_COUNT_DESCRIPTION.to_string())),
                    ),
                    (
                        "case_insensitive".to_string(),
                        JsonSchema::boolean(Some(SELECTOR_CASE_INSENSITIVE_DESCRIPTION.to_string())),
                    ),
                    (
                        "enclosing".to_string(),
                        JsonSchema::boolean(Some(search_enclosing_description())),
                    ),
                    (
                        "start_byte".to_string(),
                        bounded_integer(
                            0,
                            u64::MAX,
                            SELECTOR_START_BYTE_DESCRIPTION.to_string(),
                        ),
                    ),
                    (
                        "max_results".to_string(),
                        bounded_integer(
                            1,
                            u64::MAX,
                            search_max_results_description(),
                        ),
                    ),
                    (
                        "context_lines".to_string(),
                        bounded_integer(
                            0,
                            u64::MAX,
                            search_context_lines_description(),
                        ),
                    ),
                ]),
                vec!["query"],
            )
    );
    variants.push(selector_variant(
        "tail",
        BTreeMap::from([
            ("lines".into(), bounded_integer(1, ARTIFACT_TAIL_MAX_LINES as u64,
                tail_lines_description())),
            ("max_bytes".into(), bounded_integer(1, ARTIFACT_TAIL_MAX_BYTES as u64,
                tail_max_bytes_description())),
        ]),
        vec![],
    ));
    JsonSchema::one_of(
        variants,
        Some(SELECTOR_DESCRIPTION.to_string()),
    )
}

pub(crate) fn selection_batch(selector: JsonSchema, description: String) -> JsonSchema {
    bounded_array(selector, 1, READ_TOOL_OUTPUT_MAX_SELECTORS as u64, description)
}

fn selector_variant(
    kind: &str,
    mut properties: BTreeMap<String, JsonSchema>,
    required: Vec<&str>,
) -> JsonSchema {
    properties.insert(
        "kind".to_string(),
        JsonSchema::string_enum(vec![serde_json::Value::String(kind.to_string())], None),
    );
    let mut required = required.into_iter().map(str::to_string).collect::<Vec<_>>();
    required.push("kind".to_string());
    JsonSchema::object(properties, Some(required), Some(false.into()))
}

pub(super) fn bounded_integer(minimum: u64, maximum: u64, description: String) -> JsonSchema {
    // Code-mode calls pass through JavaScript numbers, whose exact integer range ends at 2^53 - 1.
    JsonSchema {
        minimum: Some(Number::from(minimum)),
        maximum: Some(Number::from(maximum.min((1_u64 << 53) - 1))),
        ..JsonSchema::integer(Some(description))
    }
}

fn bounded_array(items: JsonSchema, minimum: u64, maximum: u64, description: String) -> JsonSchema {
    JsonSchema {
        min_items: Some(minimum),
        max_items: Some(maximum),
        ..JsonSchema::array(items, Some(description))
    }
}
