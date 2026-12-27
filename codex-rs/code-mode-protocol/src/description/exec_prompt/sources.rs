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
    "Exact spans, symbols, outlines, refresh and moves: `/workflows/source_evidence`.",
);

pub(super) const GUIDANCE: &str =
    "- Nested AGENTS.md instructions are given to you when a file read or a patch first touches their directory; shell commands and searches do not trigger this.";

const READ_FILES: &str = "See reads for settled file batches. For ordered [path,start,end] tuples across paths use read_windows under /workflows/source_operations.";
const READ_SOURCES: &str = "For structured navigation over up to 256 distinct paths, const b = await read_sources(paths,{full:true}) combines read_files and source_batch. Store b.rows, not the methods; use source_batch(load(key)) to reuse them. See source_batch for methods and limits.";
const FULL_READ_TEXT: &str = "full_read_text(row) returns the contiguous text of one complete read_files row, including any recovered pages. Decoded text need not represent original bytes.";
const FULL_READ_BYTES: &str = "Use full_read_bytes(row) for a Uint8Array from one complete original UTF-8 read_files snapshot. Rejects decoded text, missing original-byte identity and incomplete reads. Not a binary file reader or a fresh digest.";
const READ_EDIT_EVIDENCE: &str = "await read_edit_evidence(pathOrSnapshot, start, end) returns {artifact_id, sha256, bytes, start, end, text} for one 1-based inclusive line range. A path read retains the snapshot and reports requested_end if clipped at EOF. Pass that result instead of a path for exact in-bounds lines of the same snapshot; no live reread. Use a fresh guard to edit the live file. context: locators are refused. Incomplete evidence throws with its native receipt in error.evidence.";
const BIND_SOURCE_LINES: &str = "Use bindSourceLines(read,index) instead of splitting one complete, exact lines result from an unmodified read_file receipt. The index (default 0) selects a delivered result, not a request; match its echoed selector. Returns {source,rows} with one-based [line,text] pairs preserving endings, or null if the span or identity is unavailable. No new read or freshness check.";
const READ_STRUCTURED_ROWS: &str = "await read_structured_rows(path, selector, {max_pages:32}) collects one native structured selector (kind:'structured') on a file up to 8 MiB. Use query_structured for large JSONL logs. Options are optional; max_pages defaults to 32 (1–64 including the first page); malformed_rows defaults to 'report'. Follows advancing cursors on the same authenticated snapshot. Inspect rows, errors, rows_scanned and malformed_rows: rows_exhausted does not imply diagnosis_complete. Keep initial and pages; on incomplete continuation inspect the error's evidence.";
const READ_CONTEXT: &str = "For a repeatable file selection, await read_context(path,{selectors,previous}) with the previous acquisition or refresh result. Omit previous on first read. See context_read for previews, full reads and deferred snapshots.";
const RESTORE_CONTEXT: &str = "Use await restore_context(locator,selectors) on the {artifact_id,sha256,bytes} returned by await read_context(path,{detail:'defer'}). Returns authenticated select_output evidence for the original snapshot, not live freshness.";
const SEARCH_CONTEXT: &str = "For hydrated search use await search_context(pattern,{path,owners,consumers}) with optional owner and consumer result paths in priority order. See context_search for limits and search_files for options.";
const CARGO_DIAGNOSTICS: &str = concat!(
    "await show_cargo_diagnostics(report, filter=/./) prints the Cargo warnings and errors of one saved plain-text log that match filter (literal or RegExp), with log line numbers, and the current source of the enclosing Rust item at each site. report is a path or a cwd-relative glob (*, ?, **; ignored and hidden files included) that must match exactly one regular file; otherwise it prints the candidates with complete:false. Requires inspect_files/list and read_file, and authorization to read the in-workspace sources. ",
    "At most 32 sources and 64 sites can be hydrated per call. ",
    "When hydration stops at either limit, cover the original diagnostic matches in bounded partitions. If filters cannot express disjoint partitions of those matches, read exact ranges of the same saved log to locate the remaining sites. Report sites that remain uninspected. ",
    "Sites outside the workspace or without a supported item stay unresolved: not proof. The source is current, not pinned to the build.",
);
const SEARCH_FILES_PAGING: &str = concat!(
    "Use result lines, context or enclosing for paging and repeat the same result with the cursor. ",
    "page_size:1–1000 (matching lines per page) starts a paged search with at most 128 eligible files before pattern matching; it includes lines and no per-file limit. ",
    "For discovery that requires only matching files or totals, use the corresponding unpaged files or count result over the same scope. If all matching lines or hydrated sites are required and the paged inventory exceeds its limit, partition the original scope without changing matching or eligibility and exhaust the pages in every partition. ",
    "Pass the returned continuation as cursor with the same pattern and options; page_size and hydrate may then be omitted. ",
    "For explicit bounded traversal, use await search_files.pages(pattern,options,{max_pages:8}) with page_size or a cursor (1–32 pages per batch). ",
    "It returns the original pages, any remaining continuation, traversal_complete for the requested remainder only, and delivery_complete for the pages returned. ",
    "When batch.continuation_arguments is present, use await search_files.pages(...batch.continuation_arguments,{max_pages}) to resume that traversal. Inspect the last page's reason on incomplete traversal. ",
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
pub(super) fn source_evidence() -> serde_json::Value {
    serde_json::json!({
        "reads": "- `await read_files(paths, {full?, intent?, concurrency?, revision?, source_hashes?, refresh_hashes?, line_ranges?, selectors_by_path?, outline?, symbols?})`. Whole-file reads default to exact and share an 8 MiB canonical byte limit per batch. For Git reads, supply repository-relative paths and a full 40- or 64-hex commit OID as revision, not a ref. source_hashes requires a 12–64 hex SHA-256 prefix for every requested path. Use `intent:\"browse\"` only for exploratory Rust module lookup. Use `\"exact\"` for path-specific structural queries. Resolved Rust rows name the actual source in `path` and keep `requested_path`; see `value.initial.module_resolution`. For structural reads, use `{outline:true}` or `{symbols:{[path]:[names...]}}` (all paths, 64 names per path, 256 total) instead of full, line_ranges or selectors_by_path. Up to 256 paths (empty input returns `[]` without a tool call); Promise.allSettled rows `{path,status,file_complete,value|reason}`; check `status` before accessing `value` (`reason` contains a rejected read's evidence). Missing paths stay rejected with missing:true and unverified candidates. `file_complete: true` means whole-file coverage, including a fulfilled selection covering the whole file. Exact text is in `value.initial.results` or `value.pages[].results`. For known lines, line_ranges maps each requested path to inclusive [start,end] pairs (64 per path, 256 total; incompatible with full); a fulfilled `line_ranges` read has ordered `value.line_windows`. A window starting past EOF rejects the row; one ending past EOF has the actual `end` and `requested_end`, with `value.selection_complete: false`; file_complete is true only if the native selection covered the file. `selectors_by_path` takes native `read_file` selector arrays for every requested path (64 per path, 256 total; incompatible with `line_ranges` and `full`). Per-path receipts are in `value.initial`; check the native selection and search coverage. Explicit selectors can cover the whole file; partial selections and rejected rows are not complete. Use full_read_text only when the results deliver contiguous text for the whole file. A completed read exposes `row.criterion_evidence` when the final native receipt issued a source-inspection reference. The property is non-enumerable; access it explicitly, and the native owner still validates its scope and freshness. For repeated live reads, `refresh_hashes` maps paths to full source SHA-256s from prior reads of the same path, environment and representation. It can be used with either selector option to refresh windows already acquired. `value.unchanged === true` gives freshness evidence only (`file_complete: false`, no content or new coverage); it does not prove the prior read delivered the requested windows. Omit the hash for windows you still need to acquire. Changed or unlisted paths use the normal selection and completeness checks. The native `if_source_hash` snapshot limits apply. Cannot combine `refresh_hashes` with `revision` or `source_hashes`. `row.value.total_lines` is the line count when available.",
        "helpers": ["show_cargo_diagnostics", "read_files", "read_sources", "show_source", "source_batch", "full_read_text", "full_read_bytes", "read_edit_evidence",
            "bindSourceLines", "read_source_lines", "read_structured_rows",
            "read_context", "search_context", "restore_context", "pack_context_rows",
            "search_files", "search_files.pages", "retrieve_source"],
        "native": {"read_file": ["raw_byte_ranges", "structured", "json_pointer"],
            "inspect_files": ["search", "read_history"]},
        "read_files": READ_FILES,
        "read_sources": READ_SOURCES,
        "full_read_text": FULL_READ_TEXT,
        "full_read_bytes": FULL_READ_BYTES,
        "show_cargo_diagnostics": CARGO_DIAGNOSTICS,
        "read_edit_evidence": READ_EDIT_EVIDENCE,
        "search_files": concat!(
            "search_files(pattern, options?) searches 1–32 paths and up to 64 globs. pattern is a regex string (a literal with fixed:true) or an array of 1–64 single-line literals, each a string or {id,pattern}. ",
            "Simple positive globs explicitly naming dot-directories infer guarded hidden traversal when unambiguous; hidden:false keeps normal filtering. no_ignore remains separate. ",
            "Select one result: files (default), count (totals without files), lines, context (hydrated), enclosing (hydrated plus enclosing items) or excerpts (match_context 1–1000 characters, default 80; check match_excerpts.omitted). ",
            "With result, omit legacy lines/hydrate/enclosing/count_only flags. Only context and enclosing accept context_lines, max_hydrated_files or preferred_paths; only unpaged lines, context, enclosing and excerpts accept max_per_file. ",
            "Use search_context for hydrated owner and consumer hits, or retrieve_source to distinguish exact literals from related hits under a shared line cap. ",
            "Legacy options without result: lines:true adds {line,text} previews, by default up to max_per_file 10 (1–1000) per file; hydrate:true adds source around the hits with context_lines 3 (0–20) in up to max_hydrated_files 8 (1–32) files; enclosing:true adds the enclosing items and implies hydrate: files[].enclosures groups resolved byte spans by hit lines, and context_only_lines marks verified module-level misses with line context. count_only:true returns match_count and file_count without files and excludes lines, hydration and paging. overlapping:true counts overlapping literal occurrences. ",
            "Without a result, totals or cursor, an unpaged max_per_file implies previews and context_lines or max_hydrated_files implies hydration unless explicitly disabled or requesting excerpts. ",
            "preferred_paths: up to 32 result paths whose hits are hydrated first, in that order. Naming any turns hydration on unless hydrate:false or count_only:true is set; it does not widen the search. ",
            "Check complete and coverage before treating a miss as absence. Line previews can still be truncated: check delivery and recover needed source spans. ",
            "On incomplete capture, recover the retained prefix using its owner-issued recipe when present; it is not full coverage. ",
            "To acquire outstanding required results, partition the original scope into bounded path/glob searches preserving matching, eligibility and the required result mode. ",
            "Use files or count instead of line output only for a files-only or totals-only requirement. Report any uncovered scope; native selector errors remain visible."
        ),
        "search_files_paging": SEARCH_FILES_PAGING,
        "bindSourceLines": BIND_SOURCE_LINES,
        "read_source_lines": "await read_source_lines(path, start, end) returns only the exact text of a positive, one-based inclusive line range. Incomplete or clipped spans throw. Use read_file instead when you need a source hash or receipt.",
        "read_structured_rows": READ_STRUCTURED_ROWS,
        "structural_reads": "Use read_files(paths,{outline:true}) or read_files(paths,{symbols:{[path]:[names...]}}) for supported source files. These are mutually exclusive with full, line_ranges and selectors_by_path. Supply every path, up to 64 symbol names each and 256 total. Inspect each native selection and its completeness.",
        "show_source": SHOW_SOURCE,
        "source_batch": {
            "inputs": "const b = source_batch(rows) on retained read_files rows. read_sources combines acquisition and projection. Same read_files options/defaults, with distinct row.path keys (resolved paths for Rust module substitutions, with requested_path retained as metadata). b.rows retains raw receipts. Use unmodified rows; projections are not proofs. A rejected path remains in the manifest and blocks whole-batch text operations.",
            "state": "store(key,b.manifest()) saves identities and coverage labels, not text. b.delta(load(key)) compares hashes or live file revisions (same_revision/different_revision; mixed identities unknown, revisions are not edit proof) by row.path, environment, resolved path and Git commit; outside_scope does not mean deleted. await b.refresh() rechecks full snapshots (preserving confined reads and each pinned Git commit) by row.path, returning {rows,delta}. Inspect rows; unchanged supplies no new content. No atomic workspace snapshot.",
            "lines": "b.numbered() uses the original line_ranges; b.numbered([[path,start,end],...]) selects inclusive windows from retained full rows. Both return files with windows:[{start,end,lines:[[line,text],...],...}], preserving exact endings and requested_end on clipping. Requested paths group in first-seen order, windows in request order within each path; 50000 lines total. On full reads use b.windows([[path,start,end],...]) for inclusive display ranges (past-EOF ends clip with clamped:true, requested_end and selection_complete:false; starts past EOF reject), text(windows) may merge overlapping or adjacent spans with original selections indexed by zero-based span_index. b.find(literalOrArray,context=0) groups hits for 1–32 distinct line literals in one pass with 0–20 context, b.locate([[path,offset],...]) for 0-based UTF-16 offsets to 1-based line/column, b.between([[path,left,right],...]) for interiors of unique ordered anchors with half-open UTF-16 offsets.",
            "focus": "b.focus([[path,query],...],context=0) on full rows returns per-file queries (zero-based input index, one-based literal or RegExp hit lines (patterns match each line without its ending, resetting lastIndex) including empty hit lists, or inclusive range with any clipping marked) and coalesced windows with exact text. Use [start,end,literalOrRegExp] to restrict matches and context to that range, or [] for the entire file. Context 0–20, 50000 total hits, 8 MiB window text. Only named paths are queried.",
            "pinRanges": "b.pinRanges(newKey,[[path,sha256,start,oldLines,newLines],...]) checks all exact preimages (one-based, nonempty oldLines, no line endings) against retained full live rows. Success yields conflicts:[] and the usual ranges before and plan. On revision or line mismatch no plan is returned. Inspect conflicts by zero-based index; nearby lists exact starts within three lines, never a rebase. load(draft_key) preserves all original requests if storage succeeds. Reconcile explicitly and call again with a fresh key. No writes to files or proof of freshness.",
            "compose": "b.compose(path,start,end,parts) replaces one inclusive span in a preview. Interleave multiline strings with disjoint original [first,last] ranges inside that span, in desired output order. A third element may be a synchronous text-to-text transform; it receives the original block without its last line ending. Parts join with one file newline; an empty string contributes a blank line. Use it instead of retyping moved code. Same guards, LF/CRLF (including mixed endings) and {before,plan,expected} as previewRanges, plus joins (original and draft coordinates, original outside neighbors and draft opening/closing line pairs) and unused (original ranges not selected as donors). Inspect gaps, transformations and scope; the map does not prove preservation.",
            "drafts": "Full live original UTF-8 snapshots only. b.replace([[path,uniqueLiteral,to],...]) returns a guarded literal plan. One literal per path. b.ranges([[path,start,end,newLines],...]) accepts nonoverlapping original ranges in any order and returns {before,plan}: strict full preimages (no clipping), guarded edits trimmed of unchanged edge lines where possible. newLines is a line array or multi-line string as in apply_patch_plan. [] deletes an inclusive range. [path,\"after\",N,newLines] inserts after N original lines (0 for start); before records {path,source_sha256,after:N,text:\"\"}. b.previewRanges(requests) also returns expected [{path,source_sha256,text}] for original files with LF, CRLF or mixed LF/CRLF endings, with or without a final newline. b.move(path,start,end,afterOriginalLine) uses that preview for one block move within a file (0 for beginning). Positions refer to the original; adjacent no-ops, overlap and ambiguous endings reject. Preview is not a native receipt; inspect before use; only apply_patch_plan publishes, subject to normal authorization. For the single-line workflow use guarded_line.",
            "limits": "1–256 tuples per display query or draft method, 250000 indexed lines per source, 50000 numbered or matching lines per call, 8 MiB per windows or between result (text). Oversized requests fail rather than silently clip."
        },
        "read_context": READ_CONTEXT,
        "context_read": concat!(
            "await read_context(path, {selectors?, preview_lines?, detail?, previous?}) reads the selected ranges, the requested preview, or otherwise the complete file. ",
            "For recoverable live line-only selections, it follows the exact missing bytes under the same file revision, up to 8 MiB of requested windows and 64 follow-up calls. ",
            "Use line_windows for the recovered exact text. Check selection_complete and clipped_lines (actual end and requested_end) when a line selection extends past EOF. ",
            "Initial and pages remain native receipts; no retained snapshot or source hash is implied. Recovery failure throws with evidence. ",
            "Keep the last acquisition for content; an unchanged hash result can be passed as previous for the same query even after store/load, but supplies no new coverage. ",
            "Use {detail:\"defer\"} instead to retain only a snapshot locator; await restore_context(locator,selectors) selects from that authenticated snapshot without reopening the file."
        ),
        "restore_context": RESTORE_CONTEXT,
        "search_context": SEARCH_CONTEXT,
        "context_search": "await search_context(pattern,{owners?,consumers?,...searchOptions}) takes up to 32 distinct owner/consumer result paths instead of preferred_paths. Hydrates by default unless disabled, counting, requesting excerpts with positive match_context, or an explicit result selects another shape. Priorities require hydration; check coverage and continuation as for search_files.",
        "pack_context_rows": "pack_context_rows(rows,columns) returns {columns,rows} with positional cells only for nonempty uniform rows with exactly the distinct named columns and no undefined cells; otherwise returns the original rows.",
        "retrieve_source": concat!(
            "await retrieve_source({exact,related?,relax?},{path?,glob?,hidden?,no_ignore?,max_per_file?}) searches 1–32 exact literals and up to 32 related literals. ",
            "Use exact_matches for exact hits; exact_complete must be true to treat a miss as absence. ",
            "With related and relax omitted, a complete miss for one plain phrase automatically looks up its distinct words (2–8 space-separated words of 3+ ASCII letters, lowercase or initial capital). ",
            "Use relax:false for exact-only lookup without suggestions. ",
            "Check related_search coverage for automatic suggestions or related_error on failure; combined coverage governs explicitly requested related hits. ",
            "When exact_fallback_scope is 'capped_files', exact_matches joins the capped and uncapped parts; the fallback receipt alone does not cover the whole scope. ",
            "With relax:true supply one exact phrase and no related terms; identifier words are also eligible. ",
            "selection:'relaxed' reports related_matches after a complete exact miss, never exact matches.",
        ),
        "boundary": "Coverage, current revision, and exact-byte identity are separate. For a repeated guard use the full hash of the matching representation; authenticate retained snapshots, not live raw prefixes."
    })
}
