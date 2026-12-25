//! Compile immutable bootstrap scripts and install the cell's global bindings.

mod evidence;
mod tool_bindings;

use std::sync::Arc;
use std::sync::OnceLock;

use super::RuntimeState;
use super::callbacks::clear_timeout_callback;
use super::callbacks::exit_callback;
use super::callbacks::notify_callback;
use super::callbacks::set_timeout_callback;
use super::callbacks::yield_control_callback;
use super::output_callbacks::console_log_callback;
use super::output_callbacks::format_tool_result_callback;
use super::output_callbacks::generated_image_callback;
use super::output_callbacks::image_callback;
use super::output_callbacks::text_callback;
use super::storage_callbacks::load_callback;
use super::storage_callbacks::store_callback;

use evidence::output_projections_callback;
use tool_bindings::all_tools_callback;
use tool_bindings::build_all_tool_names_value;
use tool_bindings::build_tools_object;
use tool_bindings::install_tool_aliases;
use tool_bindings::resolve_tool_callback;

const CONSOLE_METHODS: &[&str] = &["log", "info", "warn", "error", "debug"];
// An invariant script of this binary. The first isolate to compile one keeps
// V8's code cache for the process; cell source is never compiled through it.
pub(super) struct BootstrapScript {
    source: &'static str,
    label: &'static str,
    cache: OnceLock<Option<Box<[u8]>>>,
}

impl BootstrapScript {
    pub(super) const fn new(source: &'static str, label: &'static str) -> Self {
        Self { source, label, cache: OnceLock::new() }
    }

    pub(super) fn prepare<'s>(&self, scope: &mut v8::PinScope<'s, '_>) -> Result<v8::Local<'s, v8::Script>, String> {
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
    BootstrapScript::new(include_str!("globals/text_encoding.js"), "text encoding helpers");
static AGGREGATES: BootstrapScript =
    BootstrapScript::new(include_str!("globals/promise_aggregates.js"), "promise aggregate provenance");
static GRAPH: BootstrapScript = BootstrapScript::new(
    concat!(
        "((classifyCommandExit, statuses) => {\n",
        "const {BatchStatus, ExecutionState, ExecShutdownStatus, GroupWaitMode, SelectionStatus} = statuses;\n",
        include_str!("selection.js"), "\n",
        include_str!("globals/command_facts.js"), "\n",
        include_str!("globals/graph/dependency_graph.js"), "\n",
        include_str!("globals/graph/decision_frontier.js"), "\n",
        "return { closedCommand, commandNeedsDecision, shutdownConfirmed, expectedNonzeroExit };\n})",
    ),
    "dependency graph helper",
);
// The domain folders below share one closure. Keep the include order and
// separators stable: installers share bindings and V8 caches the combined source.
static ORCHESTRATION: BootstrapScript = BootstrapScript::new(
    concat!(
        "((registerSearchProjection, registerCommandEvidence, observeHelper, readFileFullSnapshot, canAdmitCallback, expiredSearchKeys, snapshotBytes, undoubledRegex, resolveNativeTool, commandFacts, statuses) => {\n",
        "const {BatchStatus, ExecutionState, PatchChangeKind, PatchOutcome, RetrievalAvailability, StepStatus, ToolDispatchState, ToolEffectsState, ToolExecutionState, ToolFailureCode} = statuses;\n",
        "const {ContinuationStopReason, FeatureStatus, HistoricalAuthenticity: Authenticity} = statuses;\n",
        "const {CommandReturnMarginMs: returnMarginMs, DependencyCoverage, ExecObservationReason, ValidationReceiptStatus} = statuses;\n",
        include_str!("selection.js"), "\n",
        include_str!("globals/orchestration/discovery.js"), "\n",
        include_str!("globals/orchestration/search/search_pagination.js"), "\n",
        include_str!("globals/orchestration/sources/batch_workflows.js"), "\n",
        include_str!("globals/orchestration/files/guarded_line.js"), "\n",
        include_str!("globals/orchestration/output/output_recovery.js"), "\n",
        include_str!("globals/orchestration/sources/source_lines.js"), "\n",
        include_str!("globals/orchestration/output/output_selection.js"), "\n",
        include_str!("globals/orchestration/output/recovery_directory.js"), "\n",
        include_str!("globals/orchestration/sources/structured_reads.js"), "\n",
        include_str!("globals/orchestration/sources/file_reads.js"), "\n",
        include_str!("globals/orchestration/files/range_order.js"), "\n",
        include_str!("globals/orchestration/sources/source_batch.js"), "\n",
        include_str!("globals/orchestration/sources/source_compose.js"), "\n",
        include_str!("globals/orchestration/sources/line_pattern.js"), "\n",
        include_str!("globals/orchestration/sources/source_focus.js"), "\n",
        include_str!("globals/orchestration/sources/source_view.js"), "\n",
        include_str!("globals/orchestration/sources/source_window_display.js"), "\n",
        include_str!("globals/orchestration/sources/range_pins.js"), "\n",
        include_str!("globals/orchestration/search/search_files.js"), "\n",
        include_str!("globals/orchestration/search/search_literals.js"), "\n",
        include_str!("globals/orchestration/search/search_hydration.js"), "\n",
        include_str!("globals/orchestration/commands/command_collection.js"), "\n",
        include_str!("globals/orchestration/commands/command_packets.js"), "\n",
        include_str!("globals/orchestration/orchestration.js"), "\n",
        include_str!("globals/orchestration/sources/source_retrieval.js"), "\n",
        include_str!("globals/orchestration/sources/rust_diagnostics.js"), "\n",
        include_str!("../../../verification/src/runtime/workload.js"), "\n",
        include_str!("globals/orchestration/prototypes.js"), "\n",
        include_str!("globals/orchestration/files/patch_plans.js"), "\n",
        include_str!("globals/orchestration/files/patch_drafts.js"), "\n",
        include_str!("globals/orchestration/files/file_bytes.js"), "\n",
        include_str!("globals/orchestration/files/patch_preview.js"), "\n",
        include_str!("globals/orchestration/files/diff_history.js"), "\n",
        include_str!("globals/orchestration/files/patch_hunks.js"), "\n",
        include_str!("globals/orchestration/files/scratch_files.js"), "\n",
        include_str!("globals/orchestration/files/patch_review.js"), "\n",
        include_str!("globals/orchestration/files/review_pagination.js"), "\n",
        include_str!("globals/orchestration/files/verified_files.js"), "\n",
        include_str!("globals/orchestration/files/compensated_replace.js"), "\n",
        include_str!("globals/orchestration/files/json_files.js"), "\n",
        include_str!("globals/orchestration/files/file_workflows.js"), "\n",
        include_str!("globals/orchestration/context_evidence.js"), "\n",
        include_str!("globals/orchestration/commands/command_workflows.js"), "\n",
        include_str!("globals/orchestration/engineering_diff.js"), "\n",
        include_str!("globals/orchestration/diagnostic_inputs.js"), "\n",
        include_str!("globals/orchestration/evidence_values.js"), "\n",
        "})",
    ),
    "orchestration helpers",
);


// Prepared on the one-use isolate's thread beside the output projector. The
// scripts are only run after admission, when cell-specific globals are bound.
pub(super) struct PreparedHelpers<'s> {
    statuses: v8::Local<'s, v8::Value>,
    text_encoding: v8::Local<'s, v8::Script>,
    aggregates: v8::Local<'s, v8::Script>,
    graph: v8::Local<'s, v8::Script>,
    orchestration: v8::Local<'s, v8::Script>,
}

pub(super) fn prepare_helpers<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    statuses: v8::Local<'s, v8::Value>,
) -> Result<PreparedHelpers<'s>, String> {
    Ok(PreparedHelpers {
        statuses,
        text_encoding: TEXT_ENCODING.prepare(scope)?,
        aggregates: AGGREGATES.prepare(scope)?,
        graph: GRAPH.prepare(scope)?,
        orchestration: ORCHESTRATION.prepare(scope)?,
    })
}

pub(super) fn install_globals<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    prepared: PreparedHelpers<'s>,
) -> Result<(), String> {
    let global = scope.get_current_context().global(scope);
    delete_global(scope, global, "console")?;
    delete_global(scope, global, "Atomics")?;
    delete_global(scope, global, "SharedArrayBuffer")?;
    delete_global(scope, global, "WebAssembly")?;

    let enabled_tools = scope
        .get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools))
        .unwrap_or_default();
    let tools = build_tools_object(scope, &enabled_tools)?;
    let all_tool_names = build_all_tool_names_value(scope, &enabled_tools)?;
    let resolve_tool = helper_function(scope, "resolve_tool", resolve_tool_callback)?;
    let clear_timeout = helper_function(scope, "clearTimeout", clear_timeout_callback)?;
    let set_timeout = helper_function(scope, "setTimeout", set_timeout_callback)?;
    let text = helper_function(scope, "text", text_callback)?;
    let extract_result = helper_function(
        scope,
        "extract_result",
        super::output_projection::extract_result_callback,
    )?;
    let format_tool_result =
        helper_function(scope, "format_tool_result", format_tool_result_callback)?;
    let image = helper_function(scope, "image", image_callback)?;
    let generated_image = helper_function(scope, "generatedImage", generated_image_callback)?;
    let store = helper_function(scope, "store", store_callback)?;
    let load = helper_function(scope, "load", load_callback)?;
    let list_keys = helper_function(scope, "listKeys", super::storage_callbacks::list_keys_callback)?;
    let delete_stored = helper_function(
        scope,
        "deleteStored",
        super::storage_callbacks::delete_stored_callback,
    )?;
    let notify = helper_function(scope, "notify", notify_callback)?;
    let yield_control = helper_function(scope, "yield_control", yield_control_callback)?;
    let exit = helper_function(scope, "exit", exit_callback)?;

    set_global(scope, global, "tools", tools.into())?;
    let all_tools_key = v8::String::new(scope, "ALL_TOOLS")
        .ok_or_else(|| "failed to allocate ALL_TOOLS key".to_string())?;
    if global.set_lazy_data_property(scope, all_tools_key.into(), all_tools_callback) != Some(true)
    {
        return Err("failed to install lazy ALL_TOOLS".to_string());
    }
    let projections_key = v8::String::new(scope, "output_projections")
        .ok_or_else(|| "failed to allocate output_projections key".to_string())?;
    if global.set_lazy_data_property_with_data(
        scope, projections_key.into(), output_projections_callback, prepared.statuses,
        v8::PropertyAttribute::NONE, v8::SideEffectType::HasSideEffect,
        v8::SideEffectType::HasSideEffect,
    ) != Some(true) {
        return Err("failed to install lazy output_projections".to_string());
    }
    set_global(scope, global, "ALL_TOOL_NAMES", all_tool_names)?;
    set_global(scope, global, "resolve_tool", resolve_tool.into())?;
    // Recorded cells call `tools.resolve_tool(...)` (audit 2026-10-28 #5). Alias
    // the global helper there, unlisted and never shadowing a real tool.
    let resolve_tool_key = v8::String::new(scope, "resolve_tool")
        .ok_or_else(|| "failed to allocate resolve_tool key".to_string())?;
    if tools.has_own_property(scope, resolve_tool_key.into()) == Some(false)
        && tools.define_own_property(
            scope,
            resolve_tool_key.into(),
            resolve_tool.into(),
            v8::PropertyAttribute::DONT_ENUM,
        ) != Some(true)
    {
        return Err("failed to alias tools.resolve_tool".to_string());
    }
    set_global(scope, global, "clearTimeout", clear_timeout.into())?;
    set_global(scope, global, "setTimeout", set_timeout.into())?;
    set_global(scope, global, "text", text.into())?;
    set_global(scope, global, "extract_result", extract_result.into())?;
    set_global(
        scope,
        global,
        "format_tool_result",
        format_tool_result.into(),
    )?;
    set_global(scope, global, "image", image.into())?;
    set_global(scope, global, "generatedImage", generated_image.into())?;
    set_global(scope, global, "store", store.into())?;
    set_global(scope, global, "load", load.into())?;
    set_global(scope, global, "listKeys", list_keys.into())?;
    set_global(scope, global, "deleteStored", delete_stored.into())?;
    set_global(scope, global, "notify", notify.into())?;
    set_global(scope, global, "yield_control", yield_control.into())?;
    set_global(scope, global, "exit", exit.into())?;
    let monotonic_now = helper_function(
        scope,
        "__codex_monotonic_now",
        super::callbacks::monotonic_now_callback,
    )?;
    set_global(scope, global, "__codex_monotonic_now", monotonic_now.into())?;
    let observe_graph = helper_function(scope, "__codex_graph_observation",
        super::observation_callbacks::graph_observation_callback)?;
    set_global(scope, global, "__codex_graph_observation", observe_graph.into())?;
    let is_proxy = helper_function(
        scope,
        "__codex_is_proxy",
        super::callbacks::is_proxy_callback,
    )?;
    set_global(scope, global, "__codex_is_proxy", is_proxy.into())?;
    install_tool_aliases(scope, global, &enabled_tools)?;
    install_console_shim(scope, global)?;
    prepared.text_encoding.run(scope)
        .ok_or_else(|| "failed to install text encoding helpers".to_string())?;
    let observe_aggregate = helper_function(scope, "__codex_aggregate_observation",
        super::observation_callbacks::aggregate_observation_callback)?;
    set_global(scope, global, "__codex_aggregate_observation", observe_aggregate.into())?;
    prepared.aggregates.run(scope)
        .ok_or_else(|| "failed to install promise aggregate provenance".to_string())?;
    let graph = prepared.graph.run(scope)
        .ok_or_else(|| "failed to install dependency graph helper".to_string())?;
    let graph = v8::Local::<v8::Function>::try_from(graph)
        .map_err(|_| "invalid dependency graph factory".to_string())?;
    let classify = helper_function(scope, "classifyCommandExit", classify_command_exit)?;
    let receiver = v8::undefined(scope).into();
    let command_facts = graph.call(scope, receiver, &[classify.into(), prepared.statuses])
        .ok_or_else(|| "failed to initialize dependency graph helper".to_string())?;
    // Keep helper registration capabilities private to the owned closures.
    let factory = prepared.orchestration.run(scope)
        .ok_or_else(|| "failed to install orchestration helpers".to_string())?;
    let factory = v8::Local::<v8::Function>::try_from(factory)
        .map_err(|_| "invalid orchestration helper factory".to_string())?;
    let register = helper_function(scope, "registerSearchProjection",
        super::output_projection::register_search_projection_callback)?;
    let projector = scope.get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| super::output_projection::PROJECTOR_UNAVAILABLE.to_string())?;
    let register_command = projector.call(scope, receiver, &[])
        .ok_or_else(|| "failed to initialize command evidence registration".to_string())?;
    let read_file_full_snapshot = v8::Boolean::new(scope, enabled_tools.read_file_full_snapshot);
    let callback_capacity = helper_function(scope, "canAdmitCallback",
        super::callbacks::callback_capacity_available)?;
    let expired_search_keys = helper_function(scope, "expiredSearchKeys",
        super::storage_callbacks::expired_search_keys_callback)?;
    let snapshot_bytes = helper_function(scope, "snapshotBytes", super::storage_callbacks::snapshot_bytes)?;
    let undoubled_regex = helper_function(scope, "undoubledRegex", super::regex_escapes::undoubled_regex_callback)?;
    let resolve_native = helper_function(scope, "resolveNativeTool",
        tool_bindings::resolve_native_tool_callback)?;
    factory.call(scope, receiver, &[
        register.into(), register_command, observe_graph.into(), read_file_full_snapshot.into(),
        callback_capacity.into(), expired_search_keys.into(),
        snapshot_bytes.into(), undoubled_regex.into(), resolve_native.into(), command_facts, prepared.statuses,
    ])
        .ok_or_else(|| "failed to initialize orchestration helpers".to_string())?;
    Ok(())
}

fn install_console_shim<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
) -> Result<(), String> {
    let console = v8::Object::new(scope);
    for method in CONSOLE_METHODS {
        let function = helper_function(scope, method, console_log_callback)?;
        let key = v8::String::new(scope, method)
            .ok_or_else(|| format!("failed to allocate console.{method}"))?;
        if console.set(scope, key.into(), function.into()) != Some(true) {
            return Err(format!("failed to set console.{method}"));
        }
    }
    set_global(scope, global, "console", console.into())
}

// Only the exceptional exit path crosses into Rust. No object traversal,
// coercion of user values or serialization of the command transcript.
fn classify_command_exit(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    use codex_code_mode_protocol::command_outcome::{CommandExit, CommandResult};
    let code = args.get(0);
    let exit = if code.is_int32() { code.int32_value(scope).map(i64::from) } else { None };
    let result = args.get(2);
    let comparison = result.is_string()
        && v8::String::new(scope, CommandResult::Differences.as_str())
            .is_some_and(|name| result.strict_equals(name.into()));
    let kind = CommandExit::from_receipt(
        exit, args.get(1).is_true(), comparison.then_some(CommandResult::Differences),
        Some(args.get(3).is_true()),
    );
    retval.set_bool(kind.expected_nonzero());
}

fn helper_function<'s, F>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
    callback: F,
) -> Result<v8::Local<'s, v8::Function>, String>
where
    F: v8::MapFnTo<v8::FunctionCallback>,
{
    let name =
        v8::String::new(scope, name).ok_or_else(|| "failed to allocate helper name".to_string())?;
    let template = v8::FunctionTemplate::builder(callback)
        .data(name.into())
        .build(scope);
    template
        .get_function(scope)
        .ok_or_else(|| "failed to create helper function".to_string())
}

fn set_global<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
    name: &str,
    value: v8::Local<'s, v8::Value>,
) -> Result<(), String> {
    let key = v8::String::new(scope, name)
        .ok_or_else(|| format!("failed to allocate global `{name}`"))?;
    if global.set(scope, key.into(), value) == Some(true) {
        Ok(())
    } else {
        Err(format!("failed to set global `{name}`"))
    }
}

fn delete_global<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    global: v8::Local<'s, v8::Object>,
    name: &str,
) -> Result<(), String> {
    let key = v8::String::new(scope, name)
        .ok_or_else(|| format!("failed to allocate global `{name}`"))?;
    if global.delete(scope, key.into()) == Some(true) {
        Ok(())
    } else {
        Err(format!("failed to remove global `{name}`"))
    }
}
