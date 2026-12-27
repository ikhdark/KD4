use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

use super::PathStyle;

const LIST_FILES_MAX_DEPTH_DESCRIPTION: &str =
    "Maximum descendant depth, 0 for an immediate directory listing; default 8, clamped to 64 (returned in effective_walk_options).";
const LIST_FILES_MAX_ENTRIES_DESCRIPTION: &str =
    "Maximum entries examined, including directories; with include patterns, maximum matching files returned instead while up to 50000 entries are examined. Default 2000, clamped to 50000 (returned in effective_walk_options).";
const LIST_FILES_DESCRIPTION: &str = concat!(
    "List files and directories through the selected environment's filesystem without shell quoting. ",
    "Use the root that covers the task. If one walk cannot cover the required scope, partition it into bounded walks without dropping coverage. ",
    "For the same root and walk options, combine independently known include patterns in one call instead of repeating the walk; limits apply to the combined results, so check completeness. File include/exclude filters do not prune directories; with include patterns, entries are only matching files and directories are traversed without being listed. include/exclude/exclude_directories retain case-sensitive basename matching at every depth: * matches zero or more Unicode characters, ? one; other characters are literal and separators are forbidden. Explicit include_paths/exclude_paths/exclude_directory_paths match case-sensitive paths relative to the selected root, not cwd. Both / and \\ are pattern separators; * and ? cannot cross them, and whole-segment ** matches zero or more segments. Other characters are literal; no escaping, braces or character classes. Inclusion groups are unioned; either exclusion group wins. Only exclude_directories and exclude_directory_paths omit and prune directories; the selected root is never excluded. At most 64 patterns across all six groups, each 1–256 UTF-8 bytes without NUL. Path patterns forbid absolute/drive paths, colon, empty/dot/parent segments and embedded **; trailing or repeated separators are invalid. By default paths are relative to environment cwd or absolute when outside it; use path_style=root_relative for a compact inventory based at the response path. Directory symlinks found while listing are omitted and never followed. A selected path that itself goes through a directory link is listed at its real path when that is inside cwd, and linked_root names both; otherwise nothing is listed and linked_root.target says where it leads. File symlinks (including dangling ones) describe the link itself, not its target. Optional include_metadata adds cheap enumeration metadata only, without content/MIME detection or extra per-entry probes; hidden directories are listed (except with include patterns) but not traversed unless include_hidden is true. By default, as in Git and ripgrep, .gitignore files apply only inside Git repositories: each entry is matched against those from its nearest enclosing repository root (a directory containing .git) down, and entries outside any repository are never gitignored. Ignored files and directories are omitted and pruned (gitignored_omitted counts them; a pruned directory counts once). The selected path is listed even inside an ignored directory. Set include_ignored=true to bypass these rules, independently of include_hidden. Global Git excludes, .git/info/exclude, .ignore and .rgignore are not applied. For an unfiltered audit omit all filters and set include_hidden=true and include_ignored=true. Ignore-file read, size or parse failures are explicit errors, never silently complete listings. complete refers only to this requested scope. Check truncated, errors, unexplored cutoff reasons, and effective_walk_options before claiming coverage. A confirmed missing local workspace directory returns exists:false and status:not_found, not an empty walk. Directories are mutable, not stable pages. A partially examined directory has no offset; another walk can repeat the same prefix, and file filters do not raise the hard raw examination cap. ",
    "When partitioning, preserve the original eligibility rules, including by translating root-relative filters. Cover parent entries and all required subtrees; leave any unexamined scope explicit. ",
    "Use unexplored[].recovery for each required cutoff. ",
    "For start_at_subtree, pass the cutoff path to inspect_files (operation:\"list\") and preserve the required remaining depth and eligibility rules. ",
    "Resolve a root_relative cutoff path against the response's absolute path. ",
    "When a cutoff has recovery_arguments, apply those overrides to the original list arguments in the same environment; keep the other arguments unchanged. ",
    "retry_with_higher_max_entries uses the maximum supported max_entries at the original path, not the partially examined directory. Recheck coverage after retrying. ",
    "retry_after_resolving_gitignore_error requires resolving the reported rule error, not disabling ignore rules. ",
    "For reduce_output_or_use_alternate_enumerator, use any supplied compact path override; it only reduces rendered output. Disable metadata only if not required, and use summary_only only if aggregate counts and logical bytes suffice instead of entries. ",
    "On a fixed cap, don't repeat the original walk unchanged. Partition only when the parts cover all required parent entries and eligible subtrees. ",
    "If a directory's immediate entries cannot fit, or no coverage-preserving partition is known, use an authorized read-only enumerator in the same environment that preserves the original eligibility and required data, or report the gap. Never treat a display-only path as an exact locator. ",
    "unexplored_omitted counts known cutoff records omitted from the response. ",
    "Use a retained output's recovery.arguments with read_tool_output for already returned entries; it cannot recover unexamined entries.",
);
const LIST_FILES_PATH_DESCRIPTION: &str =
    "Directory path, relative to the environment cwd or absolute.";
const LIST_FILES_PATH_STYLE_DESCRIPTION: &str =
    "With root_relative, nonabsolute entry, error and cutoff paths use the response's absolute path as their base, not cwd. Join them to that base in the selected environment before passing them to read_file or inspect_files (operation: \"list\"); '.' denotes the root. Paths that cannot be shortened losslessly are left unchanged. Default cwd_relative.";
const LIST_FILES_MAX_DIRECTORIES_DESCRIPTION: &str =
    "Maximum directories traversed, including the root. Default min(max_entries,10000), or 10000 with include patterns; clamped to 10000.";
const LIST_FILES_INCLUDE_HIDDEN_DESCRIPTION: &str = "Traverse hidden directories; default false.";
const LIST_FILES_INCLUDE_IGNORED_DESCRIPTION: &str =
    "Include and traverse gitignored files/directories; default false. Independent of include_hidden, which must be set separately for hidden-directory traversal.";
const LIST_FILES_SUMMARY_ONLY_DESCRIPTION: &str =
    "Aggregate during the existing scan instead of returning entries; default false. Returns summary with file/directory counts, logical file_bytes, scan counts, skipped counts by reason, and totals_complete. The selected root is excluded; directories count eligible discovered directories even with file includes. Bytes use enumeration metadata, counted per path (file links use link size; directory links are omitted and never followed). Filters, hidden/ignored policy and all scan limits still apply. Skipped counts cover observed entries/subtrees, not unknown descendants. Inaccessible entries have path errors; cutoffs and errors make totals partial. No content reads or second traversal; metadata can still require filesystem calls. Totals describe this requested scope at scan time, not a stable or whole-disk snapshot.";
const LIST_FILES_INCLUDE_METADATA_DESCRIPTION: &str =
    "Include per-entry metadata; default false (omitted from entries). Fields: size in bytes, created_at_ms and modified_at_ms (Unix milliseconds, null if unavailable), readonly (null if unavailable), is_symlink. Values describe the enumerated entry, never a file-link target; directory links are omitted. No content reads, MIME detection or additional per-entry metadata calls. An addressable classified entry without metadata has its own metadata_error (not repeated in errors) and complete=false. Other failures retain path/message in errors. summary_only returns no entries even when this option is true.";
const LIST_FILES_INCLUDE_DESCRIPTION: &str =
    "File basename patterns, unioned with include_paths. If both are empty or omitted, includes all files; otherwise only matching files are listed. Directories are still traversed.";
const LIST_FILES_EXCLUDE_DESCRIPTION: &str =
    "File basename patterns omitted from results; exclusion wins over inclusion.";
const LIST_FILES_EXCLUDE_DIRECTORIES_DESCRIPTION: &str =
    "Directory basename patterns omitted and never traversed, e.g. [\"node_modules\",\"target\"]. The explicitly selected root is never excluded.";
const LIST_FILES_INCLUDE_PATHS_DESCRIPTION: &str =
    "Case-sensitive file paths relative to the selected path, not cwd; unioned with include. Use / or \\ separators; * and ? match within a segment, whole-segment ** matches zero or more segments. Other characters are literal. Never prunes directories, e.g. [\"src/**/*.rs\"].";
const LIST_FILES_EXCLUDE_PATHS_DESCRIPTION: &str =
    "Root-relative file path patterns using include_paths syntax. Either exclude or exclude_paths wins over either inclusion group. Never prunes directories.";
const LIST_FILES_EXCLUDE_DIRECTORY_PATHS_DESCRIPTION: &str =
    "Root-relative directory path patterns using include_paths syntax; matching directories are omitted and never traversed, e.g. [\"src/generated\"]. The selected root is never excluded.";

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
            ("max_directories".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some(LIST_FILES_MAX_DIRECTORIES_DESCRIPTION.into())) }),
            ("include_hidden".into(), JsonSchema::boolean(Some(LIST_FILES_INCLUDE_HIDDEN_DESCRIPTION.into()))),
            ("include_ignored".into(), JsonSchema::boolean(Some(LIST_FILES_INCLUDE_IGNORED_DESCRIPTION.into()))),
            ("summary_only".into(), JsonSchema::boolean(Some(LIST_FILES_SUMMARY_ONLY_DESCRIPTION.into()))),
            ("include_metadata".into(), JsonSchema::boolean(Some(LIST_FILES_INCLUDE_METADATA_DESCRIPTION.into()))),
            ("include".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_INCLUDE_DESCRIPTION.into()))),
            ("exclude".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_EXCLUDE_DESCRIPTION.into()))),
            ("exclude_directories".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_EXCLUDE_DIRECTORIES_DESCRIPTION.into()))),
            ("include_paths".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_INCLUDE_PATHS_DESCRIPTION.into()))),
            ("exclude_paths".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_EXCLUDE_PATHS_DESCRIPTION.into()))),
            ("exclude_directory_paths".into(), JsonSchema::array(JsonSchema::string(None), Some(LIST_FILES_EXCLUDE_DIRECTORY_PATHS_DESCRIPTION.into()))),
        ]), Some(vec!["path".into()]), Some(false.into())),
        output_schema: None,
    })
}
