//! Guarded edits, readback, and change review.

pub(super) const PUBLICATION: &str = concat!(
    "- Small exact edits: `text(await apply_patch_plan({replace:[{path,from,to},...]}))` needs no earlier rows or hashes. The host guards the current revision; each from must occur exactly once, or count times. Check success and changes_exact.\n",
    "- For other guarded UTF-8 edits, `const {patch,review,exact_postimages} = await apply_patch_plan(plan, beforeRows)` previews, publishes once and compares live endpoints with intended bytes or absence. ",
    "Use unmodified full read_files rows of originals and dependencies ([] for creates only), up to 32 rows and 32 distinct changes, 8 MiB readback. ",
    "One plan for all related edits: {update:[[path,hash,start,end,newLines],...], replace:[[path,hash,from,to,count?],...], add:[[path,content],...], remove:[[path,hash],...], guard:[[dependency,hash],...]}. ",
    "Use each original's full source_sha256. Lines are 1-based inclusive; newLines is an array of lines or a multi-line string, [] deletes lines. Malformed rows and rows that do not match beforeRows throw before anything is written. A patch refused at publication returns the same fields with exact_postimages and review.complete false and the cause in review.reason. ",
    r#"Start "after" with end N inserts after N original lines (0 at start). replace expects exactly count original matches (default 1). File removal requires authorization and is local only here. "#,
    "For inspection without publishing use `await preview_patch_plan(plan,beforeRows)`; check diagnostics and syntax_coverage for candidate Rust/Python parser advisories. ",
    "Never patch through a shell.\n",
    "- Check that patch.success and exact_postimages are true. If only success is, a file had changed since your revision: the patch is done, and patch.diagnostics shows that change. Correct only confirmed no-effect conflicts; if patch.draft_key is present, use load(patch.draft_key) and patch.reconciliation without dropping other intended rows or guards. ",
    "On a failed patch with outcome committed or unknown, inspect patch.manifest and patch.tool_failure.safe_next_actions; recover through the operation owner and reconcile affected files before another write. ",
    "On verification error inspect error.evidence; never replay a write. ",
    "Check review.complete (context preview), review.changes_complete (change preview), review.changes_recoverable, review.diagnostics and file.preservation separately. Clipping is not publication failure. ",
    "Show each review.files entry once with text(file); if file.has_more, show review_patch.pages(file,{remaining:true}).pages in order. ",
    "Missing headers require original rows and review.readbacks. ",
    "When review is unsupported, use diff_turn_changes and verify live endpoints separately.",
);

pub(super) const RECIPES: &str = concat!(
    "- Larger plans, small creates, dependency guards, raw publication and review: `/workflows/file_workflows`. ",
    "Preserve revision guards, ambiguity stops, readback and no replay.",
);

pub(super) fn file_workflows() -> serde_json::Value {
    const PREVIEW_SYNTAX: &str = concat!(
        "Explicit previews include advisory diagnostics and syntax_coverage per candidate path (compared, skipped, unsupported or unchanged). ",
        "Compare Rust/Python parser recovery on original and proposed text, from empty text for creates; removals and dependencies have no candidate. ",
        "An increase is a possible syntax_regression; skipped or unsupported is not clean coverage. ",
        "Neither preview success nor parsing proves correctness. Check publication diagnostics separately.",
    );
    serde_json::json!({
        "helpers": ["apply_patch_plan", "preview_patch_plan", "preview_replacements", "review_replacements",
            "review_patch", "review_patch.sections", "review_patch.pages", "review_patch.coverage", "apply_patch_plan.review", "diff_turn_changes",
            "create_verified_text", "verify_paths_absent",
            "write_scratch_files", "remove_scratch_files", "with_scratch_files"],
        "native": {"apply_patch": ["rules"]},
        "apply_patch_plan": concat!(
            "For guarded single-publication edits pass plan and beforeRows, not a preview wrapper. ",
            "The two-argument call returns {patch,review,exact_postimages:true} after native verification. Malformed rows, and rows whose hash, range or match count does not fit beforeRows, throw before anything is written. A patch refused at publication returns the same fields with exact_postimages:false and a review of {reason,complete:false,changes_complete:false,changes_recoverable:false,files:[]}; patch keeps the native receipt. If a file had changed since your revision and the edits were merged, patch.success is true beside exact_postimages:false and the same kind of review. ",
            "Pass explicit guard rows for dependencies; unused beforeRows do not automatically become guards. ",
            "Use resolved absolute or normal cwd-relative creates, local deletions only and complete original UTF-8 snapshots. ",
            "The one-argument call await apply_patch_plan(plan) returns the raw patch. ",
            "It automatically previews and verifies supported guarded edits using matching current-cell full reads, including creates without originals. ",
            "In that cell apply_patch_plan.review(patch) returns {status:'compared',review,exact_postimages:true} at publication or {status:'skipped'} if no comparison ran; after such a merge that also has review.reason. ",
            "Pass the original receipt unchanged. Other objects, including loaded receipts, return status:'unavailable'. Store the result itself for historical access. ",
            "Verification errors throw with evidence, never replay. ",
            "For skipped comparisons (including fresh literal objects, chained revisions and missing originals), check success, changes_exact and intended content yourself; use review_patch(patch,beforeRows) where supported. ",
            "For unsupported reviews inspect await diff_turn_changes(paths) and verify live endpoints separately. Never retry an uncertain write.",
        ),
        "apply_patch_plan_add": "For one standalone small file see create_verified_text. For coupled or larger creates use await apply_patch_plan({add:[[path,content]]}, []). Combine add with related update or replace rows on distinct paths in one plan; the builder emits edits before additions. Each content is exact well-formed UTF-8 text or an array of lines, each written with a final LF. Do not pass scratch {path,content} objects as tuples.",
        "apply_patch_plan_guard": "Include guard:[[dependencyPath,fullSourceSha256]] in the same plan as the edits. Guards check dependencies without changing them; they cannot stand alone or replace an edit's own guard. Count each guard toward the 256-row limit.",
        "create_verified_text": concat!(
            "await create_verified_text(path, content) creates one UTF-8 file of up to 64 KiB with a create-only patch and compares the exact bytes on disk. ",
            "It returns {patch,readback}; readback.readback_sha256 is the hash. A successful return already verifies the bytes: no second read is needed.",
        ),
        "verify_paths_absent": "await verify_paths_absent([path,...]) proves that 1–32 local paths do not exist. Use it instead of a read that is expected to fail; it throws if any absence is not established.",
        "replacements": ([
            "preview_replacements(beforeRows, edits) takes unmodified full original live UTF-8 rows and [path,from,to,count=1] tuples. Returns {plan,expected,diagnostics,syntax_coverage} without writing. ",
            "expected holds {path,key,source_sha256,text} for edited originals only, in beforeRows order; text is the intended content, not a readback. Counts are positive; all edits match the same originals. ",
            "A count mismatch names the matches, or the closest current lines when there is none. Refuses overlaps and unchanged files. ",
            "Unused originals become dependency guards. Limits: 32 files, 256 edits, 100000 sites, 8 Mi UTF-16 postimage units. ",
            "Pass plan and beforeRows to apply_patch_plan for publication with exact review. ",
            "After a raw publication use const {review,exact_postimages} = await review_replacements(patch,beforeRows,edits) for native review plus complete comparison with the intended text. ",
            "Check review.complete and review.changes_complete. On failure keep the evidence and do not replay. ",
            PREVIEW_SYNTAX,
        ].concat()),
        "diff_turn_changes": "await diff_turn_changes(paths?) reads context:turn-diff for this turn's tracked patch history only. Omit paths for all; use exact workspace-relative names, or the absolute path for a file outside the workspace, including either side of a move. Each file has path (= after), before, after and diff. Read file.changed in-cell for just the changed sections (same shape as review_patch, per-file limits). Check its own complete flag; missing/incomplete hunk evidence is not an empty edit. Missing paths (unmatched), skipped files beyond 128 (omitted) or bodies beyond 32768 UTF-16 units (omitted_bodies, marked diff_omitted:true) leave complete:false. Read result.all_files in-cell for all matched bodies, even oversized ones. These views are non-enumerable. store/load retains all_files and changed for an unmodified preview when the optional history fits the session quota. Check load(key).all_files; explicitly save required bodies or the full historical snapshot row (full_read_text) for guaranteed reuse. Partial and oversized snapshots are refused. Not live verification or command effects; check current endpoints separately.",
        "preview_patch_plan": ([
            "await preview_patch_plan(plan,beforeRows?) combines guarded updates (LF, CRLF or mixed LF/CRLF, with or without a final newline), replacements, exact creates, removals and dependencies across distinct paths. ",
            "Returns {ok,plan,expected,files,diagnostics,syntax_coverage}; expected contains {path,text,...} for edit targets only, grouped by operation, with null text for removal; match them by path, not index. ",
            "No filesystem checks or writes; use returned plan for guarded publication. Omission uses current-cell full reads. ",
            PREVIEW_SYNTAX,
        ].concat()),
        "scratch": "Use with_scratch_files(files,work) for 1–32 create-only UTF-8 {path,content} files under .local/scratch (workers: the repository’s .local/scratch/<assignment_id>). Or await write_scratch_files(files), then await remove_scratch_files(relativeNames?). write_scratch_files also replaces a file that this session created, in any cell, while it still holds exactly what was written; every other existing file is refused. Without names, removal covers this cell's files; name files from earlier cells. Replacement and cleanup require the original native object, endpoint and bytes. Names are relative to that directory; the work callback of with_scratch_files receives the directory, and cleanup runs before the call returns. Claims are consumed before dispatch; guarded patches remain tracked. On cancellation inspect receipts and paths; never assume rollback.",
        "apply_patch_plan_replace": concat!(
            "Use replace:[[path,source_sha256,from,to,count?], ...] with the full original hash for revision-dependent edits. Only for exact literals independent of a prior revision, replace:[{path,from,to,count?}] acquires fresh native checksums before publication. Use update:[[path,source_sha256,start,end,lines], ...] for known inclusive ranges of original lines, disjoint and in any order. lines is an array with one line per element or one multi-line string, split at LF and CRLF; the edited file keeps its own line endings. One final newline closes the last line, so \"a\\n\\n\" is a line and a blank line. An empty string inserted after a line is one blank line. Refused: an empty string for an inclusive range, a lone CR, NUL, a line break inside an array element, and an array where only some elements end in a newline. [] deletes an inclusive range using hash-checked original lines; missing lines and empty insertions reject. To delete literal matches use the empty string. [path,source_sha256,\"after\",N,lines] inserts after N original lines (0 through line count); inserts at one gap keep input order and precede a replacement beginning at N+1. Interleaved edits to the same path and revision form one update sorted by original line. Use one spelling per file. replace tuples with the same hash as the update rows of that file are published as ranges of that original and appear as update rows in returned plans and drafts; their counts are checked first, and rows that overlap, or whose line endings a range cannot reproduce, are refused. Fresh {path,...} literals cannot share a file with update rows. Changed guards start new hunks; literals require one original revision. Omitted or malformed tuple guards are not inferred. On an exact no-effect failure, load(result.draft_key) if returned, reconcile only rejected tuples against their guards and explicitly submit corrected work. reconciliation identifies zero-based draft rows with observed revision conflicts when a failed update manifest binds the first wire hunk to an unchanged endpoint and the submitted patch or source URI is verified, or diagnostics bind the original path. ",
            "File guard and removal conflicts also use native revision_guard_conflicts for the exact submitted path and expected hash, with verified input or original URI. ",
            "observed is a full hash, or null with observed_state absent. ",
            "Chained intermediate guards are not disk revisions. ",
            "Unknown paths remain unverified. draft_error means retention failed. Never auto-replay. Reject missing markers or empty extractions; verify the recovered files, edit counts and content before retiring the original with deleteStored(key).",
        ),
        "apply_patch_plan_remove": "For authorized file removals, include remove: [[path, source_sha256], ...] in the same apply_patch_plan call. Each removal contributes a full-hash guard before all edits and a native delete hunk. Do not repeat the same removal guard in guard.",
        "plan_limits": "Up to 256 edit and guard rows per plan, under full original source_sha256 guards. For forms outside the plan API use the registered tools.apply_patch(patchText) with the *** Begin Patch envelope, never shell patches.",
        "review_patch": {
            "signature": "const review = await review_patch(patch, before);",
            "inputs": "Read-only after await apply_patch_plan(plan) or tools.apply_patch. Pass its unmodified native result and the original read_files(paths,{full:true}) rows (including rows saved with store/load) for updates, deletes and move sources. Missing rows use recent full reads by native URI and original digest (32 files in-cell, up to 256 revisions across cells, about 8 MiB each cache). before_admission identifies native, manifest_digest, cell or session evidence. Modified source bytes fail closed. Use those source_sha256 guards in the plan. No before row for a create. Up to 32 distinct committed UTF-8 changes, one publication per endpoint. Local deletes and moves to vacant destinations verify absence; review.absences holds observations, readbacks use null for deletes and destination rows for moves.",
            "result": "Reads the actual committed paths once, checks the original and current bytes against native endpoint and write identities, and shows paired native hunks including context. One-based start and count; count zero denotes a gap before start. Each file also has a non-enumerable changed view {complete,sections,omitted?,reason?} excluding unchanged context. review.complete covers context; review.changes_complete covers all changed views. Check both in-cell. A complete changed view covers all edits even when context is clipped: native coordinates, unchanged gaps and tails were checked against both snapshots. For an added or deleted file both views are the same. text(file) may show changed_sections instead of context when the original neighborhood was shown this cell or only changes are complete. Show each edit once, adding only missing context or changes. Full contextual sections are preserved. Missing bodies remain marked. Unchanged paths have no readback. file.preservation?.relocated lists unique identical moved blocks as {before, after, lines} (one-based starts, 8+ lines, bounded snapshots). Check file.preservation?.unavailable for limits; review control flow and scope manually. Coverage is not semantic approval. Each view has its own header and body limits (128 sections and 32768 UTF-16 text units total). For all edit bodies review_patch.sections(file) returns an array in order including overflow, without new reads (not an object with a sections field). It uses complete context if change headers are missing and throws if neither is available. file.remaining_changes is a count; file.changed.remaining holds only the omitted bodies. Check review.diagnostics for syntax, skipped checks and conflict markers when present. For missing coverage inspect before and review.readbacks, the non-enumerable full read_files rows in files order (null for deletes). store/load of an intact review retains both hidden views against the session quota; no automatic store keys. Saved snapshots are historical, not freshness proof. A readback's path is absolute: use row.path for edits. source_batch display queries also accept an unambiguous cwd_relative_path. Identical relocated lines do not prove behavior.",
            "pages": concat!(
                "review_patch.pages(file) renders review_patch.sections(file) as {view,pages} in native order. ",
                "When neither preview fits, text(file) shows change_page_0 if budget allows; has_more is true when pages are still needed, from next_page (which can be 0). ",
                "Pass {remaining:true} for only those outstanding change pages after showing the file, with no manual slicing. It returns no pages without a pending continuation. ",
                "Concatenate pages without separators. Each page uses at most 32768 UTF-16 units and 128 hunks; a long line may span pages. ",
                "The pages hold changes only unless view is context (whole paired context blocks, not minimal changes). ",
                "No new reads or proof of freshness. Check diagnostics and preservation separately."
            ),
            "coverage": concat!(
                "review.changes_recoverable and file.changes_recoverable cover all edits via the complete change view, ordered overflow or complete context. ",
                "False on refusal or missing coverage. Neither preview completeness, relocation analysis, freshness nor human review is implied. ",
                "review_patch.coverage(file,pages=[]) compares an ordered string array from page zero against the verified snapshot sections of an intact review. ",
                "Returns {view,complete,matched_pages,total_pages,remaining?,mismatch_at?}; remaining is the zero-based half-open page range [start,end) after the matching prefix. ",
                "For a paged file pass [...(file.change_page_0 ? [file.change_page_0] : []), ...review_patch.pages(file,{remaining:true}).pages]. ",
                "Extra or altered pages are incomplete. Missing evidence returns complete:false with reason; changed sections can throw. No reads."
            ),
            "failure": "Unsupported or uncertain receipts, mismatches and read failures throw with cause and evidence including patch, before and available readbacks. Preserve evidence; never replay the write."
        },
        "boundary": "Declare exact preimages, guards and readbacks. No replay after uncertain or committed effects."
    })
}
