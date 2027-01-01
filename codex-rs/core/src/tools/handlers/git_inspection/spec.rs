//! Input and output contracts for one bounded Git comparison.

use std::collections::BTreeMap;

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
    "Commit revision, resolved once; default HEAD, required for revisions. For a branch the comparison starts where the other side left it; merge_base_selection then holds the branch. Also a range: main..topic or main...topic.";
const GIT_DIFF_HEAD_DESCRIPTION: &str =
    "Commit revision to compare with base instead of the working tree, resolved once.";
const GIT_DIFF_PATHS_DESCRIPTION: &str =
    "Literal, case-sensitive file/directory paths; omitted means all changes. Paths matching nothing at either endpoint are listed in unmatched_paths.";
const GIT_DIFF_COMPARISON_DESCRIPTION: &str =
    "Decided by base and head when omitted. all: base to working tree, with staged, unstaged and untracked changes; staged: HEAD (or unborn empty tree) to live index; unstaged: live index to working tree; revisions: base to head commit trees.";
const GIT_DIFF_USE_MERGE_BASE_DESCRIPTION: &str =
    "Decided by base when omitted: true for a branch, unless it has no sole merge base. true requires the sole common ancestor, from, and refuses shallow, unrelated, ambiguous or unavailable ancestry; false compares base itself.";
const GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION: &str =
    "Default false. For revisions and with paths, detect renames across the full captured diff before selecting literal old or new endpoints. Full capture limits still apply; displayed totals describe selected files.";
const GIT_DIFF_DESCRIPTION: &str = concat!(
    "Inspect one Git comparison. {} shows everything that changed since HEAD: staged, unstaged and untracked. ",
    "files contains raw status, old_path, new_path, modes, OIDs, similarity, binary flags and line counts. ",
    "patch and patch_truncated are top-level fields, not per-file fields. ",
    "Working-tree blob IDs identify captured normalized content, not stored/recoverable objects or current raw bytes. ",
    "diff_sha256 binds the full capture even when returned patch/files are truncated. ",
    "A metadata_only capture has null total_patch_bytes and patch_truncated. ",
    "Coverage is only changed lines with 3 lines of context, never complete behavioral review or read_file history/retention credit. ",
    "Only the comparison all includes untracked files; untracked_omitted lists those beyond 1000 files or 2 MiB. ",
    "Mutable index/working-tree endpoints are observations, not coherent snapshots or content identities; raw all-zero OIDs mean unavailable. ",
    "Working-tree comparisons cover checked-out submodule commits, not dirty submodule work trees. ",
    "Patch data is an exact prefix, UTF-8 where possible or hex to preserve non-UTF-8 bytes. ",
    "Full selected totals remain separate from explicit file/patch truncation; bounded stderr warnings keep their start and end, including Git's rename-limit diagnostics, and mark omitted bytes. ",
    "Rename detection uses 50% similarity and a 1000-candidate limit. ",
    "Git's built-in EOL/encoding normalization is preserved, but configured clean/process filters, external diff and textconv are disabled. ",
    "No fetches or repository writes. ",
    "Unsupported/missing history, conflicts, non-UTF-8 paths, timeout or capture above 8 MiB fail explicitly, never as no changes. ",
    "Retention recovers the exact returned observation, not bytes or records beyond the requested capture limits; capture_limit_guidance names a way around the largest ones.",
);
const GIT_DIFF_MAX_PATCH_BYTES_DESCRIPTION: &str =
    "Omit it: the default is the maximum. Hex patches carry half as many raw bytes. 0 captures metadata only. A truncated patch is an exact prefix and may end mid-hunk.";
const GIT_DIFF_MAX_FILES_DESCRIPTION: &str =
    "File records returned. Omit it: the default is the maximum. Totals cover the full selected endpoint diff, even if records/patch are truncated.";

pub(super) fn create_git_inspection_tool() -> ToolSpec {
    let bounded = |minimum: u64, maximum: usize, description: &str| JsonSchema {
        minimum: Some(minimum.into()),
        maximum: Some((maximum as u64).into()),
        ..JsonSchema::integer(Some(description.into()))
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
        ("max_patch_bytes".into(), bounded(0, MAX_PATCH_BYTES, GIT_DIFF_MAX_PATCH_BYTES_DESCRIPTION)),
        ("max_files".into(), bounded(1, MAX_INSPECTION_ENTRIES, GIT_DIFF_MAX_FILES_DESCRIPTION)),
        ("use_merge_base".into(), JsonSchema::switch(SwitchNeed::Scope, Some(GIT_DIFF_USE_MERGE_BASE_DESCRIPTION.into()))),
        ("select_after_renames".into(), JsonSchema::switch(SwitchNeed::Scope, Some(GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION.into()))),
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
        "untracked_included":boolean,"untracked_omitted":strings,"coherent_snapshot_verified":boolean,
        "total_files":integer,"files":{"type":"array","items":file},"files_truncated":boolean,
        "additions":integer,"deletions":integer,"binary_files":integer,"patch":string,
        "patch_encoding":{"type":"string","enum":PatchEncoding::ALL},
        "total_patch_bytes":{"type":["integer","null"],"minimum":0},
        "returned_patch_bytes":integer,"patch_truncated":{"type":["boolean","null"]},"warnings":string,
        "capture_kind":{"const":"metadata_only"},
        "diff_sha256":string},
        "required":["environment_id","repository_root","comparison","from","to","paths","unmatched_paths","git_args","filter_policy","untracked_included","coherent_snapshot_verified","total_files","files","files_truncated","additions","deletions","binary_files","patch","patch_encoding","total_patch_bytes","returned_patch_bytes","patch_truncated","warnings","diff_sha256"]});
    diff["properties"]["merge_base_selection"] = json!({
        "type":"object","additionalProperties":false,"properties":{"requested_base":endpoint},
        "required":["requested_base"]
    });
    diff
}
