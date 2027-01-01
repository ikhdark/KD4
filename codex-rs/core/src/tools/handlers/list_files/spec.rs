//! The list_files contract the model reads.

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::SwitchNeed;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

use super::PathStyle;

const LIST_FILES_MAX_DEPTH_DESCRIPTION: &str =
    "Maximum descendant depth, 0 for an immediate directory listing. A chosen depth is the requested scope: complete stays true, and summary.skipped.below_chosen_depth counts the directories at it. Omit it in scripts: the default there is the maximum, 64.";
const LIST_FILES_MAX_ENTRIES_DESCRIPTION: &str =
    "Maximum entries examined, including directories; with include patterns, maximum matching files returned instead while up to 50000 entries are examined. Omit it in scripts: the default there is the maximum, 50000.";
const LIST_FILES_DESCRIPTION: &str = concat!(
    "List files and directories without shell quoting. ",
    "Use the root that covers the task. If one walk cannot cover the required scope, partition it into bounded walks without dropping coverage. ",
    "For the same root and walk options, combine independently known include patterns in one call instead of repeating the walk; limits apply to the combined results, so check completeness. With include patterns, entries are only matching files, and directories are traversed without being listed. include and exclude_directories are case-sensitive: *.rs matches basenames at every depth, src/**/*.rs the path below the listed root. * matches zero or more Unicode characters of a name, ? one, ** any number of directories; other characters are literal. exclude_directories omits and prunes directories; the selected root is never excluded. At most 64 patterns across both, each 1–256 UTF-8 bytes without NUL. By default paths are relative to cwd or absolute when outside it; use path_style=root_relative for a compact inventory based at the response path. Directory symlinks found while listing are omitted and never followed. A selected path that itself goes through a directory link is listed at its real path when that is inside cwd, and linked_root names both; otherwise nothing is listed and linked_root.target says where it leads. File symlinks (including dangling ones) describe the link itself, not its target. Each entry has metadata {size,created_at_ms,modified_at_ms,readonly,is_symlink}, and summary has the counts of files and directories, file_bytes and skipped entries by reason; summary.totals_complete says whether it covers everything, also what did not fit into entries. A printed listing leaves metadata out. hidden directories are listed (except with include patterns) but not traversed unless include_hidden is true. By default, as in Git and ripgrep, .gitignore files apply only inside Git repositories: each entry is matched against those from its nearest enclosing repository root (a directory containing .git) down, and entries outside any repository are never gitignored. Ignored files and directories are omitted and pruned (summary.skipped.gitignored counts them, hidden_directory_subtree the hidden directories; a pruned directory counts once). The selected path is listed even inside an ignored directory. Set include_ignored=true to bypass these rules, independently of include_hidden. Global Git excludes, .git/info/exclude, .ignore and .rgignore are not applied. For an unfiltered audit omit all filters and set include_hidden=true and include_ignored=true. Ignore-file read, size or parse failures are explicit errors, never silently complete listings. complete refers only to this requested scope. Check truncated, errors, unexplored cutoff reasons, and effective_walk_options before claiming coverage. A confirmed missing local workspace directory returns exists:false and status:not_found, not an empty walk. Directories are mutable, not stable pages. A partially examined directory has no offset; another walk can repeat the same prefix, and file filters do not raise the hard raw examination cap. ",
    "When partitioning, preserve the original eligibility rules. Cover parent entries and all required subtrees; leave any unexamined scope explicit. ",
    "Use unexplored[].recovery for each required cutoff. ",
    "For start_at_subtree, pass the cutoff path to inspect_files (operation:\"list\") and preserve the required remaining depth and eligibility rules. ",
    "Resolve a root_relative cutoff path against the response's absolute path. ",
    "When a cutoff has recovery_arguments, they are the complete list arguments for the retry. ",
    "retry_with_higher_max_entries uses the maximum supported max_entries at the original path, not the partially examined directory. Recheck coverage after retrying. ",
    "retry_after_resolving_gitignore_error requires resolving the reported rule error, not disabling ignore rules. ",
    "For reduce_output_or_use_alternate_enumerator, use any supplied recovery_arguments; they only shorten rendered paths. summary still counts every entry. ",
    "On a fixed cap, don't repeat the original walk unchanged. Partition only when the parts cover all required parent entries and eligible subtrees. ",
    "If a directory's immediate entries cannot fit, or no coverage-preserving partition is known, use an authorized read-only enumerator that preserves the original eligibility and required data, or report the gap. Never treat a display-only path as an exact locator. ",
    "unexplored_omitted counts known cutoff records omitted from the response. ",
    "Use a retained output's recovery.arguments with read_tool_output for already returned entries; it cannot recover unexamined entries.",
);
const LIST_FILES_PATH_DESCRIPTION: &str =
    "Directory path, relative to cwd or absolute.";
const LIST_FILES_PATH_STYLE_DESCRIPTION: &str =
    "With root_relative, nonabsolute entry, error and cutoff paths use the response's absolute path as their base, not cwd. Join them to that base before passing them to read_file or inspect_files (operation: \"list\"); '.' denotes the root. Paths that cannot be shortened losslessly are left unchanged. Default cwd_relative.";
const LIST_FILES_INCLUDE_HIDDEN_DESCRIPTION: &str = "Traverse hidden directories; default false.";
const LIST_FILES_INCLUDE_IGNORED_DESCRIPTION: &str =
    "Include and traverse gitignored files/directories; default false. Independent of include_hidden, which must be set separately for hidden-directory traversal.";
const LIST_FILES_INCLUDE_DESCRIPTION: &str =
    "File patterns, such as *.rs or src/**/*.rs. If empty or omitted, includes all files; otherwise only matching files are listed. Directories are still traversed.";
const LIST_FILES_EXCLUDE_DIRECTORIES_DESCRIPTION: &str =
    "Directory patterns omitted and never traversed, e.g. [\"node_modules\",\"target\"]. The explicitly selected root is never excluded.";
pub(super) fn create_list_files_tool() -> ToolSpec {
    let mut depth = JsonSchema::integer(Some(LIST_FILES_MAX_DEPTH_DESCRIPTION.into()));
    depth.minimum = Some(0.into());
    let mut entries = JsonSchema::integer(Some(LIST_FILES_MAX_ENTRIES_DESCRIPTION.into()));
    entries.minimum = Some(1.into());
    ToolSpec::Function(ResponsesApiTool {
        name: "list_files".into(),
        description: LIST_FILES_DESCRIPTION.into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(BTreeMap::from([
            ("path".into(), JsonSchema::string(Some(LIST_FILES_PATH_DESCRIPTION.into()))),
            ("path_style".into(), JsonSchema::string_enum(
                vec![json!(PathStyle::CwdRelative), json!(PathStyle::RootRelative)],
                Some(LIST_FILES_PATH_STYLE_DESCRIPTION.into()),
            )),
            ("max_depth".into(), depth),
            ("max_entries".into(), entries),
            ("include_hidden".into(), JsonSchema::switch(SwitchNeed::Scope, Some(LIST_FILES_INCLUDE_HIDDEN_DESCRIPTION.into()))),
            ("include_ignored".into(), JsonSchema::switch(SwitchNeed::Scope, Some(LIST_FILES_INCLUDE_IGNORED_DESCRIPTION.into()))),
            ("include".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_INCLUDE_DESCRIPTION.into()))),
            ("exclude_directories".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_EXCLUDE_DIRECTORIES_DESCRIPTION.into()))),
        ]), Some(vec!["path".into()]), Some(false.into())),
        output_schema: None,
    })
}
