//! Source discovery, read coverage, and repository guidance.

pub(super) const PATHS: &str = r#"- Paths resolve against the session cwd: use relative paths and omit workdir when working there. Use a native absolute path for an explicitly authorized file in another checkout; this does not expand permissions or worker write scope."#;

pub(super) const READS: &str = concat!(
    "- To see source: `await show_source(path,[10,30],/fn |struct/)` or, for several files, `await show_source([path,10,30],[path,/x/])` reads what it needs and prints numbered lines; a pattern with few hits comes with its surroundings. ",
    "It also takes read_files rows (then a request can name a file by its index) or the store key of rows.\n",
    "- For data use `const rows = await read_files(paths)` (up to 256 paths, 32 MiB) and full_read_text(row), which throws if a file was not read whole; a missing path gives a row with missing:true. ",
    "row.value.source_sha256 identifies the original. For Git pass {revision} and repository-relative paths. ",
    "For known lines only, pass `{line_ranges:{[path]:[[start,end]]}}`, 1-based inclusive, and read row.value.line_windows.\n",
    "- When a full read finds a live file changed since this session last read it in full, it prints the changed lines by itself, apart from your own guarded edits. ",
    "More: `/workflows/source_evidence`.",
);

pub(super) const GUIDANCE: &str =
    "- Nested AGENTS.md instructions are given to you when a file read, a patch or the workdir of a command first touches their directory.";

const FULL_READ_TEXT: &str = "full_read_text(row) returns the contiguous text of one complete read_files row, including any recovered pages. Decoded text need not represent original bytes.";
const SHOW_SOURCE: &str = concat!(
    "show_source(pathsRowsOrKey,...requests) prints compact numbered lines. Input is a path, a store key, a read_files row or an array of them; requests that all name a path need no input. Files without a row at hand are read, so await the call; from rows alone it prints at once. ",
    "Omit requests to display all passed files (up to 256). ",
    "Requests are [file], [file,start=1,end=EOF,optionalLiteralOrRegExp] or [file,literalOrRegExp], where file is a zero-based index, a path or its unique tail. With one file it can be omitted: [start,end]. A pattern alone asks every file. Up to 256 requests, 8 MiB of text, 50000 lines. ",
    "For partial line_ranges use [file] or a bounded [file,start,end,filter?]; only retained lines are shown and gaps are identified. ",
    "It groups by file, merges adjacent or overlapping lines and names lines that the cell has already printed instead of repeating them. ",
    "A miss names the other files that match or the closest lines. ",
    "Unavailable files, out-of-range indices and starts past EOF are named and skipped; malformed requests still fail. ",
    "No edit guards.",
);

pub(super) fn source_evidence() -> serde_json::Value {
    serde_json::json!({
        "reads": concat!(
            "await read_files(paths, {line_ranges?, revision?}) reads up to 256 whole files, or only their line_ranges; an empty list returns [] without a tool call. ",
            "Whole-file reads share a 32 MiB canonical byte limit per batch; files beyond it are rejected by name, the others stay complete. For Git reads, supply repository-relative paths; revision names any commit, is resolved once for the batch and returned in value.consistency.revision. ",
            "Rows are settled {path,status,file_complete,value|reason}: check status before accessing value; reason contains a rejected read's evidence. Missing paths stay rejected with missing:true and unverified candidates. ",
            "Resolved Rust modules name the actual source in path and keep requested_path; see value.initial.module_resolution. ",
            "file_complete:true means whole-file coverage. Exact text is in value.initial.results or value.pages[].results; use full_read_text for a whole file. value.total_lines is the line count when available. ",
            "line_ranges maps a path to inclusive [start,end] pairs and gives ordered value.line_windows; a path without an entry is read whole. ",
            "A window starting past EOF rejects the row; one ending past EOF has the actual end and requested_end, with value.selection_complete:false. ",
            "row.criterion_evidence is a non-enumerable source-inspection reference when the native receipt issued one; the native owner still validates its scope and freshness. ",
            "For symbols, an outline or structured records of one file use the selectors of tools.read_file.",
        ),
        "helpers": ["read_files", "show_source", "full_read_text", "search_files"],
        "native": {"read_file": ["raw_byte_ranges", "structured", "json_pointer"],
            "inspect_files": ["search"]},
        "full_read_text": FULL_READ_TEXT,
        "search_files": concat!(
            "search_files(pattern, options?) searches 1–32 paths and up to 64 globs. pattern is a regex string (a literal with fixed:true) or an array of 1–64 single-line literals, each a string or {id,pattern}. ",
            "Simple positive globs explicitly naming dot-directories infer guarded hidden traversal when unambiguous; hidden:false keeps normal filtering. no_ignore remains separate. ",
            "The default counts every match and carries up to 200 lines, shared evenly among the files: files[].count is exact, lines_omitted says what is left out. Up to 8 hits come with two lines around them; a long line with several matches comes as an excerpt around each. ",
            "Set result for another shape: lines (never with context), files (paths and counts only), count (totals without files), context (source around the hits with context_lines 3 (0–20) in up to 8 files), enclosing (context plus the enclosing items: files[].enclosures groups resolved byte spans by hit lines, and context_only_lines marks verified module-level misses with line context) or excerpts (match_context 1–1000 characters, default 80; check match_excerpts.omitted). ",
            "Only context and enclosing accept context_lines. max_per_file (1–1000) carries that many lines of each file instead. ",
            "incomplete comes first in a result that did not cover its scope; only without it is a miss proof of absence. If a named path is hidden or ignored, it is searched all the same and hint says so. ",
            "When there are too many matches to hold, lines stop at 10 per file (coverage.reasons line_limit). To acquire outstanding required results, partition the original scope into bounded path/glob searches preserving matching and eligibility."
        ),        "show_source": SHOW_SOURCE,
        "boundary": "Coverage, current revision, and exact-byte identity are separate. For a repeated guard use the full hash of the matching representation; authenticate retained snapshots, not live raw prefixes."
    })
}
