use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

use super::PathStyle;

pub(super) fn create_list_files_tool() -> ToolSpec {
    let mut depth = JsonSchema::integer(Some(
        "Maximum descendant depth, 0 for an immediate directory listing; default 8, clamped to 64 (returned in effective_walk_options).".into(),
    ));
    depth.minimum = Some(0.into());
    let mut entries = JsonSchema::integer(Some(
        "Maximum entries examined, including directories; with include patterns, maximum matching files returned instead while up to 50000 entries are examined. Default 2000, clamped to 50000 (returned in effective_walk_options).".into(),
    ));
    entries.minimum = Some(1.into());
    ToolSpec::Function(ResponsesApiTool {
        name: "list_files".into(),
        description: "List files and directories through the selected environment's filesystem without shell quoting. Start at a narrow path. For the same root and walk options, combine independently known include patterns in one call instead of repeating the walk; limits apply to the combined results, so check completeness. File include/exclude filters do not prune directories; with include patterns, entries are only matching files and directories are traversed without being listed. include/exclude/exclude_directories retain case-sensitive basename matching at every depth: * matches zero or more Unicode characters, ? one; other characters are literal and separators are forbidden. Explicit include_paths/exclude_paths/exclude_directory_paths match case-sensitive paths relative to the selected root, not cwd. Both / and \\ are pattern separators; * and ? cannot cross them, and whole-segment ** matches zero or more segments. Other characters are literal; no escaping, braces or character classes. Inclusion groups are unioned; either exclusion group wins. Only exclude_directories and exclude_directory_paths omit and prune directories; the selected root is never excluded. At most 64 patterns across all six groups, each 1–256 UTF-8 bytes without NUL. Path patterns forbid absolute/drive paths, colon, empty/dot/parent segments and embedded **; trailing or repeated separators are invalid. By default paths are relative to environment cwd or absolute when outside it; use path_style=root_relative for a compact inventory based at the response path. Directory symlinks are omitted and never followed. File symlinks (including dangling ones) describe the link itself, not its target. Optional include_metadata adds cheap enumeration metadata only, without content/MIME detection or extra per-entry probes; hidden directories are listed (except with include patterns) but not traversed unless include_hidden is true. By default, as in Git and ripgrep, .gitignore files apply only inside Git repositories: each entry is matched against those from its nearest enclosing repository root (a directory containing .git) down, and entries outside any repository are never gitignored. Ignored files and directories are omitted and pruned (gitignored_omitted counts them; a pruned directory counts once). The selected path is listed even inside an ignored directory. Set include_ignored=true to bypass these rules, independently of include_hidden. Global Git excludes, .git/info/exclude, .ignore and .rgignore are not applied. For an unfiltered audit omit all filters and set include_hidden=true and include_ignored=true. Ignore-file read, size or parse failures are explicit errors, never silently complete listings. complete refers only to this requested scope. Check truncated, errors, unexplored cutoff reasons, and effective_walk_options before claiming coverage. A confirmed missing local workspace directory returns exists:false and status:not_found, not an empty walk. Directories are mutable, not stable pages. A partially examined directory has no offset; another walk can repeat the same prefix, and file filters do not raise the hard raw examination cap. Check recovery on each cutoff; unexplored_omitted counts known cutoff records that could not fit in the response. Recover already returned entries with read_tool_output; it cannot recover unexamined entries.".into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(BTreeMap::from([
            ("path".into(), JsonSchema::string(Some("Directory path, relative to the environment cwd or absolute.".into()))),
            ("path_style".into(), JsonSchema::string_enum(
                vec![json!(PathStyle::CwdRelative), json!(PathStyle::RootRelative)],
                Some("With root_relative, nonabsolute entry, error and cutoff paths use the response's absolute path as their base, not cwd. Join them to that base in the selected environment before passing them to read_file or inspect_files (operation: \"list\"); '.' denotes the root. Paths that cannot be shortened losslessly are left unchanged. Default cwd_relative.".into()),
            )),
            ("max_depth".into(), depth),
            ("max_entries".into(), entries),
            ("max_directories".into(), JsonSchema { minimum: Some(1.into()), ..JsonSchema::integer(Some("Maximum directories traversed, including the root. Default min(max_entries,10000), or 10000 with include patterns; clamped to 10000.".into())) }),
            ("include_hidden".into(), JsonSchema::boolean(Some("Traverse hidden directories; default false.".into()))),
            ("include_ignored".into(), JsonSchema::boolean(Some("Include and traverse gitignored files/directories; default false. Independent of include_hidden, which must be set separately for hidden-directory traversal.".into()))),
            ("summary_only".into(), JsonSchema::boolean(Some("Aggregate during the existing scan instead of returning entries; default false. Returns summary with file/directory counts, logical file_bytes, scan counts, skipped counts by reason, and totals_complete. The selected root is excluded; directories count eligible discovered directories even with file includes. Bytes use enumeration metadata, counted per path (file links use link size; directory links are omitted and never followed). Filters, hidden/ignored policy and all scan limits still apply. Skipped counts cover observed entries/subtrees, not unknown descendants. Inaccessible entries have path errors; cutoffs and errors make totals partial. No content reads or second traversal; metadata can still require filesystem calls. Totals describe this requested scope at scan time, not a stable or whole-disk snapshot.".into()))),
            ("include_metadata".into(), JsonSchema::boolean(Some("Include per-entry metadata; default false (omitted from entries). Fields: size in bytes, created_at_ms and modified_at_ms (Unix milliseconds, null if unavailable), readonly (null if unavailable), is_symlink. Values describe the enumerated entry, never a file-link target; directory links are omitted. No content reads, MIME detection or additional per-entry metadata calls. An addressable classified entry without metadata has its own metadata_error (not repeated in errors) and complete=false. Other failures retain path/message in errors. summary_only returns no entries even when this option is true.".into()))),
            ("include".into(), JsonSchema::array(JsonSchema::string(None), Some("File basename patterns, unioned with include_paths. If both are empty or omitted, includes all files; otherwise only matching files are listed. Directories are still traversed.".into()))),
            ("exclude".into(), JsonSchema::array(JsonSchema::string(None), Some("File basename patterns omitted from results; exclusion wins over inclusion.".into()))),
            ("exclude_directories".into(), JsonSchema::array(JsonSchema::string(None), Some("Directory basename patterns omitted and never traversed, e.g. [\"node_modules\",\"target\"]. The explicitly selected root is never excluded.".into()))),
            ("include_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Case-sensitive file paths relative to the selected path, not cwd; unioned with include. Use / or \\ separators; * and ? match within a segment, whole-segment ** matches zero or more segments. Other characters are literal. Never prunes directories, e.g. [\"src/**/*.rs\"].".into()))),
            ("exclude_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Root-relative file path patterns using include_paths syntax. Either exclude or exclude_paths wins over either inclusion group. Never prunes directories.".into()))),
            ("exclude_directory_paths".into(), JsonSchema::array(JsonSchema::string(None), Some("Root-relative directory path patterns using include_paths syntax; matching directories are omitted and never traversed, e.g. [\"src/generated\"]. The selected root is never excluded.".into()))),
        ]), Some(vec!["path".into()]), Some(false.into())),
        output_schema: None,
    })
}
