//! Input and output contracts for one bounded Git comparison.

use std::collections::BTreeMap;

use codex_git_utils::DEFAULT_DIFF_FILES;
use codex_git_utils::DEFAULT_DIFF_PATCH_BYTES;
use codex_git_utils::DiffComparison;
use codex_git_utils::MAX_DIFF_PATHS;
use codex_git_utils::MAX_INSPECTION_ENTRIES;
use codex_git_utils::MAX_PATCH_BYTES;
use codex_git_utils::PatchEncoding;
use codex_tools::JsonSchema;
use codex_tools::SwitchNeed;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

const GIT_DIFF_BASE_DESCRIPTION: &str =
    "Base commit revision, resolved once to an immutable commit/tree; required for revision comparisons.";
const GIT_DIFF_HEAD_DESCRIPTION: &str =
    "Head commit revision, resolved once; by default the diff is base tree to head tree.";
const GIT_DIFF_PATHS_DESCRIPTION: &str =
    "Literal, case-sensitive repository-root-relative file/directory paths; omitted means all changes. Paths matching nothing at either endpoint are listed in unmatched_paths.";
const GIT_DIFF_COMPARISON_DESCRIPTION: &str =
    "Default all: HEAD (or unborn empty tree) to working tree, staged, unstaged and untracked together; revisions if base and head are given. staged: HEAD to live index; unstaged: live index to working tree.";
const GIT_DIFF_USE_MERGE_BASE_DESCRIPTION: &str =
    "Default false. For revisions, compare the sole common ancestor tree to the captured head tree. Returns the original requested base as merge_base_selection.requested_base; from identifies the ancestor. Shallow, unrelated, ambiguous or unavailable ancestry is refused; no fetches.";
const GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION: &str =
    "Default false. For revisions and with paths, detect renames across the full captured diff before selecting literal old or new endpoints. Full capture limits still apply; displayed totals and source ranges describe selected files.";
const GIT_DIFF_CONTEXT_LINES_DESCRIPTION: &str =
    "Surrounding lines per hunk side; default 3. An explicitly requested patch uses the same context.";
const GIT_DIFF_SOURCE_RANGE_MAX_BYTES_DESCRIPTION: &str =
    "Maximum combined old/new source text bytes; default 16384. Whole hunks only, at most 1000 returned; omitted ranges remain explicitly incomplete. Independent of max_patch_bytes.";
const GIT_DIFF_IF_DIFF_SHA256_DESCRIPTION: &str =
    "Optional diff_sha256 from a previous patch-bearing inspect_git/diff with identical paths/context. Metadata-only identities cannot guard source ranges. Refuse stale coordinates if any captured content, endpoint commit or metadata differs. Omit only when requesting newly resolved hunks rather than reusing prior coordinates.";
const GIT_DIFF_DESCRIPTION: &str = concat!(
    "Inspect one Git comparison: by default everything that differs from HEAD, otherwise staged, unstaged, or two immutable revisions. ",
    "files contains raw status, old_path, new_path, modes, OIDs, similarity, binary flags and line counts. ",
    "patch and patch_truncated are top-level fields, not per-file fields. ",
    "Optional source_ranges resolves hunks into exact old/new source text and line ranges with configurable context from the SAME Git capture, binding each side to its path/mode/blob OID, including deletions and renames. ",
    "Zero line_count denotes an anchor, not a source line. ",
    "Working-tree blob IDs identify captured normalized content, not stored/recoverable objects or current raw bytes. ",
    "diff_sha256 binds the full capture even when returned patch/files are truncated. ",
    "A metadata_only capture has null total_patch_bytes and patch_truncated and cannot guard source ranges. ",
    "Use source_ranges.if_diff_sha256 with matching paths/context and a patch-bearing capture to reject stale coordinates. ",
    "Binary/non-UTF-8/non-regular source ranges remain explicitly unavailable; pure renames/mode changes have no source hunks. ",
    "Coverage is only changed lines with context, never complete behavioral review or read_file history/retention credit. ",
    "Only the default includes untracked files. ",
    "Mutable index/working-tree endpoints are observations, not coherent snapshots or content identities; raw all-zero OIDs mean unavailable. ",
    "Working-tree comparisons cover checked-out submodule commits, not dirty submodule work trees. ",
    "Patch data is an exact prefix, UTF-8 where possible or hex to preserve non-UTF-8 bytes. ",
    "Full selected totals remain separate from explicit file/patch truncation; bounded stderr warnings keep their start and end, including Git's rename-limit diagnostics, and mark omitted bytes. ",
    "Rename detection uses 50% similarity and a 1000-candidate limit. ",
    "Git's built-in EOL/encoding normalization is preserved, but configured clean/process filters, external diff and textconv are disabled. ",
    "No fetches or repository writes. ",
    "Unsupported/missing history, conflicts, non-UTF-8 paths, timeout or capture above 8 MiB fail explicitly, never as no changes. ",
    "Retention recovers the exact returned observation, not bytes or records beyond the requested capture limits; capture_limit_guidance identifies alternatives for truncated observations.",
);

fn max_patch_bytes_description(default_patch: impl std::fmt::Display) -> String {
    format!("Maximum returned patch text bytes; default {default_patch}, or 0 with source_ranges. Hex patches carry half as many raw bytes. 0 does not return a patch; without source_ranges it captures metadata only. A truncated patch is an exact prefix and may end mid-hunk.")
}

fn max_files_description(default_files: impl std::fmt::Display) -> String {
    format!("Maximum file records returned; default {default_files}. Totals cover the full selected endpoint diff, even if records/patch are truncated.")
}

pub(super) fn create_git_inspection_tool() -> ToolSpec {
    let bounded = |minimum: u64, maximum: usize, description: String| JsonSchema {
        minimum: Some(minimum.into()),
        maximum: Some((maximum as u64).into()),
        ..JsonSchema::integer(Some(description))
    };
    let properties = BTreeMap::from([
        ("comparison".into(), JsonSchema::string_enum(
            DiffComparison::ALL.map(|value| json!(value)).into(),
            Some(GIT_DIFF_COMPARISON_DESCRIPTION.into()),
        )),
        ("base".to_string(), JsonSchema::string(Some(GIT_DIFF_BASE_DESCRIPTION.into()))),
        ("head".to_string(), JsonSchema::string(Some(GIT_DIFF_HEAD_DESCRIPTION.into()))),
        ("paths".to_string(), JsonSchema {
            max_items: Some(MAX_DIFF_PATHS as u64),
            ..JsonSchema::array(JsonSchema::string(None), Some(GIT_DIFF_PATHS_DESCRIPTION.into()))
        }),
        ("max_patch_bytes".into(), bounded(0, MAX_PATCH_BYTES, max_patch_bytes_description(DEFAULT_DIFF_PATCH_BYTES))),
        ("max_files".into(), bounded(1, MAX_INSPECTION_ENTRIES, max_files_description(DEFAULT_DIFF_FILES))),
        ("use_merge_base".into(), JsonSchema::switch(SwitchNeed::Scope, Some(GIT_DIFF_USE_MERGE_BASE_DESCRIPTION.into()))),
        ("select_after_renames".into(), JsonSchema::switch(SwitchNeed::Scope, Some(GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION.into()))),
        ("source_ranges".into(), JsonSchema::object(BTreeMap::from([
            ("context_lines".into(), bounded(0, 100, GIT_DIFF_CONTEXT_LINES_DESCRIPTION.into())),
            ("max_bytes".into(), bounded(0, MAX_PATCH_BYTES, GIT_DIFF_SOURCE_RANGE_MAX_BYTES_DESCRIPTION.into())),
            ("if_diff_sha256".into(), JsonSchema::string(Some(GIT_DIFF_IF_DIFF_SHA256_DESCRIPTION.into()))),
        ]), None, Some(false.into()))),
    ]);
    ToolSpec::Function(ResponsesApiTool {
        name: "git_diff".into(),
        description: GIT_DIFF_DESCRIPTION.into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, None, Some(false.into())),
        output_schema: Some(crate::tools::context::exact_or_retained_output_schema(
            output_schema(),
        ).into()),
    })
}

fn output_schema() -> serde_json::Value {
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let integer = json!({"type":"integer","minimum":0});
    let strings = json!({"type":"array","items":string});
    let nullable_string = json!({"type":["string","null"]});
    let endpoint = json!({"type":"object","additionalProperties":false,
        "properties":{"kind":string,"revision":nullable_string,"commit_oid":nullable_string,"tree_oid":nullable_string},
        "required":["kind","revision","commit_oid","tree_oid"]});
    let file = json!({"type":"object","additionalProperties":false,"properties":{
        "status":string,"old_path":string,"new_path":string,"old_mode":string,"new_mode":string,
        "old_oid":string,"new_oid":string,"similarity_percent":{"type":["integer","null"]},
        "binary":boolean,"additions":{"type":["integer","null"]},"deletions":{"type":["integer","null"]}},
        "required":["status","old_path","new_path","old_mode","new_mode","old_oid","new_oid","similarity_percent","binary","additions","deletions"]});
    let mut diff = json!({"type":"object","additionalProperties":false,"properties":{
        "environment_id":string,"capture_limit_guidance":strings,"repository_root":string,"comparison":{"type":"string","enum":DiffComparison::ALL},
        "from":endpoint,"to":endpoint,"paths":strings,"unmatched_paths":strings,"git_args":strings,"filter_policy":string,"path_selection":{"type":"string","enum":["post_rename"]},
        "untracked_included":boolean,"coherent_snapshot_verified":boolean,
        "total_files":integer,"files":{"type":"array","items":file},"files_truncated":boolean,
        "additions":integer,"deletions":integer,"binary_files":integer,"patch":string,
        "patch_encoding":{"type":"string","enum":PatchEncoding::ALL},
        "total_patch_bytes":{"type":["integer","null"],"minimum":0},
        "returned_patch_bytes":integer,"patch_truncated":{"type":["boolean","null"]},"warnings":string,
        "capture_kind":{"const":"metadata_only"},
        "diff_sha256":string},
        "required":["environment_id","repository_root","comparison","from","to","paths","unmatched_paths","git_args","filter_policy","untracked_included","coherent_snapshot_verified","total_files","files","files_truncated","additions","deletions","binary_files","patch","patch_encoding","total_patch_bytes","returned_patch_bytes","patch_truncated","warnings","diff_sha256"]});
    let side = json!({"type":"object","additionalProperties":false,"properties":{
        "path":string,"mode":string,"blob_oid":nullable_string,"present":boolean},
        "required":["path","mode","blob_oid","present"]});
    let source_range = json!({"type":"object","additionalProperties":false,"properties":{
        "start_line":integer,"line_count":integer,"text":string},
        "required":["start_line","line_count","text"]});
    diff["properties"]["source_ranges"] = json!({"type":"object","additionalProperties":false,"properties":{
        "coverage":{"const":"changed_lines_with_context"},"behavioral_review_complete":{"const":false},
        "coordinate_space":{"const":"git_blob_lines_after_builtin_normalization"},
        "context_lines":integer,"files_truncated":boolean,"ranges_complete":boolean,"returned_source_bytes":integer,
        "files":{"type":"array","items":{"type":"object","additionalProperties":false,"properties":{
            "old":side,"new":side,"total_hunks":integer,"ranges_complete":boolean,
            "unavailable_reason":nullable_string,
            "hunks":{"type":"array","items":{"type":"object","additionalProperties":false,
                "properties":{"old":source_range,"new":source_range},"required":["old","new"]}}},
            "required":["old","new","hunks","total_hunks","ranges_complete","unavailable_reason"]}}},
        "required":["coverage","behavioral_review_complete","coordinate_space","context_lines","files","files_truncated","ranges_complete","returned_source_bytes"]});
    diff["properties"]["merge_base_selection"] = json!({
        "type":"object","additionalProperties":false,"properties":{"requested_base":endpoint},
        "required":["requested_base"]
    });
    diff
}
