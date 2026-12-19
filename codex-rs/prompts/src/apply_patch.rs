/// Authoring instructions included in the model-visible `apply_patch` tool description.
pub const APPLY_PATCH_TOOL_INSTRUCTIONS: &str =
    r#"Operation headers:

- `*** Add File: <path>`: create a file; prefix every content line with `+`. For exact UTF-8 text, use a single body line `@@ codex-text <JSON string>` instead. It preserves CRLF, BOM and final-newline state; the same create-only rule applies.
- `*** Delete File: <path>`: delete a file; no body follows.
- `*** Update File: <path>`: patch a file with one or more `@@` hunks, or rename it without hunks.
- Put `*** Move to: <new path>` immediately after an Update header to rename it.

In a hunk, prefix unchanged context with a space, removals with `-`, and additions with `+`. Include only enough context to identify the change uniquely; one line before and after is often sufficient. Do not duplicate overlapping context between adjacent hunks. A textual `@@` anchor names an existing source line, not a containing scope: old/context lines normally immediately follow it. An exact anchor unique across whitespace tiers can skip up to eight blank lines if the preimage starts with a nonblank line and matches exactly. Include every intervening line as context, or use a current `codex-range` for a distant or ambiguous edit; anchors never search later sibling bodies.

Example combining operations:

```text
*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-    print("Hi")
+    print("Hello, world!")
*** Delete File: obsolete.txt
*** End Patch
```

Textual update hunks can follow a moved anchor when the adjacent preimage
identifies a single site. A diagnostic may report that the exact replacement
already follows a unique anchor; this is a refusal with no writes, not success
for the rest of the patch. Hash mismatches still require reconciliation.
Line edits preserve a UTF-8 BOM unless explicitly edited, keep unchanged line
terminators byte-for-byte and use the replaced lines' terminators where present.
Non-UTF-8 source is not supported. A successful update may flag newly introduced
Rust or Python stub markers as bounded, non-blocking review advice.

Hash-guarded line-range replacement:

In an Update File hunk, use `@@ codex-range START:END sha256:HASH` followed by replacement lines prefixed with `+`. START and END are 1-based inclusive line numbers in the original file. Require `1 <= START <= END <= original line count`: equal bounds replace one line; `1:N` replaces all N lines of a nonempty file. For insertion without repeating source, use `@@ codex-range after:N sha256:HASH` with only `+` lines. N is the number of original lines before the gap, from 0 (start) through the line count (append). Same-gap inserts keep their supplied order; put them before a replacement starting at N+1. Textual additions-only hunks remain valid. A trailing newline does not add a line. Use `+` alone for an empty replacement line, not an unprefixed blank separator. A header with no body is rejected; delete with an exact `-` line for every selected line or use ordinary deletion hunks. If a range includes explicit `-` or space-prefixed context lines, those old lines must match the entire selected region exactly; the patch does not search for another site.
HASH is the current whole-file raw UTF-8 `source_sha256` from `read_file` (12–64 hexadecimal digits from the start of the digest, never an excerpt hash or a decoded UTF-16 hash). Read the full selected region first. Multiple ranges in one hunk refer to the same original file and must be ordered and nonoverlapping, including relative to preceding chunks. A stale hash is rejected before any write; reconcile current source before retrying. In Code Mode, a patch can be generated and applied in the same cell as the read that feeds it.
Example (substitute the prefix from the actual file read; this replaces original lines 2 and 3 with one line):
```text
*** Begin Patch
*** Update File: settings.txt
@@ codex-range 2:3 sha256:0123456789ab
+mode=fast
*** End Patch
```

Count-guarded literal replacement:

Use an explicit `*** Update File: <path>` for each file, with one or more `@@ codex-replace COUNT sha256:HASH` chunks, each followed by `-` followed by a JSON string containing the search text and `+` followed by a JSON string containing its replacement. For example, `-"old\ntext"` and `+"new\ntext"` encode multiline literals; generate these strings with `JSON.stringify` in Code Mode. HASH is the current whole-file raw UTF-8 `source_sha256`, never an excerpt or decoded UTF-16 hash. COUNT is the exact number of case-sensitive, non-overlapping occurrences in that file; 0 asserts absence. The search string must be nonempty; `+""` deletes matches. There is no regex, glob expansion, normalization or recursive replacement. Use only one Update File hunk per endpoint, including path aliases; do not mix literal replacement with other chunk forms. All chunks use the original file snapshot; matches from different chunks may not overlap. Each snapshot permits at most 1,024 counted chunks and bounded aggregate search work (256 MiB, or two complete scans for larger sources). Literal replacement preserves all bytes outside matches, including mixed line endings, BOM and final-newline state; replacement bytes may intentionally change them. All file counts, revisions and candidate prerequisites are validated before any write. Use revision guards below for read-only dependencies and move destinations too.

Unique-anchor section replacement:

Use one `*** Update File: <path>` hunk with exactly one `@@ codex-anchor sha256:HASH` chunk and one `+` line containing `{"before":"unique surrounding text","after":"unique following text","replacement":"new interior"}`. Generate the object with `JSON.stringify` in Code Mode; strings may encode multiline text. HASH must be the observed whole-file raw UTF-8 `read_file` source_sha256, not an excerpt or decoded UTF-16 hash. Both anchors must be nonempty exact, case-sensitive literals, each occurring exactly once in the entire source (overlapping occurrences count). Only the bytes between them are replaced; both anchors and all outside bytes are preserved without line-ending normalization. Missing, ambiguous, reversed or overlapping anchors and stale revisions are rejected before publication. Adjacent anchors allow insertion; an empty replacement deletes the interior. Do not mix this chunk with other chunks or repeat the file through another hunk or path alias. Existing revision guards, candidate preflight and conditional publication still apply.

Rules:

For an in-place replacement that depends only on an exact bounded site, use one `@@ codex-anchor-exact` chunk and one `+` line containing `{"before":"unique preceding bytes","expected":"exact old interior","after":"unique following bytes","replacement":"new interior"}`. Use this opt-in form only after reading the target and when the edit remains correct if other bytes change. Supply two nonempty, individually unique anchors that identify the intended site, and the complete nonempty old interior; include any same-file context the edit depends on. The native patch checks both anchors and the interior exactly (including whitespace) and keeps all other bytes. It refuses changed, missing, ambiguous, reversed or overlapping sites, duplicate endpoint hunks, moves, or nonlocal backends. Declare all separate dependencies with the unchanged whole-file `Guard File` preconditions below. Local patch leases protect participating endpoints; publication remains conditional on the prepared file bytes. Do not use this form for edits that depend on the target's whole-file revision or to amend or retry a refusal.

- For strict JSON structured editing, use one `@@ codex-json sha256:<HASH>` chunk in an Update File hunk, with only `+` lines containing a nonempty JSON operation array, e.g. `[{"op":"replace","path":"/enabled","value":true}]`. Build the array with `JSON.stringify` in Code Mode. Supported operations are `add`, `replace`, and `remove` (`remove` omits `value`; the others require it, allowing null). HASH is the current whole-file `read_file` source_sha256. Operations execute in order in memory before publication; add inserts array elements (`-` appends) or sets object keys, replace/remove require an existing target. Empty pointer replaces the root; root removal is rejected. Untouched bytes, number/string spelling, line endings and final-newline state are preserved. Duplicate decoded keys anywhere in the source or operation values are rejected, including escaped-equivalent keys. Inputs/candidates are limited to 8 MiB and 128 nesting levels. Do not mix JSON and textual chunks. This supports strict JSON only, not JSONC or YAML.
- Prefer paths relative to the selected working directory. Absolute paths are supported, subject to the same filesystem permissions.
- For revision-bound multi-file edits, put `*** Guard File: <path>` followed by `*** Expect: sha256:<HASH>` (the whole-file `read_file` source hash) or `*** Expect: absent` before all file hunks, after any optional Operation ID. Guard each source, read-only dependency and move destination whose revision matters. All guards are checked before any write; a mismatch refuses the entire patch. Retained retries preserve guards; a stale guard or partially committed guarded patch requires a fresh reconciled patch, not just a hunk amendment.
- Read the relevant current function or configuration unit before patching. Construct removed text from that receipt, not memory or an inferred implementation; prefer its hash-bound structured/range form when no old text needs authoring. Submit only the intended nonempty hunk and inspect the patch receipt before continuing. If rejected, correct the request, not the safety check.
- Prefer one hunk per endpoint, including path aliases. Only successive in-place updates without literal or exact-anchor chunks may chain against earlier results; put edits to a renamed file in its source Update File hunk. Order chunks from top to bottom.
- Use exact current bytes on removed lines, including indentation, trailing whitespace, and Unicode punctuation. Normalization is allowed only for unchanged context, whose original bytes are preserved.
- Add File is create-only and refuses an occupied path. Use Update File with a current codex-range source hash for a whole-file replacement. Move to replaces its destination.
- Moves write text then remove the source; they are not atomic renames and are not a guarantee of identical owner or permissions. Check the destination's effective Windows access.
- Use only this grammar. Do not include unified-diff headers such as `diff --git`, `---`, or `+++`.
- Line hunks preserve kept endings and infer replacement endings from surrounding lines. Deleting the last line can expose a preceding newline. Ordinary additions to new files use LF; codex-text controls exact bytes.
- A textual hunk containing only additions appends at EOF unless its `@@` header names a context line, in which case it inserts immediately after that line.
- Include existing first lines as context to prepend. Publication is per file, not multi-file atomic. On failure or cancellation, rollback is best-effort and earlier changes may remain committed. Inspect the reported committed delta, its exactness and current files, then submit only remaining changes; do not infer all-or-nothing publication from successful preflight.
- Context, hash, and JSON conflicts are detected before any file is written: correct the patch from the current-source excerpt in the error, and re-read only when the excerpt does not cover the region. After a concurrent edit or a failure that may have modified files, re-read only the affected current sections before retrying.
- Rust preflight can reject new top-level semicolons inside standard formatting macro arguments in .rs files up to 1 MiB. Check the reported candidate line and macro start before correcting the edit. This is not name resolution or compilation.
- Dedicated native KD4 patch calls coordinate across processes sharing the same checkout and host temporary-directory namespace. Arbitrary editors, shell writes, older binaries, and remote providers do not participate; atomic replacement is not conditional publication against those writers.

Pass the complete patch as the tool's single multiline argument, preserving actual line breaks.
"#;

/// The common forms, repeated in every request's eager `exec` description. The complete
/// contract stays one `resolve_tool("apply_patch")` away.
pub const APPLY_PATCH_EAGER_INSTRUCTIONS: &str =
    r#"Edit one or many files for one coherent change: `await tools.apply_patch(patchText)`, with the complete patch as the single multiline argument, not JSON.

```text
*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-    print("Hi")
+    print("Hello, world!")
*** Delete File: obsolete.txt
*** End Patch
```

- Add File is create-only; prefix every line with `+`, or use one `@@ codex-text <JSON string>` line for exact UTF-8 including line endings. Update File takes `@@` hunks: unchanged context with a space, removals `-`, additions `+`. Include just enough context to identify the change, often one line each side; old/context lines normally immediately follow a textual `@@` anchor line. An exact anchor with no other match at any whitespace-matching tier can skip up to eight blank source lines if the preimage starts with a nonblank line and matches exactly. Otherwise include intervening lines as context. Derive removed lines from the actual current read, never a remembered or inferred preimage. A hunk with only additions appends at EOF unless its `@@` names a context line.
- Prefer one hunk per file, chunks in file order. Only non-literal, non-anchor in-place updates may chain against earlier results. Use only this grammar, no unified-diff headers. Publication is per file, not atomic: on failure inspect the receipt and submit only the remaining changes.
- For HASH below, use `source_sha256` from a read or `write_receipt.sha256` from a patch (bytes written, not current freshness): prints show their first 12 characters, and the full digest also works. Replace lines already read without retyping them: `@@ codex-range START:END sha256:HASH` then `+` lines (a whole-file replacement too; deletions use `-` hunks). Insert only: `@@ codex-range after:N sha256:HASH` then `+` lines after N original lines (0 for start). Literal replace: `@@ codex-replace COUNT sha256:HASH` then `-"old"` and `+"new"` as JSON strings, COUNT being the exact occurrence count. Multiple literal chunks may share one file hunk; all use the original snapshot and must not overlap or mix with other hunk forms. At most 1,024 chunks and bounded aggregate search work are allowed per snapshot. JSON edit: `@@ codex-json sha256:HASH` then `+[{"op":"replace","path":"/a","value":1}]`. A stale hash is rejected before any write.
- For an explicitly site-guarded in-place replacement, `@@ codex-anchor-exact` takes one `+` JSON object with `before`, `expected`, `after`, and `replacement` strings: two unique exact anchors and a nonempty exact old interior. Use only when the whole-file revision is not a dependency. Include all relevant same-file context and use unchanged `Guard File` hash preconditions for separate dependencies. A changed or ambiguous site refuses; do not retry a refusal.
- Result: {success, operation_id, outcome, text, changes, changes_exact, environment_id, diagnostics, tool_failure?, retry?}; outcome is committed/unchanged/failed/unknown, independently of success. A rejected patch returns success:false instead of throwing, so check success before steps that need the edit; if changes_exact is false, recover through the operation owner and reconcile affected files before any further write. Correct a rejected patch from the current-source excerpt in its error, and never bypass the check.
- Guard files for read-only dependencies (hunk context already protects the lines you edit), anchored section replacement, retries and Operation IDs, move rules and full result semantics: `resolve_tool("apply_patch").description` and the sections it lists.
"#;
