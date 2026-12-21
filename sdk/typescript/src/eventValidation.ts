import type { ThreadEvent } from "./events";

type ObjectValue = Record<string, unknown>;
const object = (value: unknown): value is ObjectValue =>
  value !== null && typeof value === "object" && !Array.isArray(value);
const text = (value: unknown): value is string => typeof value === "string";
const envelope = (value: unknown): value is ObjectValue & { type: string } =>
  object(value) && text(value.type);
const oneOf = (value: unknown, options: readonly string[]) =>
  text(value) && options.includes(value);
const nullableNumber = (value: unknown) =>
  value === null || (typeof value === "number" && Number.isFinite(value));
const identity = (value: unknown): value is string => text(value) && value.trim().length > 0;
const count = (value: unknown) =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const optionalText = (value: unknown) => value === undefined || text(value);
const optionalCount = (value: unknown) => value === undefined || count(value);
const nullableText = (value: unknown) => value === null || text(value);
const commandOutputMetadata = (value: unknown) =>
  value === undefined ||
  (object(value) &&
    optionalText(value.incarnation) &&
    [
      "process_exited",
      "output_drained",
      "aggregated_output_is_exact",
      "streams_are_exact",
      "decoding_lossy",
      "display_reduced",
      "search_no_match",
    ].every((key) => typeof value[key] === "boolean") &&
    (value.sandbox_denied === undefined || typeof value.sandbox_denied === "boolean") &&
    nullableText(value.failure_cause) &&
    nullableText(value.raw_output_artifact_id));
const error = (value: unknown) =>
  object(value) && text(value.message) && optionalText(value.code) && optionalText(value.phase);
const usage = (value: unknown) =>
  value === null ||
  (object(value) &&
    count(value.input_tokens) &&
    count(value.cached_input_tokens) &&
    count(value.output_tokens) &&
    (value.reasoning_output_tokens === undefined || count(value.reasoning_output_tokens)) &&
    (value.coverage === undefined ||
      (object(value.coverage) &&
        [
          "receipts",
          "input_tokens",
          "cached_input_tokens",
          "output_tokens",
          "reasoning_output_tokens",
          "total_tokens",
          "invalid_receipts",
        ].every((key) => count((value.coverage as ObjectValue)[key])) &&
        optionalCount(value.coverage.reported_receipts) &&
        optionalCount(value.coverage.cache_write_input_tokens) &&
        optionalCount(value.coverage.cache_write_receipts) &&
        typeof value.coverage.saturated === "boolean")));
const surfaced = (value: unknown) =>
  value === undefined ||
  (object(value) &&
    text(value.adapter) &&
    "value" in value &&
    optionalText(value.sourceCallId) &&
    optionalText(value.canonicalMessage));

function validItemFields(value: ObjectValue): boolean | "unknown" {
  switch (value.type) {
    case "context_compaction":
      return oneOf(value.status, ["inProgress", "completed", "failed", "cancelled", "unknown"]);
    case "agent_message":
      return (
        text(value.text) &&
        optionalText(value.interruption) &&
        (value.phase === undefined ||
          value.phase === "commentary" ||
          value.phase === "partial_answer" ||
          value.phase === "final_answer")
      );
    case "plan":
    case "reasoning":
      return text(value.text);
    case "error":
      return text(value.message);
    case "command_execution":
      return (
        text(value.command) &&
        text(value.aggregated_output) &&
        optionalText(value.stdout) &&
        optionalText(value.stderr) &&
        optionalText(value.call_id) &&
        optionalText(value.parent_call_id) &&
        optionalText(value.parent_cell_id) &&
        optionalText(value.runtime_tool_call_id) &&
        optionalText(value.execution_id) &&
        commandOutputMetadata(value.output_metadata) &&
        (value.exit_code === null ||
          (typeof value.exit_code === "number" && Number.isSafeInteger(value.exit_code))) &&
        oneOf(value.status, ["in_progress", "completed", "failed", "declined"])
      );
    case "code_mode_cell":
      return (
        identity(value.call_id) &&
        identity(value.cell_id) &&
        text(value.error) &&
        oneOf(value.status, ["in_progress", "yielded", "completed", "failed", "terminated", "cancelled", "unknown"])
      );
    case "code_mode_tool_call":
      return (
        identity(value.call_id) &&
        (value.parent_call_id === null || identity(value.parent_call_id)) &&
        identity(value.parent_cell_id) &&
        identity(value.runtime_tool_call_id) &&
        identity(value.tool) &&
        oneOf(value.status, ["inProgress", "completed", "failed", "cancelled", "unknown"]) &&
        (value.success === null || typeof value.success === "boolean") &&
        (value.error === null || text(value.error)) &&
        (value.duration_ms === null || count(value.duration_ms)) &&
        (value.content_items === null ||
          (Array.isArray(value.content_items) &&
            value.content_items.every(
              (item) =>
                object(item) &&
                ((item.type === "inputText" && text(item.text)) ||
                  (item.type === "inputImage" && text(item.imageUrl))),
            )))
      );
    case "file_change":
      return (
        oneOf(value.status, ["in_progress", "completed", "failed", "declined"]) &&
        (value.effects === undefined ||
          (object(value.effects) &&
            typeof value.effects.exact === "boolean" &&
            Array.isArray(value.effects.changes) &&
            value.effects.changes.every(
              (change) =>
                object(change) &&
                identity(change.path) &&
                (change.before === null || text(change.before)) &&
                (change.after === null || text(change.after)),
            ))) &&
        Array.isArray(value.changes) &&
        value.changes.every(
          (change) =>
            object(change) && text(change.path) && oneOf(change.kind, ["add", "delete", "update"]),
        )
      );
    case "mcp_tool_call":
      return (
        text(value.server) &&
        text(value.tool) &&
        oneOf(value.status, ["in_progress", "completed", "failed"]) &&
        (value.error === null || error(value.error)) &&
        (value.result === null || (object(value.result) && Array.isArray(value.result.content)))
      );
    case "collab_tool_call":
      return (
        identity(value.sender_thread_id) &&
        Array.isArray(value.receiver_thread_ids) &&
        value.receiver_thread_ids.every(identity) &&
        object(value.agents_states) &&
        (value.prompt === null || text(value.prompt)) &&
        Object.values(value.agents_states).every(
          (state) =>
            object(state) &&
            oneOf(state.status, [
              "pending_init",
              "running",
              "interrupted",
              "completed",
              "errored",
              "shutdown",
              "not_found",
            ]) &&
            nullableText(state.message) &&
            (state.stop_cause === undefined || state.stop_cause === "subagent_context_budget") &&
            surfaced(state.surfaced_result) &&
            optionalText(state.last_agent_message),
        ) &&
        oneOf(value.tool, ["spawn_agent", "send_input", "resume_agent", "wait", "close_agent"]) &&
        oneOf(value.status, ["in_progress", "completed", "failed"])
      );
    case "web_search":
      return (
        text(value.query) &&
        optionalText(value.call_id) &&
        optionalText(value.status) &&
        optionalText(value.error)
      );
    case "todo_list":
      return (
        Array.isArray(value.items) &&
        value.items.every(
          (item) => object(item) && text(item.text) && typeof item.completed === "boolean",
        )
      );
    default:
      return "unknown";
  }
}

function validWebSearchAction(action: ObjectValue): boolean | "unknown" {
  switch (action.type) {
    case "search":
      return (
        optionalText(action.query) &&
        (action.queries === undefined || (Array.isArray(action.queries) && action.queries.every(text)))
      );
    case "open_page":
      return optionalText(action.url);
    case "find_in_page":
      return optionalText(action.url) && optionalText(action.pattern);
    case "other":
      return true;
    default:
      return "unknown";
  }
}

export function isTerminalEvent<T extends { type: string }>(
  event: T,
): event is T & { type: "turn.completed" | "turn.failed" } {
  return event.type === "turn.completed" || event.type === "turn.failed";
}

/** Validate known critical envelopes, without rejecting future event names. */
export function validateThreadEvent(value: unknown): ThreadEvent {
  if (envelope(value)) {
    let valid = true;
    switch (value.type) {
      case "thread.started":
        valid = identity(value.thread_id);
        break;
      case "turn.started":
        break;
      case "turn.completed":
        valid = "usage" in value && usage(value.usage) && surfaced(value.surfaced_result);
        break;
      case "turn.failed":
        valid =
          error(value.error) &&
          (value.usage === undefined || usage(value.usage)) &&
          (value.disposition === undefined ||
            oneOf(value.disposition, ["failed", "interrupted", "transport_lost"]));
        break;
      case "error":
        valid = error(value);
        break;
      case "item.started":
      case "item.updated":
      case "item.completed": {
        const item = value.item;
        if (envelope(item) && identity(item.id)) {
          const verdict = validItemFields(item);
          if (verdict === "unknown") {
            return {
              ...value,
              type: value.type,
              item: { id: item.id, type: "unknown", raw: { ...item, id: item.id, type: item.type } },
            };
          }
          valid = verdict;
          // DynamicToolCallStatus is imported from app-server v2 by exec and
          // uses camelCase on the wire. Keep the SDK's established spelling.
          if (valid && item.type === "code_mode_tool_call" && item.status === "inProgress") {
            return {
              ...value,
              type: value.type,
              item: { ...item, status: "in_progress" },
            } as ThreadEvent;
          }
          if (valid && item.type === "web_search") {
            const action = item.action;
            if (!envelope(action)) {
              valid = false;
              break;
            }
            const actionVerdict = validWebSearchAction(action);
            // A new nested action must not escape as one of the known action variants.
            if (actionVerdict === "unknown") {
              return {
                ...value,
                type: value.type,
                item: {
                  ...item,
                  action: { type: "unknown", raw: { ...action, type: action.type } },
                },
              } as ThreadEvent;
            }
            valid = actionVerdict;
          }
        } else {
          valid = false;
        }
        break;
      }
      case "item.progress":
        if (!identity(value.item_id) || !identity(value.call_id) || !identity(value.kind)) {
          valid = false;
          break;
        }
        switch (value.kind) {
          case "command_output":
            valid &&=
              text(value.delta) &&
              (value.stream === null || oneOf(value.stream, ["stdout", "stderr"])) &&
              (value.decoding_lossy === null || typeof value.decoding_lossy === "boolean") &&
              typeof value.truncated === "boolean";
            break;
          case "agent_message":
            valid &&= text(value.delta) && typeof value.truncated === "boolean";
            break;
          case "mcp":
            valid &&=
              text(value.message) &&
              nullableNumber(value.progress) &&
              nullableNumber(value.total) &&
              typeof value.truncated === "boolean";
            break;
          default:
            return { type: "item.progress", kind: "unknown", item_id: value.item_id,
              call_id: value.call_id, raw: { ...value, kind: value.kind } };
        }
        break;
      default:
        return { type: "unknown", raw: { ...value, type: value.type } };
    }
    if (isTerminalEvent(value)) {
      const timing = value.timing;
      if (timing !== undefined && timing !== null) {
        valid &&= object(timing);
        if (object(timing) && timing.finalAnswer !== undefined) {
          const answer = timing.finalAnswer;
          valid &&=
            object(answer) &&
            (answer.message === null ||
              (object(answer.message) &&
                identity(answer.message.itemId) &&
                text(answer.message.text) &&
                identity(answer.message.completionAttemptId) &&
                oneOf(answer.message.origin, ["assistant_final", "legacy_unphased", "plan"])));
        }
      }
    }
    if (valid) return value as ThreadEvent;
  }
  throw new Error("Invalid turn stream: malformed known event envelope");
}

/** Match the equivalent UUID spellings accepted by the CLI, or an opaque name. */
export function canonicalThreadId(value: string): string | null {
  if (value.length === 32 && /^[0-9a-f]{32}$/i.test(value)) return value.toLowerCase();
  let hyphenated = value;
  if (value.length === 38 && value.startsWith("{") && value.endsWith("}")) {
    hyphenated = value.slice(1, -1);
  } else if (value.length === 45 && value.slice(0, 9).toLowerCase() === "urn:uuid:") {
    hyphenated = value.slice(9);
  }
  if (
    hyphenated.length !== 36 ||
    !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(hyphenated)
  )
    return null;
  return hyphenated.replaceAll("-", "").toLowerCase();
}
