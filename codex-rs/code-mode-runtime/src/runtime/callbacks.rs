use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS;
use codex_code_mode_protocol::OutputAttribution;
use codex_protocol::ToolName;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::DEFAULT_LIST_KEYS_LIMIT;
use super::MAX_LIST_KEYS_LIMIT;
use super::MAX_OUTSTANDING_CALLBACKS_PER_CELL;
use super::MAX_SESSION_STORED_VALUE_BYTES;
use super::MAX_SESSION_STORED_VALUES;
use super::RuntimeEvent;
use super::RuntimeState;
use super::StoredValue;
use super::stored_value_entry_bytes;
use super::stored_value_limit_message;
use super::timers;
use super::value::normalize_output_image;
use super::value::serialize_output_text;
use super::value::throw_type_error;
use super::value::v8_value_to_json;

pub(super) fn tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let tool_index = match v8::Local::<v8::Uint32>::try_from(args.data()) {
        Ok(tool_index) => tool_index.value() as usize,
        Err(_) => {
            throw_type_error(scope, "invalid tool callback data");
            return;
        }
    };
    if reject_unavailable_callback(scope, Some(tool_index), &mut retval) {
        return;
    }
    let input = if args.length() == 0 {
        Ok(None)
    } else {
        v8_value_to_json(scope, args.get(0))
    };
    let input = match input {
        Ok(input) => input,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    // Only the canonical callable and its original payload are sent to the host.
    // A trusted catalog annotation selects local policy and result projection.
    let invocation = (|| {
        let state = scope
            .get_slot::<RuntimeState>()
            .ok_or_else(|| "runtime state unavailable".to_string())?;
        let tool = state
            .enabled_tools
            .get(tool_index)
            .ok_or_else(|| "tool callback data is out of range".to_string())?;
        let (semantic_name, semantic_input, timeout_override) = match state
            .enabled_tools
            .operation_semantics(tool_index, input.as_ref())?
        {
            Some((name, arguments)) => {
                let timeout_override = match (name.namespace.as_deref(), name.name.as_str()) {
                    // Agent waits own their deadlines and cleanup.
                    (_, "wait_agent") => Some(0),
                    // The producer supplies the configured poll deadline on
                    // the group, but its other operations use the cell default.
                    (None, "write_stdin") => tool.default_timeout_ms,
                    _ => None,
                };
                (name, Some(arguments), timeout_override)
            }
            None => (&tool.tool_name, input.as_ref(), tool.default_timeout_ms),
        };
        let default_timeout_ms = tool_timeout_default(
            semantic_name,
            semantic_input,
            timeout_override.unwrap_or(state.default_tool_timeout_ms),
        );
        Ok::<_, String>((
            tool.tool_name.clone(),
            tool.kind,
            semantic_name.clone(),
            default_timeout_ms,
        ))
    })();
    let (tool_name, tool_kind, semantic_name, default_timeout_ms) = match invocation {
        Ok(invocation) => invocation,
        Err(error) => {
            throw_type_error(scope, &error);
            return;
        }
    };
    let timeout_ms = match tool_timeout_ms(scope, args, default_timeout_ms) {
        Ok(timeout_ms) => timeout_ms,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };

    // Serialization and option getters can call exit() reentrantly.
    if reject_unavailable_callback(scope, Some(tool_index), &mut retval) {
        return;
    }

    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_type_error(scope, "failed to create tool promise");
        return;
    };
    let promise = resolver.get_promise(scope);

    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        reject_callback_limit(scope, resolver, promise, Some(tool_index), &mut retval);
        return;
    }

    let resolver = v8::Global::new(scope, resolver);
    let (id, event_tx) = {
        let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
            throw_type_error(scope, "runtime state unavailable");
            return;
        };
        let id = format!("{}:tool-{}", state.tool_call_id, state.next_tool_call_id);
        state.next_tool_call_id = state.next_tool_call_id.saturating_add(1);
        let event_tx = state.event_tx.clone();
        state.pending_tool_calls.insert(id.clone(), (resolver, semantic_name));
        (id, event_tx)
    };
    let causal_predecessors = super::causal::tool(scope, promise, &id);
    if event_tx
        .send(RuntimeEvent::ToolCall {
            id: id.clone(),
            causal_predecessors,
            name: tool_name,
            kind: tool_kind,
            input,
            timeout_ms,
        })
        .is_err()
    {
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.pending_tool_calls.remove(&id);
        }
        scope.terminate_execution();
    }
    if codex_protocol::timing::observations::enabled() {
        let cell = scope.get_slot::<RuntimeState>().map(|state| state.tool_call_id.clone());
        let context = scope.get_continuation_preserved_embedder_data();
        let graph_node = v8::Local::<v8::String>::try_from(context).ok()
            .map(|value| value.to_rust_string_lossy(scope))
            .map(|context| graph_trace_operation(&context).unwrap_or(context));
        let _ = codex_protocol::timing::observations::record("nested_tool_dispatched", "", "", &id,
            serde_json::json!({"cell_call_id":cell, "graph_node":graph_node,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
    retval.set(promise.into());
}

/// Private capability of the Promise aggregate wrapper, removed from globals
/// before cell code runs: (joinAll, resultPromise, membersArray). Provenance
/// only; it returns nothing and changes no scheduling or settlement.
pub(super) fn aggregate_observation_callback(
    scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let join_all = args.get(0).is_true();
    super::causal::aggregate(scope, join_all, args.get(1), args.get(2));
}

// Leave room for the enclosing runtime observation row (whose cap is 1 MiB).
const LEGACY_GRAPH_TRACE_BYTES: usize = 1024 * 1024 - 1024;
const MAX_GRAPH_NODES: u32 = 256;
const MAX_GRAPH_NAME_UNITS: usize = 256;

enum GraphName {
    Text(String),
    Utf16(Vec<u16>),
}

impl GraphName {
    fn read(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::Value>) -> Option<Self> {
        let value = v8::Local::<v8::String>::try_from(value).ok()?;
        let length = value.length();
        if !(1..=MAX_GRAPH_NAME_UNITS).contains(&length) {
            return None;
        }
        let mut units = [0; MAX_GRAPH_NAME_UNITS];
        let units = &mut units[..length];
        value.write_v2(scope, 0, units, v8::WriteFlags::empty());
        // JS accepts unpaired surrogates in IDs. Neither a lossy Rust string
        // nor a JSON string can distinguish them from all other JS IDs.
        Some(match String::from_utf16(units) {
            Ok(name) => Self::Text(name),
            Err(_) => Self::Utf16(units.to_vec()),
        })
    }

    fn trace_value(&self) -> serde_json::Value {
        match self {
            Self::Text(name) => serde_json::json!(name),
            Self::Utf16(units) => serde_json::json!({"utf16":units}),
        }
    }

    fn trace_operation(&self, graph: &str, index: u8) -> String {
        match self {
            Self::Text(name) => format!("{graph}:{name}"),
            Self::Utf16(_) => format!("{graph}/{index}"),
        }
    }
}

struct GraphTopology {
    names: Vec<GraphName>,
    deps: Vec<Vec<u8>>,
}

impl GraphTopology {
    fn read(
        scope: &mut v8::PinScope<'_, '_>,
        names: v8::Local<'_, v8::Value>,
        deps: v8::Local<'_, v8::Value>,
    ) -> Option<Self> {
        let names = v8::Local::<v8::Array>::try_from(names).ok()?;
        let deps = v8::Local::<v8::Array>::try_from(deps).ok()?;
        let count = names.length();
        if !(1..=MAX_GRAPH_NODES).contains(&count) || deps.length() != count {
            return None;
        }
        let mut graph = Self {
            names: Vec::with_capacity(count as usize),
            deps: Vec::with_capacity(count as usize),
        };
        for index in 0..count {
            let name = names.get_index(scope, index)?;
            graph.names.push(GraphName::read(scope, name)?);
            let row = v8::Local::<v8::Array>::try_from(deps.get_index(scope, index)?).ok()?;
            let len = row.length();
            if len >= count {
                return None;
            }
            let mut edges = Vec::with_capacity(len as usize);
            for offset in 0..len {
                let dep = v8::Local::<v8::Uint32>::try_from(row.get_index(scope, offset)?)
                    .ok()?
                    .value();
                if dep >= count || dep == index {
                    return None;
                }
                edges.push(dep as u8);
            }
            graph.deps.push(edges);
        }
        Some(graph)
    }

    fn trace_definition(&self, cell: &str) -> serde_json::Value {
        // Only expand a topology if it can fit the legacy trace shape. Count
        // escaped names once, then account for their repeated edge references.
        let text_lengths = self.names.iter().map(|name| match name {
            GraphName::Text(name) => serde_json::to_string(name).ok().map(|value| value.len()),
            GraphName::Utf16(_) => None,
        }).collect::<Option<Vec<_>>>();
        let names: Vec<_> = self.names.iter().map(GraphName::trace_value).collect();
        if let Some(lengths) = text_lengths {
            let size = 2 + self.deps.len().saturating_sub(1) + self.deps.iter().enumerate()
                .map(|(index, deps)| {
                    r#"{"id":,"deps":[]}"#.len() + lengths[index] + deps.len().saturating_sub(1)
                        + deps.iter().map(|&dep| lengths[usize::from(dep)]).sum::<usize>()
                }).sum::<usize>();
            let cell_size = serde_json::to_string(cell).map_or(usize::MAX, |value| value.len());
            if size.saturating_add(cell_size) <= LEGACY_GRAPH_TRACE_BYTES {
                return serde_json::Value::Array(self.deps.iter().enumerate().map(|(index, deps)| {
                    let deps: Vec<_> = deps.iter().map(|&dep| &names[usize::from(dep)]).collect();
                    serde_json::json!({"id":names[index], "deps":deps})
                }).collect());
            }
        }
        // Admission order indexes both arrays, and each row retains declared
        // edge order. Even the densest valid DAG fits the journal row budget.
        serde_json::json!({"encoding":"indexed-v1", "nodes":names, "deps":self.deps})
    }
}

fn graph_node_index(value: v8::Local<'_, v8::Value>) -> Option<u8> {
    u8::try_from(v8::Local::<v8::Uint32>::try_from(value).ok()?.value()).ok()
}

// The private V8 tag carries an index for causal lookup but preserves the
// original trace operation for scalar IDs, including IDs containing ':' or '/'.
fn graph_trace_operation(context: &str) -> Option<String> {
    let (graph, node) = context.split_once('/')?;
    if !graph.starts_with("graph-") {
        return None;
    }
    Some(match node.split_once(':') {
        Some((_, name)) => format!("{graph}:{name}"),
        None => context.to_owned(),
    })
}

/// Private adapter captured by the validated run_graph helper and then removed
/// from globals. V8 preserves this tag across async continuations, including
/// awaits and Promise.all. It changes no scheduling, admission or tool result.
pub(super) fn graph_observation_callback(
    scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let kind = args.get(0).to_rust_string_lossy(scope);
    let key = if kind == "graph" { format!("graph-{}", uuid::Uuid::new_v4()) }
        else { args.get(1).to_rust_string_lossy(scope) };
    let cell = scope.get_slot::<RuntimeState>().map(|state| state.tool_call_id.clone()).unwrap_or_default();
    match kind.as_str() {
        "helper" => {
            let id = format!("helper-{}", uuid::Uuid::new_v4());
            let context = scope.get_continuation_preserved_embedder_data();
            let context = v8::Local::<v8::String>::try_from(context).ok()
                .map(|value| value.to_rust_string_lossy(scope));
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() { state.causal.helper(id.clone(), context.as_deref()); }
            if let Some(value) = v8::String::new(scope, &id) { retval.set(value.into()); }
        }
        "helper_bind" => super::causal::bind_helper(scope, args.get(2), key),
        "graph_bind" => super::causal::bind_graph(scope, args.get(2), key),
        "helper_fork_after_patch" => {
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                state.causal.helper_fork_after_patch(&key);
            }
        }
        "helper_enter" => {
            let branch = args.get(2).uint32_value(scope).unwrap_or(u32::MAX);
            let previous = scope.get_continuation_preserved_embedder_data();
            if branch < 32 && let Some(value) = v8::String::new(scope, &format!("{key}/{branch}")) {
                scope.set_continuation_preserved_embedder_data(value.into());
            }
            retval.set(previous);
        }
        "helper_leave" => scope.set_continuation_preserved_embedder_data(args.get(2)),
        "graph" => {
            let topology = GraphTopology::read(scope, args.get(1), args.get(2));
            let trace_enabled = codex_protocol::timing::observations::enabled();
            let definition = topology.as_ref().filter(|_| trace_enabled)
                .map(|topology| topology.trace_definition(&cell));
            let context = scope.get_continuation_preserved_embedder_data();
            let context = v8::Local::<v8::String>::try_from(context).ok()
                .map(|value| value.to_rust_string_lossy(scope));
            if let Some(state) = scope.get_slot_mut::<RuntimeState>()
                && let Some(topology) = topology {
                state.causal.graph(&key, topology.deps, context.as_deref());
            }
            if trace_enabled {
                let shared = codex_code_mode_protocol::shared_monotonic_now();
                let data = match definition {
                    Some(definition) => serde_json::json!({"cell_call_id":cell,
                        "definition":definition, "shared_ns":shared}),
                    None => serde_json::json!({"cell_call_id":cell, "definition":null,
                        "definition_unavailable_reason":"invalid_topology", "shared_ns":shared}),
                };
                let observation = codex_protocol::timing::observations::Span::start("graph", "", "", &key, data);
                if let Some(state) = scope.get_slot_mut::<RuntimeState>()
                    && state.graph_observations.len() < 1024
                {
                    state.graph_observations.insert(key.clone(), observation);
                }
            }
            if let Some(value) = v8::String::new(scope, &key) { retval.set(value.into()); }
        }
        "enter" => {
            let previous = scope.get_continuation_preserved_embedder_data();
            retval.set(previous);
            if let (Some(index), Some(node)) = (graph_node_index(args.get(3)), GraphName::read(scope, args.get(2))) {
                let operation = node.trace_operation(&key, index);
                let context = match &node {
                    GraphName::Text(name) => format!("{key}/{index}:{name}"),
                    GraphName::Utf16(_) => operation.clone(),
                };
                let observation = codex_protocol::timing::observations::Span::start("graph_node", "", "", &operation,
                    serde_json::json!({"graph_id":key, "node_id":node.trace_value(), "cell_call_id":cell,
                        "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
                if let Some(state) = scope.get_slot_mut::<RuntimeState>()
                    && state.graph_observations.len() < 1024
                {
                    state.graph_observations.insert(operation, observation);
                }
                if let Some(value) = v8::String::new(scope, &context) {
                    scope.set_continuation_preserved_embedder_data(value.into());
                }
            }
        }
        "leave" => {
            if let Some(index) = graph_node_index(args.get(3)) {
                if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                    state.causal.graph_finished(&key, index);
                }
                if let Some(node) = GraphName::read(scope, args.get(2)) {
                    let operation = node.trace_operation(&key, index);
                    let outcome = args.get(5).to_rust_string_lossy(scope);
                    if let Some(observation) = scope.get_slot_mut::<RuntimeState>()
                        .and_then(|state| state.graph_observations.remove(&operation)) {
                        observation.finish(&outcome, serde_json::json!({"shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
                    }
                }
            }
            scope.set_continuation_preserved_embedder_data(args.get(4));
        }
        "finish" => {
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                state.causal.graph_finished_all(&key);
            }
            let outcome = args.get(2).to_rust_string_lossy(scope);
            if let Some(observation) = scope.get_slot_mut::<RuntimeState>()
                .and_then(|state| state.graph_observations.remove(&key)) {
                observation.finish(&outcome, serde_json::json!({"shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
            }
        }
        _ => {}
    }
}

/// Explicit presentation for cloned, annotated or stored results. The caller
/// supplies the formatter; JSON shape never grants tool provenance.
pub(super) fn format_tool_result_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(name) = args.get(0).to_string(scope) else {
        throw_type_error(
            scope,
            "format_tool_result requires an enabled tool name and a result",
        );
        return;
    };
    let max_name_bytes = scope.get_slot::<RuntimeState>().map_or(0, |state| {
        state.enabled_tools.by_requested_name.keys().map(String::len).max().unwrap_or(0)
    });
    let Ok(name) = super::value::bounded_string(scope, name, max_name_bytes) else {
        throw_type_error(scope, "format_tool_result requires an enabled tool name");
        return;
    };
    let tool = scope.get_slot::<RuntimeState>().and_then(|state| {
        state
            .enabled_tools
            .resolve_requested_name(&name)
            .and_then(|index| state.enabled_tools.get(index))
            .map(|tool| tool.tool_name.clone())
    });
    let Some(tool) = tool else {
        throw_type_error(scope, "format_tool_result requires an enabled tool name");
        return;
    };
    let raw = match v8_value_to_json(scope, args.get(1)) {
        Ok(Some(raw)) => raw,
        _ => {
            throw_type_error(scope, "format_tool_result requires a serializable result");
            return;
        }
    };
    let Some(value) = super::value::json_to_v8(scope, &raw) else {
        throw_type_error(scope, "failed to format result");
        return;
    };
    if let Some(projected) = codex_code_mode_protocol::printed_tool_result(&tool, &raw)
        && let Err(error) =
            super::output_projection::register(scope, value, &raw, &projected, false)
    {
        throw_type_error(scope, &error);
        return;
    }
    match super::output_projection::stringify(scope, value) {
        Some(text) => retval.set(text.into()),
        None => throw_type_error(scope, "failed to format result"),
    }
}

pub(super) fn text_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    if skip_output_conversion(scope, value) {
        return;
    }
    let mut attribution = OutputAttribution::default();
    let text = match serialize_output_text(scope, value, &mut attribution) {
        Ok(text) => text,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        state.emit_output(text_content_item(text, attribution));
    }
    retval.set(v8::undefined(scope).into());
}

/// `console.log(...)` and its siblings forward to `text(...)`, joining every
/// argument with one space the way a terminal would. Scripts written for Node
/// then produce model-visible output instead of a `console is not defined`
/// failure that costs a whole model round.
pub(super) fn console_log_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if skip_output_conversion(scope, args.get(0)) {
        return;
    }
    let mut output = String::new();
    let mut attribution = OutputAttribution::default();
    for index in 0..args.length() {
        if index != 0 {
            output.push(' ');
        }
        let offset = output.len();
        let remaining = super::value::MAX_PAYLOAD_BYTES.saturating_sub(offset);
        let mut argument_attribution = OutputAttribution::default();
        match super::value::serialize_console_text(
            scope,
            args.get(index),
            remaining,
            &mut argument_attribution,
        ) {
            Ok(text) => {
                output.push_str(&text);
                append_console_attribution(&mut attribution, argument_attribution, offset);
            }
            Err(error_text) => {
                throw_type_error(scope, &error_text);
                return;
            }
        }
    }
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        state.emit_output(text_content_item(output, attribution));
    }
    retval.set(v8::undefined(scope).into());
}

fn text_content_item(text: String, attribution: OutputAttribution) -> FunctionCallOutputContentItem {
    if attribution.source_frames.is_empty() && attribution.search_records.is_empty() {
        FunctionCallOutputContentItem::InputText { text }
    } else {
        FunctionCallOutputContentItem::AttributedText { text, attribution }
    }
}

fn append_console_attribution(
    output: &mut OutputAttribution,
    argument: OutputAttribution,
    offset: usize,
) {
    const MAX_RECORDS: usize = 256;
    let frames_left = MAX_RECORDS.saturating_sub(output.source_frames.len());
    output.source_frames.extend(
        argument.source_frames.into_iter().take(frames_left).map(|mut frame| {
            frame.label_start += offset;
            frame.body_start += offset;
            frame.body_end += offset;
            frame
        }),
    );
    let records_left = MAX_RECORDS.saturating_sub(output.search_records.len());
    output.search_records.extend(
        argument.search_records.into_iter().take(records_left).map(|mut record| {
            record.start += offset;
            record.end += offset;
            record
        }),
    );
}

pub(super) fn image_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut retval: v8::ReturnValue<'s, v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let detail_override = if args.length() < 2 {
        None
    } else {
        let detail = args.get(1);
        if let Ok(detail_text) = v8::Local::<v8::String>::try_from(detail) {
            match super::value::bounded_string(scope, detail_text, 8) {
                Ok(detail) => Some(detail),
                Err(error) => {
                    throw_type_error(scope, &error);
                    return;
                }
            }
        } else if detail.is_null() || detail.is_undefined() {
            None
        } else {
            throw_type_error(scope, "image detail must be a string when provided");
            return;
        }
    };
    let image_item = match normalize_output_image(scope, value, detail_override) {
        Ok(image_item) => image_item,
        Err(()) => return,
    };
    let crop_notice = image_crop_notice(scope, value);
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        if let Some(text) = crop_notice {
            state.emit_crop(
                FunctionCallOutputContentItem::InputText { text },
                image_item,
            );
        } else {
            state.emit_output(image_item);
        }
    }
    retval.set(v8::undefined(scope).into());
}

// Native view_image crops carry a short notice with stored-pixel coordinates,
// source dimensions, and any relevant orientation or animation qualification.
// Do not invoke getters or add metadata to raw MCP or whole-image inputs.
fn image_crop_notice<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<String> {
    fn own_data<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
        name: &str,
    ) -> Option<v8::Local<'s, v8::Value>> {
        let key = v8::String::new(scope, name)?;
        super::causal::descriptor_field(scope, object, key.into(), "value")
    }

    if value.is_proxy() || value.is_array() {
        return None;
    }
    let object = v8::Local::<v8::Object>::try_from(value).ok()?;
    let region = own_data(scope, object, "region")?;
    if !region.is_object() || region.is_proxy() {
        return None;
    }
    let region = v8::Local::<v8::Object>::try_from(region).ok()?;
    if !["x", "y", "width", "height"]
        .into_iter()
        .all(|name| own_data(scope, region, name).is_some_and(|v| v.is_uint32()))
        || !["source_width", "source_height"]
            .into_iter()
            .all(|name| own_data(scope, object, name).is_some_and(|v| v.is_uint32()))
    {
        return None;
    }
    let notice = v8::Local::<v8::String>::try_from(own_data(scope, object, "notice")?).ok()?;
    super::value::bounded_string(scope, notice, 512)
        .ok()
        .filter(|notice| !notice.is_empty())
}

pub(super) fn generated_image_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let image_item = match normalize_output_image(scope, value, /*detail_override*/ None) {
        Ok(image_item) => image_item,
        Err(()) => return,
    };
    let output_hint = match generated_image_output_hint(scope, value) {
        Ok(output_hint) => output_hint,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        state.emit_output(image_item);
    }
    if let Some(output_hint) = output_hint
        && !skip_output_conversion(scope, output_hint.into())
    {
        let text = match super::value::bounded_string(
            scope,
            output_hint,
            super::MAX_BUFFERED_OUTPUT_BYTES,
        ) {
            Ok(text) => text,
            Err(error_text) => {
                throw_type_error(scope, &error_text);
                return;
            }
        };
        if let Some(state) = scope.get_slot::<RuntimeState>() {
            state.emit_output(FunctionCallOutputContentItem::InputText { text });
        }
    }
    retval.set(v8::undefined(scope).into());
}

fn generated_image_output_hint<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<Option<v8::Local<'s, v8::String>>, String> {
    let object = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| "generatedImage expects an image generation result object".to_string())?;
    let key = v8::String::new(scope, "output_hint")
        .ok_or_else(|| "failed to allocate generatedImage helper keys".to_string())?;
    let output_hint = object
        .get(scope, key.into())
        .ok_or_else(|| "failed to read generatedImage output_hint".to_string())?;
    if output_hint.is_undefined() {
        return Ok(None);
    }
    let output_hint = v8::Local::<v8::String>::try_from(output_hint)
        .map_err(|_| "generatedImage output_hint must be a string when provided".to_string())?;
    if output_hint.utf8_length(scope) > super::MAX_BUFFERED_OUTPUT_BYTES {
        return Err(format!(
            "payload exceeds its limit of {} bytes",
            super::MAX_BUFFERED_OUTPUT_BYTES,
        ));
    }
    // Validate once, but keep the V8 handle until the image is charged. The
    // text admission guard can then reject a hint without copying its payload.
    Ok(Some(output_hint))
}

/// Private to the workflow closure. One argument hashes UTF-8, two retain
/// a revision, three look it up by its framed key and expected digest.
pub(super) fn snapshot_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    use sha2::Digest;
    let Ok(input) = v8::Local::<v8::String>::try_from(args.get(0)) else { return };
    let Ok(input) = super::value::bounded_string(scope, input, MAX_SESSION_STORED_VALUE_BYTES) else { return };
    if args.length() == 1 {
        let hash = hex::encode(sha2::Sha256::digest(input.as_bytes()));
        if let Some(hash) = v8::String::new(scope, &hash) { retval.set(hash.into()); }
        return;
    }
    let Ok(path) = v8::Local::<v8::String>::try_from(args.get(1)) else { return };
    let Ok(path) = super::value::bounded_string(scope, path, 128 * 1024) else { return };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return };
    let mut cache = state.preimages.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if args.length() == 2 {
        // The key includes the expected SHA-256; recheck on retrieval.
        let Ok((_, _, hash)) = serde_json::from_str::<(String, String, String)>(&path) else { return };
        if hash != hex::encode(sha2::Sha256::digest(input.as_bytes())) { return }
        cache.retain(|(key, _, _)| *key != path);
        let mut size = cache.iter().map(|(k, _, body)| k.len() + body.len()).sum::<usize>();
        while cache.len() >= 256 || size + input.len() + path.len() > MAX_SESSION_STORED_VALUE_BYTES + 128 * 1024 {
            let Some((key, _, body)) = cache.pop_front() else { return };
            size -= key.len() + body.len();
        }
        cache.push_back((path, hash, input.into()));
        return;
    }
    let Some(index) = cache.iter().position(|(key, hash, _)| *key == input && *hash == path) else { return };
    let Some(entry) = cache.remove(index) else { return };
    let content = std::sync::Arc::clone(&entry.2);
    cache.push_back(entry);
    drop(cache);
    if let Some(text) = v8::String::new(scope, &content) { retval.set(text.into()); }
}

pub(super) fn store_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let key = match args.get(0).to_string(scope) {
        Some(key) => match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES)
        {
            Ok(key) => key,
            Err(_) => {
                reject_storage_limit(scope);
                return;
            }
        },
        None => {
            throw_type_error(scope, "store key must be a string");
            return;
        }
    };
    let admission = scope.get_slot::<RuntimeState>().and_then(|state| {
        if (!state.stored_value_writes.contains_key(&key)
            && state.stored_value_writes.len() >= 2 * MAX_SESSION_STORED_VALUES)
            || (!state.stored_values.contains_key(&key)
                && state.stored_values.len() >= MAX_SESSION_STORED_VALUES)
        {
            return None;
        }
        let key_bytes = stored_value_entry_bytes(&key, &serde_json::Value::Null).saturating_sub(4);
        MAX_SESSION_STORED_VALUE_BYTES
            .checked_sub(state.total_stored_value_bytes)
            .and_then(|available| {
                available.checked_add(
                    state
                        .stored_values
                        .get(&key)
                        .map_or(0, |stored| stored.bytes),
                )
            })
            .and_then(|available| available.checked_sub(key_bytes))
    });
    let Some(max_bytes) = admission else {
        let entry_limit = scope.get_slot::<RuntimeState>().is_some_and(|state| {
            state.stored_values.len() >= MAX_SESSION_STORED_VALUES && !state.stored_values.contains_key(&key)
        });
        reject_store_admission(scope, entry_limit);
        return;
    };
    let value = args.get(1);
    let serialized = match super::value::v8_value_to_json_with_limit(scope, value, max_bytes) {
        Ok(Some(value)) => value,
        Ok(None) => {
            let kind = value.type_of(scope).to_rust_string_lossy(scope);
            throw_type_error(
                scope,
                &format!("Unable to store {key:?}: {kind} is not a plain JSON-serializable value."),
            );
            return;
        }
        Err(super::value::JsonConversionError::TooLarge) => {
            reject_storage_limit(scope);
            return;
        }
        Err(super::value::JsonConversionError::Invalid(error_text)) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    let (presentation, required) =
        super::output_projection::capture_stored_presentation(scope, value).unwrap_or_default();
    if required && presentation.is_none() {
        reject_storage_limit(scope);
        return;
    }
    if scope.is_execution_terminating() {
        return;
    }
    let limit_error = scope.get_slot_mut::<RuntimeState>().and_then(|state| {
        if state.exit_requested {
            return None;
        }
        let plain = StoredValue::new(&key, serialized);
        let mut stored = plain.clone().with_presentation(presentation);
        let previous_bytes = state.stored_values.get(&key).map(|previous| previous.bytes);
        let remaining = MAX_SESSION_STORED_VALUE_BYTES.saturating_sub(
            state
                .total_stored_value_bytes
                .saturating_sub(previous_bytes.unwrap_or(0)),
        );
        // Presentation is optional; never reject an otherwise admissible value
        // merely because its display recipe would exceed the existing limit.
        // Review readbacks and changed sections are reusable data, not an
        // optional display recipe. Reject atomically rather than lose them.
        if stored.bytes > remaining && !required {
            // Prefer the small native extraction records to optional display
            // deltas. Never invent provenance for an unrecognized object.
            let mut records = stored.presentation.as_deref()
                .and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
            records.retain(|record| record.get("extractionTool").is_some());
            stored = if records.is_empty() {
                plain
            } else {
                let compact = plain.clone().with_presentation(Some(serde_json::Value::Array(records)));
                if compact.bytes <= remaining { compact } else { plain }
            };
        }
        let total_bytes = state
            .total_stored_value_bytes
            .checked_sub(previous_bytes.unwrap_or(0))
            .and_then(|total| total.checked_add(stored.bytes));
        // Serialization may run user toJSON methods and reenter storage.
        if (state.stored_value_writes.contains_key(&key)
            || state.stored_value_writes.len() < 2 * MAX_SESSION_STORED_VALUES)
            && state.stored_values.len() + usize::from(previous_bytes.is_none())
            <= MAX_SESSION_STORED_VALUES
            && let Some(total_bytes) =
                total_bytes.filter(|total| *total <= MAX_SESSION_STORED_VALUE_BYTES)
        {
            state.total_stored_value_bytes = total_bytes;
            state.stored_values.insert(key.clone(), stored.clone());
            state.stored_value_writes.insert(key, stored);
            return None;
        }

        // Admission is transactional: rejection leaves the previous values and
        // staged writes intact. An uncaught exception still rejects the cell.
        Some(previous_bytes.is_none() && state.stored_values.len() >= MAX_SESSION_STORED_VALUES)
    });
    if let Some(entry_limit) = limit_error {
        reject_store_admission(scope, entry_limit);
    }
}

fn reject_store_admission(scope: &mut v8::PinScope<'_, '_>, entry_limit: bool) {
    if entry_limit && !scope.is_execution_terminating()
        && let Some(state) = scope.get_slot_mut::<RuntimeState>()
    {
        state.storage_limit_rejected = true;
        throw_type_error(scope, &format!(
            "Session storage has {MAX_SESSION_STORED_VALUES} entries; a new key cannot fit. Reuse an existing key or delete only an obsolete one. Preserve results; do not rerun producers."
        ));
    } else {
        reject_storage_limit(scope);
    }
}

fn reject_storage_limit(scope: &mut v8::PinScope<'_, '_>) {
    if scope.is_execution_terminating() {
        return;
    }
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.storage_limit_rejected = true;
    }
    throw_type_error(scope, &stored_value_limit_message());
}

pub(super) fn load_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let key = match args.get(0).to_string(scope) {
        Some(key) => match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES) {
            Ok(key) => key,
            Err(_) => {
                throw_type_error(scope, "load key exceeds the session storage byte limit");
                return;
            }
        },
        None => {
            throw_type_error(scope, "load key must be a string");
            return;
        }
    };
    if let Some(state) = scope.get_slot_mut::<RuntimeState>()
        && let Some(reads) = state.stored_value_reads.as_mut()
    {
        // Track missing keys too: concurrent creation can invalidate a decision.
        // Bound metadata independently of the size of values loaded by the cell.
        if key.len() > 4096
            || (!reads.contains(&key) && reads.len() >= super::MAX_SESSION_STORED_VALUES)
        {
            state.stored_value_reads = None;
        } else {
            reads.insert(key.clone());
        }
    }
    let value = scope
        .get_slot::<RuntimeState>()
        .and_then(|state| state.stored_values.get(&key))
        .cloned();
    let Some(value) = value else {
        retval.set(v8::undefined(scope).into());
        return;
    };
    let presentation = value.presentation.clone();
    let Some(value) = value
        .serialized
        .as_deref()
        .and_then(|json| super::value::serialized_json_to_v8(scope, json.get()))
    else {
        throw_type_error(scope, "failed to load stored value");
        return;
    };
    if let Some(presentation) = presentation
        && super::output_projection::restore_stored_presentation(scope, value, &presentation)
            .is_none()
    {
        throw_type_error(scope, "failed to restore stored presentation");
        return;
    }
    retval.set(value);
}

pub(super) fn delete_stored_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if !args.get(0).is_string() {
        throw_type_error(scope, "deleteStored key must be a string");
        return;
    }
    let Some(key) = args.get(0).to_string(scope) else {
        return;
    };
    let key = match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES) {
        Ok(key) => key,
        Err(_) => {
            reject_storage_limit(scope);
            return;
        }
    };
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    // Bound transaction metadata, including deletion of absent keys.
    let deletion = StoredValue::deletion(&key);
    let deletion_bytes = state
        .stored_value_writes
        .iter()
        .filter(|(existing, value)| *existing != &key && value.deleted)
        .fold(deletion.bytes, |total, (_, value)| {
            total.saturating_add(value.bytes)
        });
    if deletion_bytes > MAX_SESSION_STORED_VALUE_BYTES
        || (!state.stored_value_writes.contains_key(&key)
            && state.stored_value_writes.len() >= 2 * MAX_SESSION_STORED_VALUES)
    {
        reject_storage_limit(scope);
        return;
    }
    let previous = state.stored_values.remove(&key);
    if let Some(value) = &previous {
        state.total_stored_value_bytes -= value.bytes;
    }
    state.stored_value_writes.insert(key, deletion);
    retval.set(v8::Boolean::new(scope, previous.is_some()).into());
}

pub(super) fn list_keys_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let options = if args.get(0).is_undefined() {
        serde_json::json!({})
    } else {
        match super::value::v8_value_to_json(scope, args.get(0)) {
            Ok(Some(value)) if value.is_object() => value,
            _ => {
                throw_type_error(
                    scope,
                    "listKeys options must be {after?: string, limit?: number}",
                );
                return;
            }
        }
    };
    let after = options.get("after").and_then(serde_json::Value::as_str);
    let limit = options
        .get("limit")
        .map_or(Some(DEFAULT_LIST_KEYS_LIMIT), serde_json::Value::as_u64);
    // A page larger than the ceiling is clamped, not rejected: the result
    // carries `next_after`, so the caller still reaches every key, and the
    // sibling `max_output_tokens` ceiling in the same contract clamps too.
    // Rejecting instead aborted the whole cell, discarding unrelated work
    // batched after the call. Zero and non-integers remain type errors: no page
    // size satisfies them, so clamping would answer a different question.
    let Some(limit) = limit
        .filter(|limit| *limit > 0)
        .map(|limit| limit.min(MAX_LIST_KEYS_LIMIT))
    else {
        throw_type_error(
            scope,
            &format!(
                "listKeys limit must be a positive integer; it is capped at {MAX_LIST_KEYS_LIMIT}"
            ),
        );
        return;
    };
    if options.get("after").is_some() && after.is_none() {
        throw_type_error(scope, "listKeys after must be a string");
        return;
    }
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    // Enumeration observes absence too; reject phantom writes on commit.
    state.stored_value_reads = None;
    // Retain only the page and its lookahead, borrowing keys until selection
    // finishes. Small-page enumeration must not clone/sort the whole suffix.
    let page_len = limit as usize;
    let mut selected = std::collections::BinaryHeap::with_capacity(page_len + 1);
    for key in state
        .stored_values
        .keys()
        .filter(|key| after.is_none_or(|after| key.as_str() > after))
    {
        if selected.len() <= page_len {
            selected.push(key);
        } else if let Some(mut largest) = selected.peek_mut()
            && key < *largest
        {
            *largest = key;
        }
    }
    let more = selected.len() > page_len;
    let keys = selected
        .into_sorted_vec()
        .into_iter()
        .take(page_len)
        .cloned()
        .collect::<Vec<_>>();
    // Use admission's cached byte counts, including display recipes. Recovery
    // must not deserialize every retained result just to discover its cost.
    // Align sizes with keys instead of duplicating potentially large key text.
    let entry_bytes = keys
        .iter()
        .map(|key| state.stored_values[key].bytes)
        .collect::<Vec<_>>();
    let result = serde_json::json!({
        "next_after": if more { keys.last().cloned() } else { None }, "keys": keys,
        "entry_bytes": entry_bytes,
        "usage": {"entries": state.stored_values.len(), "bytes": state.total_stored_value_bytes,
            "entry_limit": MAX_SESSION_STORED_VALUES, "byte_limit": MAX_SESSION_STORED_VALUE_BYTES},
    });
    if let Some(value) = super::value::serialized_json_to_v8(scope, &result.to_string()) {
        retval.set(value);
    }
}

pub(super) fn notify_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if reject_unavailable_callback(scope, None, &mut retval) {
        return;
    }
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let text = match super::value::serialize_output_text_with_limit(
        scope,
        value,
        super::value::MAX_NOTIFICATION_BYTES,
    ) {
        Ok(text) => text,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if text.trim().is_empty() {
        throw_type_error(scope, "notify expects non-empty text");
        return;
    }
    if reject_unavailable_callback(scope, None, &mut retval) {
        return;
    }
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_type_error(scope, "failed to create notification promise");
        return;
    };
    let promise = resolver.get_promise(scope);
    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        reject_callback_limit(scope, resolver, promise, None, &mut retval);
        return;
    }
    let resolver = v8::Global::new(scope, resolver);
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        throw_type_error(scope, "runtime state unavailable");
        return;
    };
    let id = format!("notify-{}", state.next_notification_id);
    state.next_notification_id = state.next_notification_id.saturating_add(1);
    state.pending_notifications.insert(id.clone(), resolver);
    if state
        .event_tx
        .send(RuntimeEvent::Notify {
            id: Some(id.clone()),
            call_id: state.tool_call_id.clone(),
            text,
        })
        .is_err()
    {
        state.pending_notifications.remove(&id);
        scope.terminate_execution();
    }
    retval.set(promise.into());
}

fn skip_output_conversion(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> bool {
    if scope.is_execution_terminating()
        || scope.get_slot::<RuntimeState>().is_some_and(|state| state.exit_requested)
    {
        return true;
    }
    let bytes = v8::Local::<v8::String>::try_from(value)
        .map(|value| value.utf8_length(scope))
        .unwrap_or(0);
    let Some(state) = scope.get_slot::<RuntimeState>() else {
        return false;
    };
    let Some(event) = state.output_admission.reject_before_conversion(bytes) else {
        return false;
    };
    if let Some(event) = event {
        let _ = state.event_tx.send(event);
    }
    true
}

fn reject_unavailable_callback(
    scope: &mut v8::PinScope<'_, '_>,
    tool_index: Option<usize>,
    retval: &mut v8::ReturnValue<v8::Value>,
) -> bool {
    if scope.is_execution_terminating()
        || scope
            .get_slot::<RuntimeState>()
            .is_some_and(|state| state.exit_requested || state.event_tx.is_closed())
    {
        scope.terminate_execution();
        return true;
    }
    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        if let Some(resolver) = v8::PromiseResolver::new(scope) {
            let promise = resolver.get_promise(scope);
            reject_callback_limit(scope, resolver, promise, tool_index, retval);
        } else {
            throw_type_error(scope, "failed to create callback promise");
        }
        return true;
    }
    false
}

fn reject_callback_limit(
    scope: &mut v8::PinScope<'_, '_>,
    resolver: v8::Local<'_, v8::PromiseResolver>,
    promise: v8::Local<'_, v8::Promise>,
    tool_index: Option<usize>,
    retval: &mut v8::ReturnValue<v8::Value>,
) {
    let message = format!(
        "code mode cell exceeded its limit of {MAX_OUTSTANDING_CALLBACKS_PER_CELL} outstanding tool and notification callbacks"
    );
    let mut failure = ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message);
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    // This invocation can be submitted separately if a slot becomes free,
    // but the refusal owns neither a waiter nor a resumable operation.
    failure.safe_next_actions.clear();
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        let requested_tool = tool_index.and_then(|index| state.enabled_tools.get(index));
        failure.details = Some(serde_json::json!({
            "reason": "callback_capacity",
            "callback_kind": if tool_index.is_some() { "tool" } else { "notification" },
            "requested_tool": requested_tool.map(|tool| &tool.tool_name),
            "limit": MAX_OUTSTANDING_CALLBACKS_PER_CELL,
            "outstanding_callbacks": state.outstanding_callbacks(),
        }));
    }
    // Preserve the caught Error's message while exposing the same typed
    // descriptor as a nested tool failure.
    let error = super::value::error_value(scope, &failure.message);
    if let Ok(detail) = serde_json::to_value(failure)
        && let Ok(object) = v8::Local::<v8::Object>::try_from(error)
        && let Some(value) = super::value::json_to_v8(scope, &detail)
        && let Some(key) = v8::String::new(scope, "tool_failure")
    {
        object.create_data_property(scope, key.into(), value);
    }
    resolver.reject(scope, error);
    retval.set(promise.into());
}

fn tool_timeout_default(
    semantic_name: &ToolName,
    input: Option<&serde_json::Value>,
    fallback: u64,
) -> u64 {
    if semantic_name.namespace.is_none() {
        let is_write_stdin = semantic_name.name == "write_stdin";
        if is_write_stdin
            && let Some(timeout_ms) =
                input.and_then(|input| input["event_filter"]["timeout_ms"].as_u64())
        {
            // A filtered subscription owns a finite lifetime, unlike an
            // open-ended passive output wait. Preserve wrapper headroom
            // and bounded workspace admission rather than dropping it.
            return codex_code_mode_protocol::tool_owned_timeout_with_grace(timeout_ms);
        }
        if is_write_stdin
            && input.is_some_and(|input| {
                input["status_only"] != true
                    && input["event_filter"].is_null()
                    && input["wait_for_output"].as_bool().unwrap_or_else(|| {
                        input["chars"].as_str().unwrap_or_default().is_empty()
                            && input["yield_time_ms"].is_null()
                            && input["terminate"] != true
                            && input["close_stdin"] != true
                    })
            })
        {
            return 0;
        }
        if semantic_name.name == "wait_processes"
            && let Some(timeout_ms) = input.and_then(|input| input["timeout_ms"].as_u64())
        {
            return codex_code_mode_protocol::tool_owned_timeout_with_grace(timeout_ms);
        }
    }
    // Zero is a host-owned policy (never a valid explicit option): the
    // invoked tool owns a longer deadline than the wrapper can express.
    if fallback == 0 {
        0
    } else {
        fallback.clamp(1, MAX_TOOL_TIMEOUT_MS)
    }
}

fn tool_timeout_ms(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    default_timeout_ms: u64,
) -> Result<u64, String> {
    if args.length() < 2 || args.get(1).is_undefined() {
        return Ok(default_timeout_ms);
    }
    let options = v8::Local::<v8::Object>::try_from(args.get(1))
        .map_err(|_| "nested tool options must be an object containing `timeout_ms`".to_string())?;
    let key = v8::String::new(scope, "timeout_ms")
        .ok_or_else(|| "failed to allocate nested tool option key".to_string())?;
    let value = options
        .get(scope, key.into())
        .ok_or_else(|| "failed to read nested tool timeout_ms".to_string())?;
    if value.is_undefined() {
        return Ok(default_timeout_ms);
    }
    // Control options are typed, not JavaScript-coercible inputs. In particular
    // do not invoke user valueOf/toString code before dispatch admission.
    if !value.is_number() {
        return Err("nested tool timeout_ms must be a primitive number".to_string());
    }
    let timeout_ms = value
        .number_value(scope)
        .ok_or_else(|| "nested tool timeout_ms must be a positive integer".to_string())?;
    if !timeout_ms.is_finite()
        || timeout_ms.fract() != 0.0
        || timeout_ms < 1.0
        || timeout_ms > MAX_TOOL_TIMEOUT_MS as f64
    {
        return Err(format!(
            "nested tool timeout_ms must be a positive integer no greater than {MAX_TOOL_TIMEOUT_MS}"
        ));
    }
    Ok(timeout_ms as u64)
}

pub(super) fn is_proxy_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    retval.set_bool(args.get(0).is_proxy());
}

pub(super) fn monotonic_now_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let elapsed = scope.get_slot::<RuntimeState>().map_or(0.0, |state| {
        state.monotonic_origin.elapsed().as_secs_f64() * 1_000.0
    });
    retval.set(v8::Number::new(scope, elapsed).into());
}

/// Enumerate only the bounded, versioned search-helper namespace. Do not
/// convert retained result bodies back to V8 just to reclaim their quota.
pub(super) fn expired_search_keys_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(now) = args.get(0).integer_value(scope).and_then(|now| u64::try_from(now).ok()) else {
        return;
    };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return; };
    #[derive(serde::Deserialize)]
    struct LegacyTraversalExpiry {
        version: u64,
        expires_at: u64,
    }
    let keys: Vec<_> = state.stored_values.iter().filter(|(key, value)| {
        if let Some(id) = key.strip_prefix("__search_files_v1_") {
            // Legacy keys have no time prefix. Read only expiry metadata, not
            // the result into V8 or an owned JSON value.
            return !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && value.serialized.as_ref().is_some_and(|raw| {
                    serde_json::from_str::<LegacyTraversalExpiry>(raw.get())
                        .is_ok_and(|meta| meta.version == 1 && meta.expires_at <= now)
                });
        }
        key.strip_prefix("__search_files_v2_")
            .and_then(|rest| rest.split_once('_'))
            .is_some_and(|(expiry, nonce)| {
                expiry.len() == 13 && !nonce.is_empty()
                    && nonce.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                    && expiry.parse::<u64>().is_ok_and(|expiry| expiry <= now)
            })
    }).map(|(key, _)| key.clone()).collect();
    let result = v8::Array::new(scope, 0);
    for (index, key) in keys.into_iter().enumerate() {
        let Some(key) = v8::String::new(scope, &key) else { return; };
        if result.set_index(scope, index as u32, key.into()) != Some(true) { return; }
    }
    retval.set(result.into());
}

pub(super) fn callback_capacity_available(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let available = scope.get_slot::<RuntimeState>().is_some_and(RuntimeState::can_admit_callback);
    retval.set(v8::Boolean::new(scope, available).into());
}

pub(super) fn set_timeout_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let timeout_id = match timers::schedule_timeout(scope, args) {
        Ok(Some(timeout_id)) => timeout_id,
        Ok(None) => return,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };

    retval.set(v8::Number::new(scope, timeout_id as f64).into());
}

pub(super) fn clear_timeout_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if let Err(error_text) = timers::clear_timeout(scope, args) {
        throw_type_error(scope, &error_text);
        return;
    }

    retval.set(v8::undefined(scope).into());
}

pub(super) fn yield_control_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    if let Some(state) = scope.get_slot::<RuntimeState>()
        && !state.exit_requested
        && let Some(event) = state.output_admission.admit_yield()
    {
        let _ = state.event_tx.send(event);
    }
}

pub(super) fn exit_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.exit_requested = true;
    }
    scope.terminate_execution();
}
