//! Source discovery, read coverage, and repository guidance.

pub(super) const PATHS: &str = r#"- Paths resolve against the session cwd: use relative paths and omit workdir when working there. Use a native absolute path for an explicitly authorized file in another checkout; this does not expand permissions or worker write scope."#;

pub(super) const READS: &str = concat!(
    "- Acquire with `const rows = await read_files(paths,{full:true})` (up to 256 paths, 8 MiB). ",
    "Check settled {path,status,file_complete,value|reason} rows before full_read_text(row); missing paths reject with unverified candidates. ",
    "row.value.source_sha256 identifies the original. For Git use revision with a full commit OID and repository-relative paths.\n",
    "- When a full read finds a live file changed since this session last read it in full, it prints the changed lines by itself, apart from your own guarded edits. No such note does not prove that a file is unchanged.\n",
    "- For known lines use `{line_ranges:{[path]:[[start,end]]}}` instead of full, 1-based inclusive. ",
    "Check row.value.selection_complete and line_windows; `show_source(rows,[0])` shows retained lines, not missing coverage.\n",
    "- For known targets, show the needed excerpts in the read cell: `show_source(rows,[0,10,30],[1,/fn |struct/])`. ",
    "Use [file,start,end] or [file,pattern] by index or row path. ",
    "Store full rows for later decisions; a store key can replace rows. Do not reprint spans already shown. ",
    "For literal hits with context use `source_batch(rows).find(literals,context)` on full rows. ",
    "Where the code graph does not reach (other languages, old revisions), `source_batch(rows).impact(identifier)` gives lexical change-impact candidates; check unexamined paths and omitted sites. ",
    "More: `/workflows/source_evidence`.",
);

pub(super) const GUIDANCE: &str =
    "- Nested AGENTS.md instructions are given to you when a file read or a patch first touches their directory; shell commands and searches do not trigger this.";

const FULL_READ_TEXT: &str = "full_read_text(row) returns the contiguous text of one complete read_files row, including any recovered pages. Decoded text need not represent original bytes.";
const BIND_SOURCE_LINES: &str = "Use bindSourceLines(read,index) instead of splitting one complete, exact lines result from an unmodified read_file receipt. The index (default 0) selects a delivered result, not a request; match its echoed selector. Returns {source,rows} with one-based [line,text] pairs preserving endings, or null if the span or identity is unavailable. No new read or freshness check.";
const SEARCH_FILES_PAGING: &str = concat!(
    "Use result lines, context or enclosing for paging and repeat the same result with the cursor. ",
    "page_size:1–1000 (maximum matching lines per page) starts a paged search with at most 128 eligible files before pattern matching; it includes lines without dropping later matches. Hydrated pages cover at most 8 files and 32 hits per file. Check hydration on each page. Paged match_records_complete covers the native projection, not raw stdout. ",
    "For discovery that requires only matching files or totals, use the corresponding unpaged files or count result over the same scope. If all matching lines or hydrated sites are required and the paged inventory exceeds its limit, partition the original scope without changing matching or eligibility and exhaust the pages in every partition. ",
    "Pass the returned continuation as cursor with the same pattern and options; page_size and hydrate may then be omitted. ",
    "A null continuation ends iteration but does not prove coverage. Check complete, delivery and pagination.reason. Counts are page-local; pagination.totals covers the search scope for that cursor. ",
    "A cursor lasts 15 minutes and uses stored-value quota. If the scope, a source or an option changed, the result has success:false, complete:false and pagination.reason. ",
    "If the original traversal cannot be resumed, keep its unread scope explicit. When a fresh observation is authorized and no original snapshot is required, start without cursor using the original pattern, scope and result mode. Do not merge pages from separate traversals as one snapshot. ",
    "pagination.reason traversal_storage_unavailable means the first page is valid but no cursor could be stored. Pages are guarded observations, not an atomic snapshot."
);
const SHOW_SOURCE: &str = concat!(
    "show_source(rowsOrKey,...requests) prints compact numbered lines from retained read_files rows (one row, array, or store key for either; a path array also works if each selected row is stored by its exact path). ",
    "Omit requests to display all passed rows (up to 256). ",
    "Use up to 256 explicit requests over distinct paths (view different revisions separately; 8 MiB window text, 50000 display lines): [file] (including empty files), [file,start=1,end=EOF,optionalLiteralOrRegExp] or [file,literalOrRegExp], where file is a zero-based index or exact row path. ",
    "For partial line_ranges use [file] or a bounded [file,start,end,filter?]; only retained lines are shown and gaps are identified. Whole-file searches require complete rows. ",
    "For full snapshots this groups by file and merges adjacent/overlapping lines. ",
    "Misses and clipped ends identify the zero-based request. ",
    "Unavailable rows, out-of-range indices and starts past EOF are named and skipped, even when nothing can be shown; malformed requests still fail. ",
    "No new reads, freshness checks or edit guards.",
);
const IMPACT: &str = concat!(
    "b.impact(identifier,perRole=8) groups case-sensitive whole-identifier matches across the supplied rows only. ",
    "Use one unqualified name (up to 256 UTF-16 units). ",
    "files includes scanned paths even on misses, identities, lines_scanned and roles keyed by definition, import, consumer (call-like) or reference (other). ",
    "Each present role has sites:[{line,column}] (one-based, UTF-16 columns) and omitted beyond perRole (1–32) per file. ",
    "Check unexamined for rejected, partial, clipped, over-budget or non-original snapshots; scan budget 8 MiB. ",
    "lexical_only: line-local hints can include comments and strings, miss aliases or multiline syntax and conflate scopes. ",
    "Inspect the source before following an edge; no resolved relationships, freshness or workspace coverage.",
);
pub(super) fn source_evidence() -> serde_json::Value {
    serde_json::json!({
        "reads": concat!(
            "await read_files(paths, {full?, line_ranges?, revision?, source_hashes?}) reads up to 256 paths; an empty list returns [] without a tool call. ",
            "Whole-file reads share an 8 MiB canonical byte limit per batch. For Git reads, supply repository-relative paths and a full 40- or 64-hex commit OID as revision, not a ref. ",
            "source_hashes requires a 12–64 hex SHA-256 prefix for every requested path and rejects a file that differs. ",
            "Rows are settled {path,status,file_complete,value|reason}: check status before accessing value; reason contains a rejected read's evidence. Missing paths stay rejected with missing:true and unverified candidates. ",
            "For aggregate full-read budget rejections read_files.remainder(rows) lists distinct pending {path,source_sha256,canonical_bytes,revision?,artifact_id?}. ",
            "Pass the intact original rows to const next = await read_files.resume(rows) for one additional batch of up to 8 MiB in order. ",
            "Only those rejected paths are checked against their full original identities; complete receipts and retained snapshots are reused when available. ",
            "It returns a new array with prior siblings untouched (not refreshed). Inspect each status and read_files.remainder(next) again. ",
            "No continuation for stale, individually oversized or other failed reads. An empty remainder is not proof of success. ",
            "Resolved Rust modules name the actual source in path and keep requested_path; see value.initial.module_resolution. ",
            "file_complete:true means whole-file coverage. Exact text is in value.initial.results or value.pages[].results; use full_read_text for a whole file. value.total_lines is the line count when available. ",
            "line_ranges maps each requested path to inclusive [start,end] pairs (64 per path, 256 total; not with full) and gives ordered value.line_windows. ",
            "A window starting past EOF rejects the row; one ending past EOF has the actual end and requested_end, with value.selection_complete:false. ",
            "row.criterion_evidence is a non-enumerable source-inspection reference when the native receipt issued one; the native owner still validates its scope and freshness. ",
            "For symbols, an outline or structured records of one file use the selectors of tools.read_file.",
        ),
        "helpers": ["read_files", "read_files.remainder", "read_files.resume", "show_source", "source_batch", "full_read_text",
            "bindSourceLines", "read_source_lines", "read_context", "search_files"],
        "native": {"read_file": ["raw_byte_ranges", "structured", "json_pointer"],
            "inspect_files": ["search"]},
        "full_read_text": FULL_READ_TEXT,
        "search_files": concat!(
            "search_files(pattern, options?) searches 1–32 paths and up to 64 globs. pattern is a regex string (a literal with fixed:true) or an array of 1–64 single-line literals, each a string or {id,pattern}. ",
            "Simple positive globs explicitly naming dot-directories infer guarded hidden traversal when unambiguous; hidden:false keeps normal filtering. no_ignore remains separate. ",
            "Select one result: files (default), count (totals without files), lines, context (hydrated), enclosing (hydrated plus enclosing items) or excerpts (match_context 1–1000 characters, default 80; check match_excerpts.omitted). ",
            "With result, omit the lines, hydrate, enclosing and count_only flags. Only context and enclosing accept context_lines; only unpaged lines, context, enclosing and excerpts accept max_per_file. ",
            "Flags that select the output when result is omitted: lines:true adds {line,text} previews, by default up to max_per_file 10 (1–1000) per file; hydrate:true adds source around the hits with context_lines 3 (0–20) in up to 8 files; enclosing:true adds the enclosing items and implies hydrate: files[].enclosures groups resolved byte spans by hit lines, and context_only_lines marks verified module-level misses with line context. count_only:true returns match_count and file_count without files and excludes lines, hydration and paging. ",
            "Without a result, totals or cursor, an unpaged max_per_file implies previews and context_lines implies hydration unless explicitly disabled or requesting excerpts. ",
            "Check complete and coverage before treating a miss as absence. Line previews can still be truncated: check delivery and recover needed source spans. ",
            "On incomplete capture, recover the retained prefix using its owner-issued recipe when present; it is not full coverage. ",
            "To acquire outstanding required results, partition the original scope into bounded path/glob searches preserving matching, eligibility and the required result mode. ",
            "Use files or count instead of line output only for a files-only or totals-only requirement. Report any uncovered scope; native selector errors remain visible."
        ),
        "search_files_paging": SEARCH_FILES_PAGING,
        "bindSourceLines": BIND_SOURCE_LINES,
        "read_source_lines": "await read_source_lines(path, start, end) returns only the exact text of a positive, one-based inclusive line range. Incomplete or clipped spans throw. Use read_file instead when you need a source hash or receipt.",
        "show_source": SHOW_SOURCE,
        "source_batch": {
            "inputs": "const b = source_batch(rows) on retained, unmodified read_files rows, one row per path. b.rows keeps the raw receipts; projections are not proofs.",
            "find": "b.find(literalOrArray,context=0) on full rows returns one entry per file with matches:[{start,end,hits,text}] for 1–32 distinct line literals, hits as one-based lines, with 0–20 lines of context.",
            "impact": IMPACT,
            "limits": "Up to 256 rows and 250000 indexed lines per source. find allows 50000 matching lines per call. Oversized requests fail unless reported as unexamined or omitted by impact."
        },
        "read_context": concat!(
            "await read_context(path, {selectors}) reads native read_file selectors of one file and returns {query,initial,pages,selection_complete}. ",
            "A live line-only selection that was cut is completed under the same file revision, up to 8 MiB and 64 follow-up calls; its exact text is then in line_windows. ",
            "Check selection_complete and clipped_lines (actual end and requested_end) when a line selection extends past EOF. ",
            "No retained snapshot or source hash is implied. Failure throws with evidence."
        ),
        "boundary": "Coverage, current revision, and exact-byte identity are separate. For a repeated guard use the full hash of the matching representation; authenticate retained snapshots, not live raw prefixes."
    })
}
