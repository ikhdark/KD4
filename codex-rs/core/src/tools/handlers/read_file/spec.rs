//! Owns the advertised contract of read_file.

use std::collections::BTreeMap;

use codex_code_mode::RAW_BYTE_RANGES_OPENING;
use codex_tool_artifacts::source::ranges::ByteEncoding;
use codex_tools::JsonSchema;
use codex_tools::SwitchNeed;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;

use crate::tools::handlers::read_tool_output_spec::ITEM_LANGUAGES;
use crate::tools::handlers::read_tool_output_spec::enum_values;
use crate::tools::handlers::read_tool_output_spec::file_selector_schema;
use crate::tools::handlers::read_tool_output_spec::search_hydration_help;
use crate::tools::handlers::read_tool_output_spec::selection_batch;

use super::budget::DEFAULT_FILE_READ_TOKEN_CEILING;
use super::MAX_FILE_MIB;

use super::arguments::ReadIntent;

mod output;

const READ_FILE_PATH_DESCRIPTION: &str =
    "File path, relative to cwd or absolute, `context:desktop` for Desktop guidance, `context:imagegen` for the configured raster workflow, `context:workflow-evidence` for diagnostic/evidence-role and metric-attribution guidance, `context:exec-reference` for the Code Mode helper and native-contract index, `context:resume-state` for a read-only durable-operation/process/artifact inventory, or the `context:unsettled-tools/<offset>` recovery_path from a resume notice. Unfiltered full-access recovery includes /work_graph: recent historical endpoint digests, discontinuities, open plan routes and /work_graph/verification for recorded runs, consumer observations and input-pin conflicts (not live approval). Resume inventory supports conjunctive resume_filter selection by parent_cell_id, call_id, artifact_id, numeric session_id or unresolved_only; selected terminal metadata remains visible. It defaults to a bounded /outstanding summary (recent_terminal_operations lists up to four latest recorded terminal handles when unfiltered; check exit, drain and artifact separately); for large inventories follow /outstanding/pages group links and /next, checking gap counts and retention_complete. Use resume_filter.occurrence from an invocation to select its exact arguments instead of a clipped or reused call_id. Pass the returned artifact_id and the needed json_pointer or structured selectors to read_tool_output, not another inventory call. Counts include omitted history; this grants no live control authority.";
const READ_FILE_ENCODING_DESCRIPTION: &str =
    "Explicit raw-byte output for filesystem bytes-only selectors at any file size. hex returns lowercase data_hex; base64 returns standard padded data_base64. No text decoding or execution. Uses bounded live ranges, not whole-file snapshots; cannot combine with revision or if_source_hash.";
const READ_FILE_REVISION_DESCRIPTION: &str =
    "Read an exact Git blob at this commit revision instead of the workspace. Path is repository-root-relative (repository selected by cwd). Resolves once to immutable commit_oid/blob_oid in git_source; reuse returned commit_oid as revision to pin later selectors, or recover the retained snapshot. All source selectors and the 8 MiB UTF-8 limit apply. No fetching, filters, text conversion or replacement objects. Historical path/URI are distinct from workspace evidence. Omit for current contents.";
const READ_FILE_IF_FILE_REVISION_DESCRIPTION: &str =
    "Opaque file_revision from a live filesystem byte-range read at any file size. Requires live filesystem selectors (bytes, lines, tail or non-enclosing literal search) and refuses changed file identity or metadata. Not a hash, snapshot, or if_source_hash freshness shortcut. Cannot combine with revision or if_source_hash.";
const READ_FILE_IF_SOURCE_HASH_DESCRIPTION: &str = concat!(
    "Previous source_sha256 (12–64 hex digits): only a hash match and complete selector resolution return unchanged:true without content or retention. ",
    "The same authorized owner reacquires and compares the whole selected representation, not just requested ranges. ",
    "Invalid, missing or partial selections keep their normal results. ",
    "Omit when you need content, including a new selection; a match does not prove prior selector coverage. ",
    "Default rendered HTML and explicit exact markup have different identities.",
);
const READ_FILE_FULL_SNAPSHOT_DESCRIPTION: &str = concat!(
    "Code Mode only, without selectors: use the bounded script payload for the first snapshot page. ",
    "Pass recovery.arguments to tools.read_tool_output for a retained remainder when provided. ",
    "Set by read_files(paths), which returns whole files: call that and check each row's file_complete.",
);
const RESUME_FILTER_PARENT_CELL_ID_DESCRIPTION: &str = "Exact originating Code Mode cell identity.";
const RESUME_FILTER_CALL_ID_DESCRIPTION: &str =
    "Exact call or parent call identity, including retired output pins.";
const RESUME_FILTER_ARTIFACT_ID_DESCRIPTION: &str = "Exact retained artifact identity.";
const RESUME_FILTER_SESSION_ID_DESCRIPTION: &str =
    "Exact numeric process session ID. Selects recorded operations and current owner observations, not a live control handle.";
const RESUME_FILTER_UNRESOLVED_ONLY_DESCRIPTION: &str =
    "Exclude durable terminal receipts and observed exits; defaults false.";

const MODULE_BROWSE_HELP: &str = concat!(
    "intent:exact reads only the named path; otherwise symbol, outline and zero-offset searches ",
    "may read another file for a missing .rs when it resolves to one declared owner. ",
    "path and resolved_path identify the source; ",
    "requested_path and module_resolution explain the substitution. ",
    "Never use a substituted snapshot as edit or proof input.",
);
const READ_FILE_NOT_FOUND_HELP: &str = concat!(
    "A settled project-document or confirmed local workspace Code Mode miss returns read_mode:not_found and source_bytes_acquired:0, not acquired source. ",
    "Continue dependent work only if it can use this exact absence.",
);

// Shared literals expand inside concat! so both projections keep their original formatting.
macro_rules! file_help {
    (intro) => { "Read a file without shell quoting. " };
    (preview) => {
        concat!(
            "Path alone returns a first page capped at about {DEFAULT_FILE_READ_TOKEN_CEILING} tokens plus continuation; ",
            "small files fit inline. ",
        )
    };
    (known_code) => {
        concat!(
            "Use lines for known ranges and tail for the end of a text snapshot. ",
            "Prefer explicit line ranges or supported symbols for known code; ",
            "do not dump whole files to locate one function",
        )
    };
    (structure) => { "Symbol, enclosing and search with enclosing:true support Rust (.rs), Python (.py), JavaScript (.js, .mjs, .cjs, .jsx), TypeScript (.ts, .mts, .cts, .tsx), and PowerShell (.ps1, .psm1)" };
    (script_selection) => { "In Code Mode explicit snapshot selections automatically span 1 MiB pages independently of the display budget. Consume the assembled result and print only needed evidence" };
    (recovery) => {
        concat!(
            "For needed snapshot ranges, pass recovery.arguments to read_tool_output when provided, ",
            "or use the returned artifact_id with the needed continuation selectors. ",
        )
    };
    (inline) => {
        concat!(
            "A complete inline read may have no retained artifact; ",
            "that is not a read failure. ",
        )
    };
}

fn selectors_description() -> String {
    format!(
        concat!(
            "Omit to read the first page; ",
            "batch known ranges here. ",
            "On text snapshots, tail selects the last lines within a byte limit; ",
            "check value.requested_lines_complete. ",
            search_hydration_help!(),
            "Search with enclosing:true adds enclosing {ITEM_LANGUAGES} items. ",
            "Other selectors: json_pointer returns a complete JSON value, ",
            "structured projects/filters JSON or JSONL rows, ",
            "{{\"kind\":\"section\",\"id\":\"outline\"}} lists items, ",
            "symbol and enclosing share its parser with qualified names (Type::method or Class.method) to disambiguate. ",
            "Oversized selections return child_selectors.",
        ),
        ITEM_LANGUAGES = ITEM_LANGUAGES,
    )
}

fn read_file_description() -> String {
    format!(
        concat!(
            file_help!(intro),
            "{READ_FILE_NOT_FOUND_HELP} ",
            "{MODULE_BROWSE_HELP} ",
            "Unsupported display text is withheld before selection: read_mode:unsupported_text returns file_bytes and classification (kind/confidence/reason, not proof of binary). ",
            "On eligible UTF-8 control-byte refusals, literal_positions reports exact non-overlapping counts and bounded original-byte offsets for requested plain literals without returning text or granting inspection credit. ",
            "A small likely-binary file may have a complete immutable artifact_id and canonical_bytes for read_tool_output byte recovery; ",
            "otherwise use the bounded 256-byte hex/base64 binary_recovery recipes only when supplied. ",
            "Invalid UTF-8 alone is unknown encoding, not proven binary; ",
            "BOM-marked UTF-16 is decoded before control-character classification. ",
            "Original-byte pages encode unsupported text as data_base64 with per-result classification applying only to that range. ",
            "UTF-8 and BOM-marked UTF-16LE/BE text snapshots are limited to {MAX_FILE_MIB} MiB for both original and decoded bytes. ",
            "UTF-16 is strictly decoded to UTF-8 without the BOM; ",
            "source_encoding names the original encoding, source_sha256 hashes original bytes including the BOM, and canonical_sha256/canonical_bytes identify the retained decoded UTF-8 snapshot. ",
            "All snapshot selectors (including bytes, search offsets, lines and structure), canonical_range and read_tool_output recovery address that decoded UTF-8 snapshot, not UTF-16 bytes or code units. ",
            "Use encoding:hex|base64 for original-byte offsets. ",
            "UTF-16 decoded acquisition does not grant original-byte source_inspection evidence or authorize codex-range edits. ",
            "Git revision reads remain UTF-8 only. ",
            "Larger current filesystem files support bounded seek reads (up to 64 KiB per raw script page), including binary or split UTF-8 via data_base64. ",
            "Live tail selects an EOF window; lines and non-enclosing literal search scan UTF-8 with a 512 MiB aggregate scan budget (file size times number of searches, minimum one pass). ",
            "These return read_mode:byte_ranges, file_bytes and file_revision, not a snapshot source_sha256 or retained snapshot. ",
            "Check each result's status, complete and search_exhausted; ",
            "file_complete can be true only when delivered original-byte ranges cover the whole file; ",
            "retained_artifact_complete stays false. ",
            "An oversized displayable path preview or live line window can return an incomplete UTF-8 prefix. ",
            "Use range_recovery.arguments with read_file for the exact remaining bytes, or pass if_file_revision with a result continuation or missing_context bytes for other pages. ",
            "An omitted search at the aggregate scan limit has its own continuation; request it separately. ",
            "With if_file_revision, changed identity/metadata refuses the page. ",
            "Without it, a file that another process is appending to is read up to its length when the read started, and grown_to_bytes is present. After any other change the read starts over on the new version; if that keeps changing, the read is refused. ",
            "This is not an immutable snapshot. ",
            "Regex, enclosing and structural selectors, host locators and Git revision reads retain the snapshot limit. ",
            file_help!(structure),
            ". ",
            "Section outline/item IDs also support explicit TOML tables (.toml ≤256 KiB, header to next header or EOF) and Markdown (.md, .markdown): headings have source-bound IDs, levels, parent IDs and exact byte ranges; ",
            "sections include descendants until the next equal/shallower heading. ",
            "Duplicate titles are distinct; ",
            "fenced code is ignored and Setext headings are recognized. ",
            "For other languages, use fixed-string search without enclosing or explicit line ranges; ",
            "unsupported structural requests are rejected. ",
            file_help!(known_code),
            ". ",
            file_help!(preview),
            "Host-owned context guidance keeps its existing delivery budget. ",
            "Default HTML outside the workspace may be rendered as text: hashes, ranges and recovery then describe that text; ",
            "use explicit selectors for exact original markup. ",
            file_help!(recovery),
            "complete describes the requested page or selectors; ",
            "file_complete describes acquired source coverage, not final script display or semantic review. ",
            file_help!(inline),
            "Explicit lines, bytes and fixed-string search selectors remain exact. ",
            file_help!(script_selection),
            ", not the entire recovered result. ",
            "Omit revision for current contents; ",
            "revision reads resolve immutable Git objects and reuse the same selectors and snapshots.",
            "\n\n",
            "{RAW_BYTE_RANGES_OPENING}of any current file size, set top-level encoding:hex or encoding:base64 with explicit zero-based half-open bytes selectors (each selector has kind, start and end). ",
            "This uses read_mode:byte_ranges, returning data_hex or data_base64 and exact canonical_range offsets, never decoded text. ",
            "Use file_revision as if_file_revision for later raw pages; ",
            "it is not a content digest or a way to bind a prefix to a text or structured snapshot. ",
            "These receipts do not have source_sha256. ",
            "A single encoded range covering the entire file also returns readback_sha256 over its original bytes; ",
            "partial ranges do not. ",
            "Automatically budgeted unencoded pages end before an incomplete UTF-8 character when a nonempty valid prefix fits. ",
            "Explicitly split slices still return exact base64. ",
            "At most 64 KiB of raw bytes per script call. ",
            "Compatible byte ranges are merged before I/O within each revision-bound delivery group, then sliced and encoded at original selector boundaries. ",
            "Live results retain selector_index (including duplicates); ",
            "merging grants no extra coverage or revision guarantee. ",
            "No execution, decompression, format detection or implicit decoding. ",
            "range_recovery preserves encoding; ",
            "use it with read_file, not read_tool_output.\n\n",
            "For normalized snapshot results, follow the results output schema rather than request position.",
        ),
        RAW_BYTE_RANGES_OPENING = RAW_BYTE_RANGES_OPENING,
        READ_FILE_NOT_FOUND_HELP = READ_FILE_NOT_FOUND_HELP,
        MODULE_BROWSE_HELP = MODULE_BROWSE_HELP,
        MAX_FILE_MIB = MAX_FILE_MIB,
        DEFAULT_FILE_READ_TOKEN_CEILING = DEFAULT_FILE_READ_TOKEN_CEILING,
    )
}

/// Eager prompt projection of the read_file contract. It is part of the logical
/// request when advertised; incremental transports can reuse the earlier prefix.
/// resolve_tool keeps the complete contract, including paging and encoding detail.
pub(crate) fn eager_read_file_description() -> String {
    format!(
        concat!(
            file_help!(intro),
            "read_files is the batch form. ",
            file_help!(preview),
            "Select lines, a symbol, a search or the tail instead of whole files. ",
            "Sample unknown data with a structured or json_pointer selector (the sections of those names) before a command processes it. ",
            "Match results[] by their echoed selector: they are not in request order. ",
            "A print without complete or status is a complete selection; file_complete tells a whole file from a part. ",
            file_help!(recovery),
            "For live pages, pass range_recovery.arguments to read_file when provided; ",
            "otherwise use the returned live continuation as a selector with the same path and file_revision as if_file_revision. ",
            "Text snapshots end at {MAX_FILE_MIB} MiB; larger files take bytes, lines, tail and literal search. ",
            "A missing file can return read_mode:not_found instead of throwing. ",
            "If requested_path differs from path, another file was read in its place: never edit or verify from it. ",
            "Languages for symbols, paging, UTF-16 and HTML: `resolve_tool(\"read_file\").section(\"details\")`; ",
            "original bytes: `section(\"raw_byte_ranges\")`; every argument: `section(\"arguments\")`.",
        ),
        DEFAULT_FILE_READ_TOKEN_CEILING = DEFAULT_FILE_READ_TOKEN_CEILING,
        MAX_FILE_MIB = MAX_FILE_MIB,
    )
}

pub(super) fn create_read_file_tool() -> ToolSpec {
    let selector = file_selector_schema();
    let output = output::read_file_output_schema(&selector);
    let selectors = selection_batch(
        selector,
        selectors_description(),
    );
    ToolSpec::Function(ResponsesApiTool {
        name: "read_file".to_string(),
        description: read_file_description(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(BTreeMap::from([
            ("path".to_string(), JsonSchema::string(Some(READ_FILE_PATH_DESCRIPTION.to_string()))),
            ("intent".to_string(), JsonSchema { enum_values: Some(enum_values(ReadIntent::ALL)), ..JsonSchema::string(Some(MODULE_BROWSE_HELP.into())) }),
            ("encoding".to_string(), JsonSchema { enum_values: Some(enum_values(ByteEncoding::ALL)), ..JsonSchema::string(Some(READ_FILE_ENCODING_DESCRIPTION.into())) }.allow_null()),
            ("revision".to_string(), JsonSchema::string(Some(READ_FILE_REVISION_DESCRIPTION.into())).allow_null()),
            ("if_file_revision".to_string(), JsonSchema::string(Some(READ_FILE_IF_FILE_REVISION_DESCRIPTION.into())).allow_null()),
            ("if_source_hash".to_string(), JsonSchema { pattern: Some("^[0-9a-fA-F]{12,64}$".into()), ..JsonSchema::string(Some(READ_FILE_IF_SOURCE_HASH_DESCRIPTION.to_string())) }.allow_null()),
            ("full_snapshot".to_string(), JsonSchema::switch(SwitchNeed::HostSet, Some(READ_FILE_FULL_SNAPSHOT_DESCRIPTION.into()))),
            ("resume_filter".to_string(), JsonSchema::object(BTreeMap::from([
                ("parent_cell_id".into(), JsonSchema::string(Some(RESUME_FILTER_PARENT_CELL_ID_DESCRIPTION.into()))),
                ("call_id".into(), JsonSchema::string(Some(RESUME_FILTER_CALL_ID_DESCRIPTION.into()))),
                ("occurrence".into(), JsonSchema::object(BTreeMap::from([
                    ("rollout_item_index".into(), JsonSchema { minimum: Some(0.into()), ..JsonSchema::integer(None) }),
                    ("sha256".into(), JsonSchema { pattern: Some("^[0-9a-f]{64}$".into()), ..JsonSchema::string(None) }),
                ]), Some(vec!["rollout_item_index".into(), "sha256".into()]), Some(false.into()))),
                ("artifact_id".into(), JsonSchema::string(Some(RESUME_FILTER_ARTIFACT_ID_DESCRIPTION.into()))),
                ("session_id".into(), JsonSchema { minimum: Some(0.into()), maximum: Some(u64::from(u32::MAX).into()), ..JsonSchema::integer(Some(RESUME_FILTER_SESSION_ID_DESCRIPTION.into())) }),
                ("unresolved_only".into(), JsonSchema::switch(SwitchNeed::Scope, Some(RESUME_FILTER_UNRESOLVED_ONLY_DESCRIPTION.into()))),
            ]), None, Some(false.into())).allow_null()),
            ("selectors".to_string(), selectors.allow_null()),
        ]), Some(vec!["path".to_string()]), Some(false.into())),
        output_schema: Some(output.into()),
    })
}
