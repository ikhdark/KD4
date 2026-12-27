//! Owns compilation of the ordered bootstrap scripts.

use std::sync::OnceLock;

// An invariant script of this binary. The first isolate to compile one keeps
// V8's code cache for the process; cell source is never compiled through it.
pub(in crate::runtime) struct BootstrapScript {
    source: &'static str,
    label: &'static str,
    cache: OnceLock<Option<Box<[u8]>>>,
}

impl BootstrapScript {
    pub(in crate::runtime) const fn new(source: &'static str, label: &'static str) -> Self {
        Self { source, label, cache: OnceLock::new() }
    }

    pub(in crate::runtime) fn prepare<'s>(&self, scope: &mut v8::PinScope<'s, '_>) -> Result<v8::Local<'s, v8::Script>, String> {
        use v8::script_compiler::{self, CachedData, CompileOptions, NoCacheReason, Source};

        let source = v8::String::new(scope, self.source)
            .ok_or_else(|| format!("failed to allocate {}", self.label))?;
        let script = if let Some(Some(cache)) = self.cache.get() {
            // V8 validates these bytes against the exact source and can fall
            // back to compiling the source if it rejects the cache.
            script_compiler::compile(
                scope,
                &mut Source::new_with_cached_data(source, None, CachedData::new(cache)),
                CompileOptions::ConsumeCodeCache,
                NoCacheReason::NoReason,
            )
        } else {
            v8::Script::compile(scope, source, None)
        }
        .ok_or_else(|| format!("failed to compile {}", self.label))?;
        // Only immutable code data is shared between isolates. Do not hold
        // other startups waiting for a compiler or cache producer.
        if self.cache.get().is_none() {
            let cache = script.get_unbound_script(scope).create_code_cache()
                .map(|data| data.to_vec().into_boxed_slice());
            let _ = self.cache.set(cache);
        }
        Ok(script)
    }
}

static TEXT_ENCODING: BootstrapScript =
    BootstrapScript::new(include_str!("text_encoding.js"), "text encoding helpers");

static JSON_STRINGIFY: BootstrapScript =
    BootstrapScript::new(include_str!("json_stringify.js"), "exact JSON integers");

static AGGREGATES: BootstrapScript =
    BootstrapScript::new(include_str!("promise_aggregates.js"), "promise aggregate provenance");

static GRAPH: BootstrapScript = BootstrapScript::new(
    concat!(
        "((classifyCommandExit, statuses) => {\n",
        "const {BatchStatus, EnvironmentCrashPrefix, ExecutionState, ExecShutdownStatus, GroupWaitMode, SelectionStatus} = statuses;\n",
        include_str!("../selection.js"), "\n",
        include_str!("command_facts.js"), "\n",
        include_str!("graph/dependency_graph.js"), "\n",
        include_str!("graph/decision_frontier.js"), "\n",
        "return { closedCommand, commandNeedsDecision, shutdownConfirmed, expectedNonzeroExit };\n})",
    ),
    "dependency graph helper",
);

// The domain folders below share one closure. Keep the include order and
// separators stable: installers share bindings and V8 caches the combined source.
static ORCHESTRATION: BootstrapScript = BootstrapScript::new(
    concat!(
        "((registerSearchProjection, registerCommandEvidence, observeHelper, readFileFullSnapshot, canAdmitCallback, expiredSearchKeys, snapshotBytes, sessionFact, undoubledRegex, resolveNativeTool, commandFacts, statuses, emitAnswer) => {\n",
        "const {BatchStatus, ExecutionState, PatchChangeKind, PatchOutcome, RetrievalAvailability, StepStatus, ToolDispatchState, ToolEffectsState, ToolExecutionState, ToolFailureCode} = statuses;\n",
        "const {ContinuationStopReason, FeatureStatus, HistoricalAuthenticity: Authenticity} = statuses;\n",
        "const {CommandReturnMarginMs: returnMarginMs, DependencyCoverage, ExecObservationReason, ValidationReceiptStatus, VerificationChecks} = statuses;\n",
        include_str!("../selection.js"), "\n",
        include_str!("orchestration/discovery.js"), "\n",
        include_str!("orchestration/search/search_pagination.js"), "\n",
        include_str!("orchestration/sources/batch_workflows.js"), "\n",
        include_str!("orchestration/files/guarded_line.js"), "\n",
        include_str!("orchestration/output/output_recovery.js"), "\n",
        include_str!("orchestration/sources/source_lines.js"), "\n",
        include_str!("orchestration/output/output_selection.js"), "\n",
        include_str!("orchestration/output/recovery_directory.js"), "\n",
        include_str!("orchestration/sources/structured_reads.js"), "\n",
        include_str!("orchestration/sources/revision_changes.js"), "\n",
        include_str!("orchestration/sources/file_reads.js"), "\n",
        include_str!("orchestration/files/range_order.js"), "\n",
        include_str!("orchestration/sources/source_batch.js"), "\n",
        include_str!("orchestration/sources/source_compose.js"), "\n",
        include_str!("orchestration/sources/line_pattern.js"), "\n",
        include_str!("orchestration/sources/source_focus.js"), "\n",
        include_str!("orchestration/sources/source_view.js"), "\n",
        include_str!("orchestration/sources/source_window_display.js"), "\n",
        include_str!("orchestration/sources/range_pins.js"), "\n",
        include_str!("orchestration/search/search_files.js"), "\n",
        include_str!("orchestration/search/search_literals.js"), "\n",
        include_str!("orchestration/search/match_excerpts.js"), "\n",
        include_str!("orchestration/search/search_hydration.js"), "\n",
        include_str!("orchestration/commands/command_collection.js"), "\n",
        include_str!("orchestration/commands/command_packets.js"), "\n",
        include_str!("orchestration/orchestration.js"), "\n",
        include_str!("orchestration/sources/source_retrieval.js"), "\n",
        include_str!("orchestration/sources/rust_diagnostics.js"), "\n",
        include_str!("../../../../verification/src/runtime/workload.js"), "\n",
        include_str!("orchestration/prototypes.js"), "\n",
        include_str!("orchestration/files/nearest_lines.js"), "\n",
        include_str!("orchestration/files/mixed_edits.js"), "\n",
        include_str!("orchestration/files/patch_plans.js"), "\n",
        include_str!("orchestration/files/patch_drafts.js"), "\n",
        include_str!("orchestration/files/file_bytes.js"), "\n",
        include_str!("orchestration/files/patch_preview.js"), "\n",
        include_str!("orchestration/files/diff_history.js"), "\n",
        include_str!("orchestration/files/patch_hunks.js"), "\n",
        include_str!("orchestration/files/scratch_files.js"), "\n",
        include_str!("orchestration/files/patch_review.js"), "\n",
        include_str!("orchestration/files/review_pagination.js"), "\n",
        include_str!("orchestration/files/verified_files.js"), "\n",
        include_str!("orchestration/files/compensated_replace.js"), "\n",
        include_str!("orchestration/files/json_files.js"), "\n",
        include_str!("orchestration/files/file_workflows.js"), "\n",
        include_str!("orchestration/context_evidence.js"), "\n",
        include_str!("orchestration/commands/command_workflows.js"), "\n",
        include_str!("orchestration/commands/kept_server.js"), "\n",
        include_str!("orchestration/engineering_diff.js"), "\n",
        include_str!("orchestration/diagnostic_inputs.js"), "\n",
        include_str!("orchestration/evidence_values.js"), "\n",
        "})",
    ),
    "orchestration helpers",
);

// Prepared on the one-use isolate's thread beside the output projector. The
// scripts are only run after admission, when cell-specific globals are bound.
pub(in crate::runtime) struct PreparedHelpers<'s> {
    pub(super) statuses: v8::Local<'s, v8::Value>,
    pub(super) text_encoding: v8::Local<'s, v8::Script>,
    pub(super) json_stringify: v8::Local<'s, v8::Script>,
    pub(super) aggregates: v8::Local<'s, v8::Script>,
    pub(super) graph: v8::Local<'s, v8::Script>,
    pub(super) orchestration: v8::Local<'s, v8::Script>,
}

pub(in crate::runtime) fn prepare_helpers<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    statuses: v8::Local<'s, v8::Value>,
) -> Result<PreparedHelpers<'s>, String> {
    Ok(PreparedHelpers {
        statuses,
        text_encoding: TEXT_ENCODING.prepare(scope)?,
        json_stringify: JSON_STRINGIFY.prepare(scope)?,
        aggregates: AGGREGATES.prepare(scope)?,
        graph: GRAPH.prepare(scope)?,
        orchestration: ORCHESTRATION.prepare(scope)?,
    })
}
