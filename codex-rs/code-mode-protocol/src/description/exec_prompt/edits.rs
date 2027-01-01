//! Guarded edits, readback, and change review.

pub(super) const PUBLICATION: &str = concat!(
    "- Edit files with `text(await apply_patch_plan({replace:[{path,from,to,count?},...], update:[[path,hash,start,end,newLines],...], add:[[path,content],...], remove:[[path,hash],...], guard:[[dependency,hash],...]}))`. ",
    "It checks the plan, publishes it once, compares the files with the plan and prints every change. Put all related edits into one plan, up to 256 rows. ",
    "replace needs no earlier read: from must occur exactly count times (default 1). ",
    "update lines are 1-based inclusive; newLines is an array of lines or a multi-line string, [] deletes lines. ",
    r#"Start "after" with end N inserts after N original lines (0 at start); start N+1 with end N does the same. "#,
    "hash is the source_sha256 of the original or its printed 12 digits; without it the file must still be as you last read it in full. ",
    "File removal requires authorization and is local only here. Never patch through a shell.\n",
    "- It returns {success,outcome,exact_postimages,patch,review}. A refused plan writes nothing, says why and holds later commands and patches of a script that does not test success. ",
    "Correct only what the refusal names, without dropping other intended rows or guards. ",
    "If outcome is committed or unknown after a failure, inspect patch.manifest and patch.tool_failure.safe_next_actions and reconcile the files before another write; never replay a write. ",
    "To look at a plan without publishing it use `await preview_patch_plan(plan)`.",
);

pub(super) const RECIPES: &str = concat!(
    "- Creates, guards, raw patches, renames, review and scratch files: `/workflows/file_workflows`. ",
    "Preserve revision guards, ambiguity stops, readback and no replay.",
);

pub(super) fn file_workflows() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["apply_patch_plan", "preview_patch_plan",
            "review_patch", "review_patch.sections", "review_patch.pages", "review_patch.coverage", "diff_turn_changes",
            "write_scratch_files", "remove_scratch_files", "with_scratch_files"],
        "native": {"apply_patch": ["rules"]},
        "apply_patch_plan": concat!(
            "await apply_patch_plan(plan, beforeRows?) returns {success,outcome,exact_postimages,patch,review}; patch is the native receipt and its fields can be read on the result too. text(result) prints the outcome, every change with its lines and the diagnostics. ",
            "KD4 takes the originals from this session's reads or reads them. beforeRows, unmodified read_files rows, makes a row that does not fit them throw before anything is written; otherwise a plan that does not fit is refused with the reason. ",
            "exact_postimages:true means that every file was compared with the planned text and every removal was proven. It is false on a refusal, and when a file had changed since your revision and the edits were merged: then success is true, patch.diagnostics shows that change and the patch is done. ",
            "changed_since_read names files that this cell read, did not edit and that someone else has changed. ",
            "Above 256 files or 8 MiB, or when one file is edited in several revisions, the written bytes are compared by their hash and review.complete is false. ",
            "A failed comparison after the write throws with evidence; never replay it.",
        ),
        "apply_patch_plan_add": "add:[[path,content],...] or [{path,content},...] creates files; an existing file is refused. content is exact well-formed UTF-8 text or an array of lines, each written with a final LF. Combine it with related update or replace rows on distinct paths in one plan. The bytes on disk are compared: no second read is needed.",
        "apply_patch_plan_guard": "Include guard:[[dependencyPath,source_sha256]] in the same plan as the edits to refuse them if a file they rely on has changed. Guards cannot stand alone or replace an edit's own guard.",
        "preview_patch_plan": concat!(
            "await preview_patch_plan(plan,beforeRows?) checks the same plan without a write. ",
            "Returns {ok,plan,expected,files,diagnostics,syntax_coverage}; expected contains {path,text,...} for edit targets only, grouped by operation, with null text for removal; match them by path, not index. ",
            "syntax_coverage compares Rust/Python parser recovery on original and proposed text per path (compared, skipped, unsupported or unchanged); an increase is a possible syntax_regression. Neither preview success nor parsing proves correctness. Every publication reports the same diagnostics by itself.",
        ),
        "diff_turn_changes": "await diff_turn_changes(paths?) reads context:turn-diff for this turn's tracked patch history only. Omit paths for all; use exact workspace-relative names, or the absolute path for a file outside the workspace, including either side of a move. Each file has path (= after), before, after and diff. Read file.changed in-cell for just the changed sections (same shape as review_patch, per-file limits). Check its own complete flag; missing/incomplete hunk evidence is not an empty edit. Missing paths (unmatched), skipped files beyond 128 (omitted) or bodies beyond 32768 UTF-16 units (omitted_bodies, marked diff_omitted:true) leave complete:false. Read result.all_files in-cell for all matched bodies, even oversized ones. These views are non-enumerable. store/load retains all_files and changed for an unmodified preview when the optional history fits the session quota. Check load(key).all_files; explicitly save required bodies or the full historical snapshot row (full_read_text) for guaranteed reuse. Partial and oversized snapshots are refused. Not live verification or command effects; check current endpoints separately.",
        "scratch": "Use with_scratch_files(files,work) for 1–32 create-only UTF-8 {path,content} files under .local/scratch (workers: the repository’s .local/scratch/<assignment_id>). Or await write_scratch_files(files), which also replaces a file that this session created while it still holds exactly what was written; every other existing file is refused. await remove_scratch_files(names?) removes the named files, or every one of this session that still holds what was written. Names are relative to that directory; the work callback of with_scratch_files receives the directory, and cleanup runs before the call returns. On cancellation inspect receipts and paths; never assume rollback.",
        "apply_patch_plan_replace": concat!(
            "A replace row without a hash takes the current file; [path,source_sha256,from,to,count?] refuses another revision. Line endings of from and to are matched to the file when only they differ. To delete literal matches use the empty string for to. ",
            "Use update for known inclusive ranges of original lines, disjoint and in any order. lines is an array with one line per element or one multi-line string, split at LF and CRLF; the edited file keeps its own line endings. One final newline closes the last line, so \"a\\n\\n\" is a line and a blank line. An empty string inserted after a line is one blank line. Refused: an empty string for an inclusive range, a lone CR, NUL, a line break inside an array element, and an array where only some elements end in a newline. Inserts at one gap keep input order and precede a replacement beginning at N+1. ",
            "Rows that edit one revision of a file are published together; their counts are checked first, and rows that overlap, or whose line endings a range cannot reproduce, are refused. ",
            "When a file has changed since the named revision, separate changes are merged and a real conflict is refused with both versions shown. ",
            "On an exact no-effect failure, load(patch.draft_key) if returned holds the whole plan; patch.reconciliation names the conflicting rows by index with the observed hash, or null with observed_state absent. Unknown paths remain unverified. Never auto-replay.",
        ),
        "apply_patch_plan_remove": "For authorized file removals, include remove:[[path, source_sha256], ...] in the same apply_patch_plan call. Each removal contributes a full-hash guard before all edits. Do not repeat it in guard.",
        "plan_limits": "Up to 256 edit and guard rows per plan. For renames and other forms outside the plan API use the registered tools.apply_patch(patchText) with the *** Begin Patch envelope, never shell patches.",
        "review_patch": {
            "signature": "const review = await review_patch(patch, before);",
            "inputs": "Read-only review of a raw tools.apply_patch result, also with moves; apply_patch_plan already returns one. Pass its unmodified result and the original read_files(paths) rows (including rows saved with store/load) for updates, deletes and move sources. Missing rows use recent full reads by native URI and original digest. before_admission identifies native, manifest_digest, cell or session evidence. Modified source bytes fail closed. No before row for a create. Up to 256 distinct committed UTF-8 changes, one publication per endpoint. Local deletes and moves to vacant destinations verify absence; review.absences holds observations, readbacks use null for deletes and destination rows for moves.",
            "result": "Reads the actual committed paths once, checks the original and current bytes against native endpoint and write identities, and shows paired native hunks including context. One-based start and count; count zero denotes a gap before start. Each file also has a non-enumerable changed view {complete,sections,omitted?,reason?} excluding unchanged context. review.complete covers context; review.changes_complete covers all changed views. Check both in-cell. A complete changed view covers all edits even when context is clipped: native coordinates, unchanged gaps and tails were checked against both snapshots. For an added or deleted file both views are the same. text(file) may show changed_sections instead of context when the original neighborhood was shown this cell or only changes are complete. Full contextual sections are preserved. Missing bodies remain marked. Unchanged paths have no readback. file.preservation?.relocated lists unique identical moved blocks as {before, after, lines} (one-based starts, 8+ lines, bounded snapshots). Check file.preservation?.unavailable for limits; review control flow and scope manually. Coverage is not semantic approval. Each view has its own header and body limits (128 sections and 32768 UTF-16 text units total). For all edit bodies review_patch.sections(file) returns an array in order including overflow, without new reads (not an object with a sections field). It uses complete context if change headers are missing and throws if neither is available. file.remaining_changes is a count; file.changed.remaining holds only the omitted bodies. Check review.diagnostics for syntax, skipped checks and conflict markers when present. For missing coverage inspect before and review.readbacks, the non-enumerable full read_files rows in files order (null for deletes). store/load of an intact review retains both hidden views against the session quota; no automatic store keys. Saved snapshots are historical, not freshness proof. A readback's path is absolute: use row.path for edits. Identical relocated lines do not prove behavior.",
            "pages": concat!(
                "review_patch.pages(file) renders the changes that text(file) does not show as {view,pages} in native order, with no manual slicing. ",
                "When neither preview fits, text(file) shows change_page_0 if budget allows; has_more is true when pages are still needed, from next_page (which can be 0). ",
                "pages is empty with shown_in_file:true when text(file) shows every change; for all edit bodies use review_patch.sections(file). ",
                "Concatenate pages without separators. Each page uses at most 32768 UTF-16 units and 128 hunks; a long line may span pages. ",
                "The pages hold changes only unless view is context (whole paired context blocks, not minimal changes). ",
                "No new reads or proof of freshness. Check diagnostics and preservation separately."
            ),
            "coverage": concat!(
                "review.changes_recoverable and file.changes_recoverable cover all edits via the complete change view, ordered overflow or complete context. ",
                "False on refusal or missing coverage. Neither preview completeness, relocation analysis, freshness nor human review is implied. ",
                "review_patch.coverage(file,pages=[]) compares an ordered string array from page zero against the verified snapshot sections of an intact review. ",
                "Returns {view,complete,matched_pages,total_pages,remaining?,mismatch_at?}; remaining is the zero-based half-open page range [start,end) after the matching prefix. ",
                "For a paged file pass [...(file.change_page_0 ? [file.change_page_0] : []), ...review_patch.pages(file).pages]. ",
                "Extra or altered pages are incomplete. Missing evidence returns complete:false with reason; changed sections can throw. No reads."
            ),
            "failure": "Unsupported or uncertain receipts, mismatches and read failures throw with cause and evidence including patch, before and available readbacks. Preserve evidence; never replay the write."
        },
        "boundary": "Declare exact preimages, guards and readbacks. No replay after uncertain or committed effects."
    })
}