//! Guarded edits, readback, and change review.

pub(super) const PUBLICATION: &str = concat!(
    "- For guarded UTF-8 edits, `const {patch,review,exact_postimages} = await apply_patch_plan(plan, beforeRows)` previews, publishes once and compares live endpoints with intended bytes or absence. ",
    "Use unmodified full read_files rows of originals and dependencies ([] for creates only), up to 32 rows and 32 distinct changes, 8 MiB readback. ",
    "One plan for all related edits: {update:[[path,hash,start,end,newLines],...], replace:[[path,hash,from,to,count?],...], add:[[path,content],...], remove:[[path,hash],...], guard:[[dependency,hash],...]}. ",
    "Use each original's full source_sha256. Lines are 1-based inclusive; newLines is an array of lines or a multi-line string, [] deletes lines. A refusal returns the same fields with exact_postimages and review.complete false and the cause in review.reason. ",
    r#"Start "after" with end N inserts after N original lines (0 at start). replace expects exactly count original matches (default 1). File removal requires authorization and is local only here. "#,
    "For inspection without publishing use `await preview_patch_plan(plan,beforeRows)`. Never patch through a shell.\n",
    "- Check patch.success and exact_postimages. Correct only confirmed no-effect conflicts; if patch.draft_key is present, use load(patch.draft_key) and patch.reconciliation without dropping other intended rows or guards. ",
    "On a failed patch with outcome committed or unknown, inspect patch.manifest and patch.tool_failure.safe_next_actions; recover through the operation owner and reconcile affected files before another write. ",
    "On verification error inspect error.evidence; never replay a write. ",
    "Check review.complete, review.changes_complete, review.diagnostics and file.preservation independently. ",
    "Show each review.files entry once with text(file); if file.has_more, show review_patch.pages(file,{remaining:true}).pages in order. ",
    "Missing headers require original rows and review.readbacks. ",
    "When review is unsupported, use diff_turn_changes and verify live endpoints separately.",
);

pub(super) const RECIPES: &str = concat!(
    "- Advanced or larger plans, specialized standalone edits (exact lines, generated literals and small creates), dependency guards, staging, raw publication and review: `/workflows/file_workflows`. ",
    "Preserve revision guards, ambiguity stops, readback and no replay.",
);

pub(super) fn file_workflows() -> serde_json::Value {
    serde_json::json!({
        "edit_recipes": [
            concat!(
                "- For an exact literal replacement on a generated or minified file, call `await apply_literal_edits(from, to, [{path, count: 1}])` to acquire the digest, apply the guarded change and verify the result without transferring the whole source. ",
                "Supply `source_sha256` when the edit depends on a previously observed revision.",
            ),
            concat!(
                "- For an authorized edit naming one existing local file and two distinct nonempty exact lines, with clear no-op and ambiguity handling, call `await guarded_line(path, before, after, {expected_source_sha256})` in the same cell (omit the last argument only for revision-independent work); do not reimplement it. ",
                "Use complete `VERIFIED` or `UNCHANGED` content when needed. ",
                "On `AMBIGUOUS`, stop without switching edit forms; on refusal or failed readback preserve evidence and do not retry the write. ",
                "Contract: `/workflows/file_workflows/guarded_line` in `",
                exec_reference_locator!(),
                "`.",
            ),
            concat!(
                "- For new UTF-8 artifacts use `await create_verified_text(path, content)` (create-only patch + exact byte readback; returns `{patch,readback}`); use `await verify_file_bytes(path, textOrUint8Array)` for an existing output. ",
                "Exact readback receipts include `readback_sha256`. ",
                "Both are bounded to 64 KiB. ",
                "For a raw prefix bound to a prior original-byte digest, use await read_verified_prefix(path,{source_sha256,length?}) (one complete raw read up to 64 KiB; default prefix 3 bytes). ",
                "For one-shot stdin and saving separate command streams, see /workflows/processes/finish_stdin and /workflows/processes/save_command_streams. ",
                "Use `await verify_paths_absent([path,...])` for absence rather than a read expected to fail. ",
                "For grouped create + readback use `await create_verified_texts([[path,text], ...])` (returns `{patch,readbacks}`, one patch, 64 KiB total); use `readbacks[i].readback_sha256` for each verified file, also with `save_command_streams`. ",
                "A successful return already verifies the bytes; no second read is needed. ",
                "`apply_patch_plan` also supports line arrays and mixed edits. ",
                "Include `remove:[[path,source_sha256], ...]` in the same plan for authorized file removals; it emits the native guard and delete hunk.",
            ),
        ],
        "helpers": ["guarded_line", "apply_literal_edits", "apply_patch_plan", "stage_patch_plan", "review_patch", "diff_turn_changes", "verify_paths_absent",
            "apply_patch_plan.review", "review_patch.sections", "review_patch.pages", "preview_patch_plan",
            "write_scratch_files", "remove_scratch_files", "with_scratch_files",
            "verify_file_bytes", "read_verified_prefix", "create_verified_text",
            "create_verified_texts", "verify_published_bytes", "replace_with_compensation",
            "ensure_json_value"],
        "native": {"apply_patch": ["rules"]},
        "apply_patch_plan": concat!(
            "For guarded single-publication edits pass plan and beforeRows, not a preview wrapper. ",
            "The two-argument call returns {patch,review,exact_postimages:true} after native verification; a refusal returns the same fields with exact_postimages:false and a review of {reason,complete:false,changes_complete:false,files:[]}; patch keeps the native receipt. ",
            "Pass explicit guard rows for dependencies; unused beforeRows do not automatically become guards. ",
            "Use resolved absolute or normal cwd-relative creates, local deletions only and complete original UTF-8 snapshots. ",
            "The one-argument call await apply_patch_plan(plan) returns the raw patch. ",
            "It automatically previews and verifies supported guarded edits using matching current-cell full reads, including creates without originals. ",
            "After exact success inspect apply_patch_plan.review(patch) in the same cell for {review,exact_postimages:true} at publication; verification errors throw with evidence, never replay. ",
            "If undefined (missing originals, fresh literal objects, chained revisions or other unsupported forms), check success, changes_exact and guard preservation. ",
            "After exact success without an automatic review call review_patch(patch,beforeRows) where supported; compare intended content separately. ",
            "For unsupported reviews inspect await diff_turn_changes(paths) and verify live endpoints separately. Never retry an uncertain write.",
        ),
        "apply_patch_plan_add": "For standalone small creates use the verified text recipes above. For coupled or larger creates use await apply_patch_plan({add:[[path,content]]}, []). Combine add with related update or replace rows on distinct paths in one plan; the builder emits edits before additions. Each content is exact well-formed UTF-8 text or an array of lines, each written with a final LF. Do not pass scratch {path,content} objects as tuples.",
        "apply_patch_plan_guard": "Include guard:[[dependencyPath,fullSourceSha256]] in the same plan as the edits. Guards check dependencies without changing them; they cannot stand alone or replace an edit's own guard. Count each guard toward the 256-row limit.",
        "ensure_json_value": concat!(
            "await ensure_json_value({path,pointer,value,expected_source_sha256}) updates an existing JSON scalar of the same type at an RFC 6901 pointer. ",
            "Numbers must be safe integers. Omit the full original hash only for revision-independent work. ",
            "Returns {status,value,source_sha256}: 'unchanged' without a write or 'verified' after guarded replacement and readback bound to the committed file. ",
            "Preserve any failure evidence; never retry an uncertain or committed write.",
        ),
        "verify_published_bytes": "await verify_published_bytes(patch, [[absolutePath,textOrUint8Array],...]) verifies every endpoint of an unmodified native, exact committed add/update receipt. Declare 1–32 distinct absolute native paths, each at most 64 KiB of UTF-8 text or bytes. No moves or deletes. Returns {patch,readbacks}; inspect error.evidence for incomplete verification. Never replay the write.",
        "apply_literal_edits": "await apply_literal_edits(from, to, [{path, source_sha256?, count?}]). For exact literal edits in generated or minified files, omit source_sha256 to stream an original-byte SHA-256 with inspect_files/checksum; keep an existing required hash when the edit depends on that revision. The helper runs one native count- and hash-guarded patch and independently verifies final digests for all targets, including no-ops, without a text snapshot. Check success and readbacks, not just promise settlement. On refusal or unverified readback, do not retry.",
        "diff_turn_changes": "await diff_turn_changes(paths?) reads context:turn-diff for this turn's tracked patch history only. Requires a selected environment with full read access. Omit paths for all; use exact workspace-relative names, or the absolute path for a file outside the workspace, including either side of a move. Each file has path (= after), before, after and diff. Read file.changed in-cell for just the changed sections (same shape as review_patch, per-file limits). Check its own complete flag; missing/incomplete hunk evidence is not an empty edit. Missing paths (unmatched), skipped files beyond 128 (omitted) or bodies beyond 32768 UTF-16 units (omitted_bodies, marked diff_omitted:true) leave complete:false. Read result.all_files in-cell for all matched bodies, even oversized ones. These views are non-enumerable. store/load retains all_files and changed for an unmodified preview when the optional history fits the session quota. Check load(key).all_files; explicitly save required bodies or the full historical snapshot row (full_read_text) for guaranteed reuse. Partial, mixed-environment and oversized snapshots are refused. Not live verification or command effects; check current endpoints separately.",
        "stage_patch_plan": "await stage_patch_plan(newKey, options, priorKey?) stores an unpublished guarded draft, optionally appending rows to another staged draft under a new key. Same limits and ordering as apply_patch_plan. Inspect load(newKey) before authorized publication via await apply_patch_plan(load(newKey)). No automatic publication, rebase or retry. Session storage limits apply. Not proof of freshness or successful preflight.",
        "preview_patch_plan": "await preview_patch_plan(plan,beforeRows?) combines guarded updates (LF, CRLF or mixed LF/CRLF, with or without a final newline), replacements, exact creates, removals and dependencies across distinct paths. Returns {ok,plan,expected,files}; expected contains {path,text,...} for edit targets only, grouped by operation, with null text for removal; match them by path, not index. No filesystem checks or writes; use returned plan for guarded publication. Omission uses current-cell full reads. preview_replacements treats unused originals as dependency guards.",
        "scratch": "Use with_scratch_files(files,work) for 1–32 create-only UTF-8 {path,content} files under .local/scratch. Or await write_scratch_files(files), then await remove_scratch_files(relativeNames?). write_scratch_files also replaces a file that this session created, in any cell, while it still holds exactly what was written; every other existing file is refused. Without names, removal covers this cell's files; name files from earlier cells. Replacement and cleanup require the original native object, endpoint and bytes. Names are relative to that directory; the work callback of with_scratch_files receives the directory, and cleanup runs before the call returns. Finish cleanup before a final compilation. Claims are consumed before dispatch; guarded patches remain tracked. On cancellation inspect receipts and paths; never assume rollback.",
        "apply_patch_plan_replace": "Use replace:[[path,source_sha256,from,to,count?], ...] with the full original hash for revision-dependent edits. Only for exact literals independent of a prior revision, replace:[{path,from,to,count?}] acquires fresh native checksums before publication. Use update:[[path,source_sha256,start,end,lines], ...] for known inclusive ranges of original lines, disjoint and in any order. lines is an array with one line per element or one multi-line string, split at LF and CRLF; the edited file keeps its own line endings. One final newline closes the last line, so \"a\\n\\n\" is a line and a blank line. An empty string inserted after a line is one blank line. Refused: an empty string for an inclusive range, a lone CR, NUL, a line break inside an array element, and an array where only some elements end in a newline. [] deletes an inclusive range using hash-checked original lines; missing lines and empty insertions reject. To delete literal matches use the empty string. [path,source_sha256,\"after\",N,lines] inserts after N original lines (0 through line count); inserts at one gap keep input order and precede a replacement beginning at N+1. Interleaved edits to the same path and revision form one update sorted by original line. Use one spelling per file. replace tuples with the same hash as the update rows of that file are published as ranges of that original and appear as update rows in returned plans and drafts; their counts are checked first, and rows that overlap, or whose line endings a range cannot reproduce, are refused. Fresh {path,...} literals cannot share a file with update rows. Changed guards start new hunks; literals require one original revision. Omitted or malformed tuple guards are not inferred. On an exact no-effect failure, load(result.draft_key) if returned, reconcile only rejected tuples against their guards and explicitly submit corrected work. reconciliation identifies zero-based draft rows with observed revision conflicts when a failed update manifest binds the first wire hunk to an unchanged endpoint and the submitted patch or source URI is verified, or diagnostics bind the original path; chained intermediate guards are not disk revisions. Unknown paths remain unverified. draft_error means retention failed. Never auto-replay. Reject missing markers or empty extractions; verify the recovered files, edit counts and content before retiring the original with deleteStored(key).",
        "apply_patch_plan_remove": "For authorized file removals, include remove: [[path, source_sha256], ...] in the same apply_patch_plan call. Each removal contributes a full-hash guard before all edits and a native delete hunk. Do not repeat the same removal guard in guard.",
        "plan_limits": "Up to 256 edit and guard rows per plan, under full original source_sha256 guards. For forms outside the plan API use the registered tools.apply_patch(patchText) with the *** Begin Patch envelope, never shell patches.",
        "review_patch": {
            "signature": "const review = await review_patch(patch, before);",
            "inputs": "Read-only after await apply_patch_plan(plan) or tools.apply_patch. Pass its unmodified native result and the original read_files(paths,{full:true}) rows (including rows saved with store/load) for updates, deletes and move sources. Missing rows use recent full reads by native URI, environment and original digest (32 files in-cell, up to 256 revisions across cells, about 8 MiB each cache). before_admission identifies native, manifest_digest, cell or session evidence. Modified source bytes fail closed. Use those source_sha256 guards in the plan. No before row for a create. Up to 32 distinct committed UTF-8 changes, one publication per endpoint. Local deletes and moves to vacant destinations verify absence; review.absences holds observations, readbacks use null for deletes and destination rows for moves.",
            "result": "Reads the actual committed paths once, checks the original and current bytes against native endpoint and write identities, and shows paired native hunks including context. One-based start and count; count zero denotes a gap before start. Each file also has a non-enumerable changed view {complete,sections,omitted?,reason?} excluding unchanged context. review.complete covers context; review.changes_complete covers all changed views. Check both in-cell. A complete changed view covers all edits even when context is clipped: native coordinates, unchanged gaps and tails were checked against both snapshots. For an added or deleted file both views are the same. text(file) may show changed_sections instead of context when the original neighborhood was shown this cell or only changes are complete. Show each edit once, adding only missing context or changes. Full contextual sections are preserved. Missing bodies remain marked. Unchanged paths have no readback. file.preservation?.relocated lists unique identical moved blocks as {before, after, lines} (one-based starts, 8+ lines, bounded snapshots). Check file.preservation?.unavailable for limits; review control flow and scope manually. Coverage is not semantic approval. Each view has its own header and body limits (128 sections and 32768 UTF-16 text units total). For all edit bodies review_patch.sections(file) returns an array in order including overflow, without new reads (not an object with a sections field). It uses complete context if change headers are missing and throws if neither is available. file.remaining_changes is a count; file.changed.remaining holds only the omitted bodies. Check review.diagnostics for syntax, skipped checks and conflict markers when present. For missing coverage inspect before and review.readbacks, the non-enumerable full read_files rows in files order (null for deletes). store/load of an intact review retains both hidden views against the session quota; no automatic store keys. Saved snapshots are historical, not freshness proof. A readback's path is absolute: use row.path for edits. source_batch display queries also accept an unambiguous cwd_relative_path. Identical relocated lines do not prove behavior.",
            "pages": concat!(
                "review_patch.pages(file) renders review_patch.sections(file) as {view,pages} in native order. ",
                "When neither preview fits, text(file) shows change_page_0 if budget allows; has_more is true when pages are still needed, from next_page (which can be 0). ",
                "Pass {remaining:true} for only those outstanding change pages after showing the file, with no manual slicing. It returns no pages without a pending continuation. ",
                "Concatenate pages without separators. Each page uses at most 32768 UTF-16 units and 128 hunks; a long line may span pages. ",
                "Pass {preferred:true} instead for adaptive context. By default, changes only unless view is context (whole paired context blocks, not minimal changes). ",
                "No new reads or proof of freshness. Check diagnostics and preservation separately."
            ),
            "failure": "Unsupported or uncertain receipts, mismatches and read failures throw with cause and evidence including patch, before and available readbacks. Preserve evidence; never replay the write."
        },
        "guarded_line": {
            "signature": "await guarded_line(path, before, after, {expected_source_sha256} = {})",
            "input": "One local relative or absolute file path; two distinct, nonempty lines without CR, LF or NUL. Do not use virtual locators, UNC/device paths or drive-relative paths. An optional full SHA-256 must match the complete current snapshot.",
            "results": {
                "VERIFIED": "The unique old line was replaced in one hash-guarded patch and exact readback matched. Returns content, path, environment_id, before_sha256 and source_sha256.",
                "UNCHANGED": "The old line was absent and the new line occurred once. Returns current content, path, environment_id and source_sha256 without writing.",
                "AMBIGUOUS": "Either line repeated or both were present. No write; stop without switching edit forms."
            },
            "failure": "Missing line, incomplete snapshot, stale input, patch refusal or readback failure throws. Preserve available evidence, including the patch receipt after commit; never retry the write."
        },
        "replace_with_compensation": {
            "signature": "await replace_with_compensation({path, source_sha256, text, guard?, check})",
            "input": "A full original-byte SHA-256 and one existing nonempty UTF-8 file. Each version is bounded to 64 KiB. Optional guard rows are [path, source_sha256]. Call only when restoration is authorized.",
            "results": {
                "unchanged": "Exact bytes already match; check was not called.",
                "verified": "Check returned true and the new bytes were read back.",
                "compensated": "Check returned false; a reverse patch guarded by native object, endpoint and post-write hash restored and verified the preimage. This is not success of the original action."
            },
            "failure": "Unconfirmed write, indeterminate check or failed readback throws with available receipts. Do not retry or infer rollback."
        },
        "boundary": "Declare exact preimages, guards and readbacks. No replay after uncertain or committed effects; compensation requires authorization and an explicit negative check."
    })
}
