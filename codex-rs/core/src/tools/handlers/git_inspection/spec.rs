use std::collections::BTreeMap;

use codex_git_utils::{DiffComparison, LiteralDirection, PatchEncoding, RangeTraversal};
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

use super::DEFAULT_MAX_COMMITS;
use super::LayerEncoding;
use super::default_limits;

const GIT_DIFF_BASE_DESCRIPTION: &str =
    "Base commit revision, resolved once to an immutable commit/tree; required for revision comparisons.";
const GIT_DIFF_HEAD_DESCRIPTION: &str =
    "Head commit revision, resolved once; by default the diff is base tree to head tree.";
const GIT_DIFF_PATHS_DESCRIPTION: &str =
    "Literal, case-sensitive repository-root-relative file/directory paths; omitted means all tracked changes. Paths matching nothing at either endpoint are listed in unmatched_paths. For ranges, limits endpoint diff only, never commit selection.";
const GIT_DIFF_TRAVERSAL_DESCRIPTION: &str =
    "Default all_parents. History only: selects base..head reachability traversal; merges included once, no per-commit diffs/statistics are summed.";
const GIT_DIFF_COMPARISON_DESCRIPTION: &str =
    "Required. staged: captured HEAD (or unborn empty tree) to live index; unstaged: live index to working tree; revisions: explicit base/head commit trees. Never combines staged and unstaged.";
const GIT_DIFF_LITERAL_HISTORY_DESCRIPTION: &str =
    "Opt-in Git text patch history for one case-sensitive literal of 1–256 UTF-8 bytes, no CR/LF/NUL. Requires comparison:revisions, head and 1–64 literal paths, without base or diff/history options other than max_commits (1–100, default 50). Counts added and deleted matching lines, not occurrences or context. Uses Git path-limited history, no merge diffs or rename following; refuses ambiguous or shallow history.";
const GIT_DIFF_INCLUDE_HISTORY_DESCRIPTION: &str =
    "Default false. With comparison:revisions and explicit base/head, also summarize base..head commits, ancestry/merge bases and shallow-history uncertainty. Returns the commit-range result with endpoint_diff separate from reachability history; paths limit only that diff. Enables traversal/max_commits, excludes source_ranges, and defaults max_patch_bytes/max_files to 8192/30 instead of 16384/50. Reversions can have commits but no endpoint changes; statistics are never summed across commits.";
const GIT_DIFF_USE_MERGE_BASE_DESCRIPTION: &str =
    "Default false. For revisions without include_history, compare the sole common ancestor tree to the captured head tree. Returns the original requested base as merge_base_selection.requested_base; from identifies the ancestor. Shallow, unrelated, ambiguous or unavailable ancestry is refused; no fetches.";
const GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION: &str =
    "Default false. For revisions without include_history and with paths, detect renames across the full captured diff before selecting literal old or new endpoints. Full capture limits still apply; displayed totals and source ranges describe selected files.";
const GIT_DIFF_CONTEXT_LINES_DESCRIPTION: &str =
    "Surrounding lines per hunk side; default 3. An explicitly requested patch uses the same context.";
const GIT_DIFF_SOURCE_RANGE_MAX_BYTES_DESCRIPTION: &str =
    "Maximum combined old/new source text bytes; default 16384. Whole hunks only, at most 1000 returned; omitted ranges remain explicitly incomplete. Independent of max_patch_bytes.";
const GIT_DIFF_IF_DIFF_SHA256_DESCRIPTION: &str =
    "Optional diff_sha256 from a previous patch-bearing inspect_git/diff with identical paths/context. Metadata-only identities cannot guard source ranges. Refuse stale coordinates if any captured content, endpoint commit or metadata differs. Omit only when requesting newly resolved hunks rather than reusing prior coordinates.";
const GIT_DIFF_LAYER_VIEW_DESCRIPTION: &str =
    "Default false. Opt in to the exact file layer observation using comparison:staged and one paths entry instead of diff options. Returns exact UTF-8 text or hex and SHA-256 as read (including CRLF); committed and index layers include Git OID/mode. Missing layers are null. Regular files only, up to 4096 bytes per layer. Non-atomic; observation checks may refuse detected changes. Git administrative/nested paths and unmerged entries are refused.";
const GIT_DIFF_LAYER_ENCODING_DESCRIPTION: &str =
    "Layer view only. Default utf8_or_hex: data_encoding identifies lossless data_utf8 or data_hex. Request hex to keep data_hex for all layers.";
const GIT_DIFF_COMPACT_LAYER_CONTENTS_DESCRIPTION: &str =
    "Layer view only. Default false. Put each exact body once in layer_contents; each non-null layer links to its body with a zero-based content_index and retains its own identity and byte count. layer_encoding still controls body encoding.";
const GIT_DIFF_IF_LAYER_SHA256_DESCRIPTION: &str =
    "Optional observation_sha256 from a prior layer_view of the same exact path. Refuse a changed observation; this is not an atomic snapshot token.";
const GIT_DIFF_PURPOSE: &str =
    "Inspect one explicit Git comparison: staged, unstaged, or two immutable revisions. For staged with exactly one literal path, layer_view:true is a separate non-atomic observation of committed, index and raw worktree contents, including untracked or missing layers. For revisions, use_merge_base:true selects the sole common ancestor instead of the supplied base as the left diff endpoint; it cannot be combined with include_history. For revisions, include_history:true also returns the base..head commit-range summary with endpoint_diff separate from commit history; traversal/max_commits apply only to history. Otherwise optional source_ranges resolves hunks into exact old/new source text and line ranges with configurable context from the SAME Git capture, binding each side to its path/mode/blob OID, including deletions and renames. Zero line_count denotes an anchor, not a source line. Working-tree blob IDs identify captured normalized content, not stored/recoverable objects or current raw bytes. diff_sha256 binds the full capture even when returned patch/files are truncated. A metadata_only capture has null total_patch_bytes and patch_truncated and cannot guard source ranges. Use source_ranges.if_diff_sha256 with matching paths/context and a patch-bearing capture to reject stale coordinates. Binary/non-UTF-8/non-regular source ranges remain explicitly unavailable; pure renames/mode changes have no source hunks. Coverage is only changed lines with context, never complete behavioral review or read_file history/retention credit. Returns comparison endpoints, status/modes/raw OIDs, rename similarity, binary flags and exact Git patch hunks; never reconstructs diffs from turn patch tracking.";

fn max_patch_bytes_description(default_patch: impl std::fmt::Display) -> String {
    format!("Maximum returned patch text bytes; default {default_patch}, or 0 with source_ranges. Hex patches carry half as many raw bytes. 0 does not return a patch; without source_ranges it captures metadata only. A truncated patch is an exact prefix and may end mid-hunk.")
}

fn max_files_description(default_files: impl std::fmt::Display) -> String {
    format!("Maximum file records returned; default {default_files}. Totals cover the full selected endpoint diff, even if records/patch are truncated.")
}

fn max_commits_description() -> String {
    format!("History only: maximum topologically ordered commit records returned; default {DEFAULT_MAX_COMMITS}. total_commits is separate.")
}

fn git_diff_description(purpose: impl std::fmt::Display) -> String {
    format!(
        "{purpose} Ordinary diffs exclude untracked files. Mutable index/working-tree endpoints are observations, not coherent snapshots or content identities; raw all-zero OIDs mean unavailable. Unstaged comparisons cover checked-out submodule commits, not dirty submodule work trees. Patch data is an exact prefix, UTF-8 where possible or hex to preserve non-UTF-8 bytes. Full selected totals remain separate from explicit file/patch/commit truncation; bounded stderr warnings keep their start and end, including Git's rename-limit diagnostics, and mark omitted bytes. Rename detection uses 50% similarity and a 1000-candidate limit. Git's built-in EOL/encoding normalization is preserved, but configured clean/process filters, external diff and textconv are disabled. Local full-disk-read environments only. No fetches or repository writes. Unsupported/missing history, conflicts, non-UTF-8 paths, timeout or capture above 8 MiB fail explicitly, never as no changes. An oversized direct result returns a retained output receipt. Retention recovers the exact returned observation, not bytes or records beyond the requested capture limits; capture_limit_guidance identifies alternatives for truncated observations."
    )
}

pub(super) fn create_git_inspection_tool() -> ToolSpec {
    let (default_patch, default_files) = default_limits(false);
    let bounded = |minimum: i32, maximum: i32, description: String| JsonSchema {
        minimum: Some(minimum.into()),
        maximum: Some(maximum.into()),
        ..JsonSchema::integer(Some(description))
    };
    let mut properties = BTreeMap::from([
        ("base".to_string(), JsonSchema::string(Some(GIT_DIFF_BASE_DESCRIPTION.into()))),
        ("head".to_string(), JsonSchema::string(Some(GIT_DIFF_HEAD_DESCRIPTION.into()))),
        ("paths".to_string(), JsonSchema {
            max_items: Some(64),
            ..JsonSchema::array(JsonSchema::string(None), Some(GIT_DIFF_PATHS_DESCRIPTION.into()))
        }),
        ("max_patch_bytes".to_string(), bounded(0, 131_072, max_patch_bytes_description(default_patch))),
        ("max_files".to_string(), bounded(1, 1000, max_files_description(default_files))),
    ]);
    properties.insert("traversal".to_string(), JsonSchema::string_enum(RangeTraversal::ALL.map(|value| json!(value)).into(), Some(GIT_DIFF_TRAVERSAL_DESCRIPTION.into())));
    properties.insert("max_commits".to_string(), bounded(1, 1000, max_commits_description()));
    properties.insert("comparison".to_string(), JsonSchema::string_enum(DiffComparison::ALL.map(|value| json!(value)).into(), Some(GIT_DIFF_COMPARISON_DESCRIPTION.into())));
    properties.insert("literal_history".to_string(), JsonSchema::string(Some(GIT_DIFF_LITERAL_HISTORY_DESCRIPTION.into())));
    properties.insert("include_history".to_string(), JsonSchema::boolean(Some(GIT_DIFF_INCLUDE_HISTORY_DESCRIPTION.into())));
    properties.insert("use_merge_base".to_string(), JsonSchema::boolean(Some(GIT_DIFF_USE_MERGE_BASE_DESCRIPTION.into())));
    properties.insert("select_after_renames".to_string(), JsonSchema::boolean(Some(GIT_DIFF_SELECT_AFTER_RENAMES_DESCRIPTION.into())));
    properties.insert("source_ranges".to_string(), JsonSchema::object(BTreeMap::from([
        ("context_lines".into(), bounded(0, 100, GIT_DIFF_CONTEXT_LINES_DESCRIPTION.into())),
        ("max_bytes".into(), bounded(0, 131_072, GIT_DIFF_SOURCE_RANGE_MAX_BYTES_DESCRIPTION.into())),
        ("if_diff_sha256".into(), JsonSchema::string(Some(GIT_DIFF_IF_DIFF_SHA256_DESCRIPTION.into()))),
    ]), None, Some(false.into())));
    properties.insert("layer_view".into(), JsonSchema::boolean(Some(GIT_DIFF_LAYER_VIEW_DESCRIPTION.into())));
    properties.insert("layer_encoding".into(), JsonSchema::string_enum(vec![json!(LayerEncoding::Utf8OrHex), json!(LayerEncoding::Hex)], Some(GIT_DIFF_LAYER_ENCODING_DESCRIPTION.into())));
    properties.insert("compact_layer_contents".into(), JsonSchema::boolean(Some(GIT_DIFF_COMPACT_LAYER_CONTENTS_DESCRIPTION.into())));
    properties.insert("if_layer_sha256".into(), JsonSchema::string(Some(GIT_DIFF_IF_LAYER_SHA256_DESCRIPTION.into())));
    let purpose = GIT_DIFF_PURPOSE;
    ToolSpec::Function(ResponsesApiTool {
        name: "git_diff".into(),
        description: git_diff_description(purpose),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["comparison".into()]), Some(false.into())),
        output_schema: Some(crate::tools::context::exact_or_retained_output_schema(
            json!({"oneOf": [output_schema(false), output_schema(true), layer_output_schema(), literal_history_schema()]}),
        ).into()),
    })
}

fn layer_output_schema() -> serde_json::Value {
    let string = json!({"type":"string"});
    let payload = json!({"type":"object","additionalProperties":false,"properties":{
        "data_encoding":{"type":"string","enum":PatchEncoding::ALL},
        "data_hex":string,"data_utf8":string
    },"required":["data_encoding"],"oneOf":[
        {"properties":{"data_encoding":{"const":PatchEncoding::Utf8},"data_hex":false},"required":["data_utf8"]},
        {"properties":{"data_encoding":{"const":PatchEncoding::Hex},"data_utf8":false},"required":["data_hex"]}
    ]});
    let layer = |blob, compact| {
        let mut layer = if compact {
            json!({"type":"object","additionalProperties":false,"properties":{
                "content_index":{"type":"integer","minimum":0,"maximum":2}
            },"required":["content_index"]})
        } else {
            payload.clone()
        };
        let properties = &mut layer["properties"];
        properties["bytes"] = json!({"type":"integer","minimum":0,"maximum":4096});
        properties["sha256"] = string.clone();
        if blob {
            properties["mode"] = string.clone();
            properties["oid"] = string.clone();
        }
        if let Some(required) = layer["required"].as_array_mut() {
            required.extend([json!("bytes"), json!("sha256")]);
            if blob {
                required.extend([json!("mode"), json!("oid")]);
            }
        }
        json!({"anyOf":[{"type":"null"},layer]})
    };
    let format = |compact| {
        let mut schema = json!({"type":"object","additionalProperties":false,"properties":{
            "repository_root":string,"path":string,"commit_oid":string,"observation_sha256":string,
            "atomic_snapshot":{"const":false},"committed":layer(true, compact),
            "index":layer(true, compact),"environment_id":string,"worktree":layer(false, compact)},
            "required":["repository_root","path","commit_oid","observation_sha256","atomic_snapshot",
                "committed","index","environment_id","worktree"]});
        if compact {
            schema["properties"]["layer_contents"] = json!({"type":"array","maxItems":3,"items":payload});
            if let Some(required) = schema["required"].as_array_mut() {
                required.push(json!("layer_contents"));
            }
        }
        schema
    };
    json!({"oneOf":[format(false), format(true)]})
}

fn literal_history_schema() -> serde_json::Value {
    let string = json!({"type":"string"});
    let count = json!({"type":"integer","minimum":0});
    json!({"type":"object","additionalProperties":false,"properties":{
        "environment_id":string,"head_commit_oid":string,"literal":string,
        "paths":{"type":"array","items":string},"capture_limit_guidance":{"type":"array","items":string},
        "commits_truncated":{"type":"boolean"},
        "commits":{"type":"array","items":{"type":"object","additionalProperties":false,
            "properties":{"commit_oid":string,"added_matching_lines":count,"removed_matching_lines":count,
                "direction":{"type":"string","enum":LiteralDirection::ALL}},
            "required":["commit_oid","added_matching_lines","removed_matching_lines","direction"]}}},
        "required":["environment_id","head_commit_oid","literal","paths","commits","commits_truncated"]})
}

fn output_schema(range: bool) -> serde_json::Value {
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
        "repository_root":string,"comparison":{"type":"string","enum":DiffComparison::ALL},
        "from":endpoint,"to":endpoint,"paths":strings,"unmatched_paths":strings,"git_args":strings,"filter_policy":string,"path_selection":{"type":"string","enum":["post_rename"]},
        "untracked_included":boolean,"coherent_snapshot_verified":boolean,
        "total_files":integer,"files":{"type":"array","items":file},"files_truncated":boolean,
        "additions":integer,"deletions":integer,"binary_files":integer,"patch":string,
        "patch_encoding":{"type":"string","enum":PatchEncoding::ALL},
        "total_patch_bytes":{"type":["integer","null"],"minimum":0},
        "returned_patch_bytes":integer,"patch_truncated":{"type":["boolean","null"]},"warnings":string,
        "capture_kind":{"const":"metadata_only"},
        "diff_sha256":string},
        "required":["repository_root","comparison","from","to","paths","unmatched_paths","git_args","filter_policy","untracked_included","coherent_snapshot_verified","total_files","files","files_truncated","additions","deletions","binary_files","patch","patch_encoding","total_patch_bytes","returned_patch_bytes","patch_truncated","warnings","diff_sha256"]});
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
    if !range {
        diff["properties"]["merge_base_selection"] = json!({
            "type":"object","additionalProperties":false,"properties":{"requested_base":endpoint},
            "required":["requested_base"]
        });
        diff["properties"]["environment_id"] = string.clone();
        diff["properties"]["capture_limit_guidance"] = json!({"type":"array","items":string});
        if let Some(required) = diff["required"].as_array_mut() {
            required.push(json!("environment_id"));
        }
        return diff;
    }
    json!({"type":"object","additionalProperties":false,"properties":{
        "environment_id":string,"endpoint_diff":diff,"capture_limit_guidance":strings,
        "traversal":{"type":"string","enum":RangeTraversal::ALL},
        "selection":string,"merge_handling":string,"merge_bases":strings,
        "base_is_ancestor":{"type":["boolean","null"]},"head_is_ancestor":{"type":["boolean","null"]},
        "history_complete":boolean,"total_commits":integer,"commits_truncated":boolean,"statistics_scope":string,
        "commits":{"type":"array","items":{"type":"object","additionalProperties":false,
            "properties":{"commit_oid":string,"parent_oids":strings,"is_merge":boolean,"subject":string},
            "required":["commit_oid","parent_oids","is_merge","subject"]}}},
        "required":["environment_id","endpoint_diff","traversal","selection","merge_handling","merge_bases","base_is_ancestor","head_is_ancestor","history_complete","total_commits","commits","commits_truncated","statistics_scope"]})
}
