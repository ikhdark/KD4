use crate::FreeformTool;
use crate::FreeformToolFormat;
use crate::ToolSpec;

const APPLY_PATCH_DESCRIPTION: &str =
    "Use `apply_patch` to edit one or many files for one coherent change. This is a FREEFORM tool; do not wrap the patch in JSON.";
const PATCH_OPERATION_ID_DESCRIPTION: &str =
    "Optional `*** Operation ID: <id>` immediately after Begin Patch selects a durable retry identity for this dedicated tool, scoped to this thread and Codex home (1..128 ASCII letters/digits or _ . : -). If omitted, the call ID is used. Reuse an identity only with the identical patch, guards and execution scope: a settled receipt is returned without mutation; conflicting reuse is rejected. Receipts for a fully known workspace can be recovered after restart in the same absolute working directory. Incomplete scopes still require their recorded execution ownership. Pending/unknown operations must be recovered through their owner, never reapplied under another ID. Recovered receipts are historical, not current file freshness.\n\n";
const PATCH_DIAGNOSTICS_DESCRIPTION: &str = concat!(
    "\n`diagnostics` lists advisory added-line findings (trailing whitespace, space-before-tab indentation, conflict markers) and possible Rust/Python syntax regressions using the existing tree-sitter parsers on committed pre/post-edit bytes. ",
    "Syntax warnings require an increased recovery-error count; unchanged or lower counts can hide new errors. ",
    "Rust/Python size, language-change or time limits report syntax_check_skipped. ",
    "For a single in-place JS/MJS/CJS update, javascript_fragment_syntax may flag one extra closing delimiter in an isolated count-one codex-replace expression (1-based chunk, 0-based UTF-8 replacement byte). ",
    "This bounded check does not validate the file. ",
    "Unsupported languages are not checked. ",
    "Warnings never reject a patch, and parsing is not compilation or correctness evidence. ",
    "Canonical output and Code Mode retain full diagnostics at /diagnostics. ",
    "Occupied move destinations carry destination_replaced plus displaced-byte metadata; exact overwritten_move_content is recoverable at /changes. ",
    "Known changes_exact=false remains visible even on success. ",
    "Conditional mutation refuses unsupported backends rather than falling back to an unsafe check/write. ",
    "A recovery-required error names the retained displaced file; do not automatically replay or restore over a competing writer.",
);
const PATCH_RESULT_DESCRIPTION: &str =
    "\n\nResults bind operation_id to the declared operation identity, or this tool call when omitted. outcome describes filesystem effects independently of success: committed means an exact nonempty committed delta (possibly a failed call's surviving prefix); unchanged means a successful exact no-op; failed means an unsuccessful call with an exact empty delta; unknown means changes_exact=false, even on success. Known changes each report outcome=committed; an empty inventory is not proof of no effects when outcome=unknown. multi_file_atomic is always false: publication is per file and rollback is best-effort. Revision guards are checked even for unchanged edits; byte-identical replacements skip writes, timestamp changes and mutation invalidation. Each committed replacement has a write_receipt {sha256, bytes} hashing the exact raw write buffer, including encoding/BOM and line endings. It identifies bytes written by this operation, not current file freshness; repeated writes remain ordered in changes. For moves it describes the destination. Deletions and moves to already-identical destinations have no write receipt. Failures include tool_failure with a stable code, effect certainty and safe recovery actions; details retain bounded expected/current excerpts, source hashes and nearby candidate locations when available. Candidates are advisory only, never permission to bypass guards or apply at a guessed site. In code mode patch failures remain results, not exceptions. The manifest consolidates repeated endpoints in first-publication order, retaining hunk_ordinals and operations, with operation, before/after raw-byte SHA-256 and byte count when known, and committed, unchanged, failed, unattempted or uncertain outcomes. Unknown and absent byte identities are distinct. Before/after identities span the whole operation, including rollback, rather than intermediate no-ops. Moves have separate source/destination entries; rolled_back marks confirmed restoration to the original bytes. Receipts come from the mutation owner, never later Git status, and describe this operation rather than current freshness. In code mode the result also includes success, text, changes (committed paths with kind and optional move_path), changes_exact, and environment_id. Exact successful updates return only hunk headers (post-edit line numbers); failures, uncertain deltas, deletions and add-overwrites include a bounded unified diff. Check success before continuing; if changes_exact is false, recover through the operation owner and reconcile current files before any further write.";
const PATCH_FAILURE_REUSE_DESCRIPTION: &str =
    "\nConfirmed no-effect single-source preflight failures may reuse their original diagnosis only after patch semantics, source revision and engine context match. This is not a replay of partial or uncertain writes. Unlike durable Operation ID recovery, a retained Retry Patch is session-local, single-use and re-verifies even without amendments. A retained helper draft is not a committed change; keep all intended rows and guards when correcting it.";
const APPLY_PATCH_LARK_GRAMMAR: &str = include_str!("apply_patch.lark");

/// Returns a custom tool that can be used to edit files. Well-suited for GPT-5 models
/// https://platform.openai.com/docs/guides/function-calling#custom-tools
pub fn create_apply_patch_freeform_tool() -> ToolSpec {
    let start = "start: begin_patch operation_id? (revision_guard* hunk+ | retry) end_patch\n";
    let definition = format!("{start}{APPLY_PATCH_LARK_GRAMMAR}");
    let mut description = APPLY_PATCH_DESCRIPTION.to_string();
    description.push_str("\n\n");
    description.push_str(PATCH_OPERATION_ID_DESCRIPTION);
    description.push_str(codex_prompts::APPLY_PATCH_TOOL_INSTRUCTIONS);
    description.push_str(PATCH_DIAGNOSTICS_DESCRIPTION);
    description.push_str(PATCH_RESULT_DESCRIPTION);
    description.push_str(PATCH_FAILURE_REUSE_DESCRIPTION);
    ToolSpec::Freeform(FreeformTool {
        name: "apply_patch".to_string(),
        description,
        format: FreeformToolFormat {
            r#type: "grammar".to_string(),
            syntax: "lark".to_string(),
            definition,
        },
    })
}

