// based on item types from codex-rs/exec/src/exec_events.rs

import type { ContentBlock as McpContentBlock } from "@modelcontextprotocol/sdk/types.js";
import type { SurfacedToolResult } from "./events";

/** The status of a command execution. */
export type CommandExecutionStatus = "in_progress" | "completed" | "failed" | "declined";

/** A command executed by the agent. */
export type CommandExecutionItem = {
  id: string;
  type: "command_execution";
  /** The command line executed by the agent. */
  command: string;
  /** Aggregated stdout and stderr captured while the command was running. */
  aggregated_output: string;
  /** Omitted when byte-identical to `aggregated_output` or unavailable. */
  stdout?: string;
  stderr?: string;
  output_metadata?: {
    /** Identity of the process owner, absent in legacy records. */
    incarnation?: string;
    process_exited: boolean;
    output_drained: boolean;
    aggregated_output_is_exact: boolean;
    streams_are_exact: boolean;
    decoding_lossy: boolean;
    display_reduced: boolean;
    search_no_match: boolean;
    /** An explicit post-launch executor denial, when reported. */
    sandbox_denied?: boolean;
    failure_cause: string | null;
    raw_output_artifact_id: string | null;
  };
  /** Set when the command exits; null while still running. */
  exit_code: number | null;
  /** Current status of the command execution. */
  status: CommandExecutionStatus;
  /** Core tool call and code-mode correlation identifiers, when available. */
  call_id?: string;
  parent_call_id?: string;
  parent_cell_id?: string;
  runtime_tool_call_id?: string;
  execution_id?: string;
};

/** A code-mode cell. Completion does not imply its child processes exited. */
export type CodeModeCellItem = {
  id: string;
  type: "code_mode_cell";
  call_id: string;
  cell_id: string;
  status: "in_progress" | "yielded" | "completed" | "failed" | "terminated" | "cancelled" | "unknown";
  error: string;
};

/** An owner-produced nested operation receipt, not a process-exit assertion. */
export type CodeModeToolCallItem = {
  id: string;
  type: "code_mode_tool_call";
  call_id: string;
  parent_call_id: string | null;
  parent_cell_id: string;
  runtime_tool_call_id: string;
  tool: string;
  status: "in_progress" | "completed" | "failed" | "cancelled" | "unknown";
  /** Executed payload and native result, or a canonical reference/explicit gap. */
  content_items:
    ({ type: "inputText"; text: string } | { type: "inputImage"; imageUrl: string })[] | null;
  success: boolean | null;
  error: string | null;
  duration_ms: number | null;
};

/** Indicates the type of the file change. */
export type PatchChangeKind = "add" | "delete" | "update";

/** A set of file changes by the agent. */
export type FileUpdateChange = {
  path: string;
  kind: PatchChangeKind;
};

/** The status of a file change. */
export type PatchApplyStatus = "in_progress" | "completed" | "failed" | "declined";

/** A committed executor-qualified endpoint, not an intended review change. */
export type FileChangeEffect = {
  /** Canonical file URI on the local host. */
  path: string;
  before: string | null;
  after: string | null;
};

export type FileChangeEffects = {
  changes: FileChangeEffect[];
  /** False means additional effects may be unknown, even when changes is empty. */
  exact: boolean;
};

/** A set of file changes by the agent, from application start through completion. */
export type FileChangeItem = {
  id: string;
  type: "file_change";
  /** Settled effects; absent on in-progress or legacy items. */
  effects?: FileChangeEffects;
  /** Individual file changes that comprise the patch. */
  changes: FileUpdateChange[];
  /** Whether the patch is running, succeeded, failed, or was declined. */
  status: PatchApplyStatus;
};

/** The status of an MCP tool call. */
export type McpToolCallStatus = "in_progress" | "completed" | "failed";

/**
 * Represents a call to an MCP tool. The item starts when the invocation is dispatched
 * and completes when the MCP server reports success or failure.
 */
export type McpToolCallItem = {
  id: string;
  type: "mcp_tool_call";
  /** Name of the MCP server handling the request. */
  server: string;
  /** The tool invoked on the MCP server. */
  tool: string;
  /** Arguments forwarded to the tool invocation. */
  arguments: unknown;
  /** Result payload returned by the MCP server for successful calls. */
  result: {
    content: McpContentBlock[];
    _meta?: unknown;
    structured_content: unknown | null;
  } | null;
  /** Error message reported for failed calls. */
  error: {
    message: string;
  } | null;
  /** Current status of the tool invocation. */
  status: McpToolCallStatus;
};

/** The status of a collaboration tool call. */
export type CollabToolCallStatus = "in_progress" | "completed" | "failed";

/** Supported collaboration tools. */
export type CollabTool = "spawn_agent" | "send_input" | "resume_agent" | "wait" | "close_agent";

/** The status of a collaboration agent. */
export type CollabAgentStatus =
  "pending_init" | "running" | "interrupted" | "completed" | "errored" | "shutdown" | "not_found";

/** Last known state of a collaboration agent. */
export type CollabAgentState = {
  /** Present when the agent was stopped instead of finishing on its own. */
  stop_cause?: "subagent_context_budget";
  status: CollabAgentStatus;
  message: string | null;
  surfaced_result?: SurfacedToolResult;
  last_agent_message?: string;
};

/** A call to a collaboration tool. */
export type CollabToolCallItem = {
  id: string;
  type: "collab_tool_call";
  tool: CollabTool;
  sender_thread_id: string;
  receiver_thread_ids: string[];
  prompt: string | null;
  agents_states: Record<string, CollabAgentState>;
  status: CollabToolCallStatus;
};

/** Response from the agent. Either natural-language text or JSON when structured output is requested. */
export type AgentMessageItem = {
  id: string;
  type: "agent_message";
  /** Either natural-language text or JSON when structured output is requested. */
  text: string;
  /** Absent on legacy producers. Commentary and partial answers are not terminal. */
  phase?: "commentary" | "partial_answer" | "final_answer";
  /** Present when the provider never finalized this streamed prefix; not a completed answer. */
  interruption?: string;
};

/** A legacy producer's plan text; not evidence that any plan step ran. */
export type PlanItem = {
  id: string;
  type: "plan";
  text: string;
};

/** Agent's reasoning summary. */
export type ReasoningItem = {
  id: string;
  type: "reasoning";
  text: string;
};

/** Context compaction. The enclosing event distinguishes start from completion. */
export type ContextCompactionItem = {
  id: string;
  type: "context_compaction";
  status: "inProgress" | "completed" | "failed" | "cancelled" | "unknown";
};

/** Action performed by a web search item. */
export type WebSearchAction =
  | { type: "search"; query?: string; queries?: string[] }
  | { type: "open_page"; url?: string }
  | { type: "find_in_page"; url?: string; pattern?: string }
  | { type: "other" }
  | { type: "unknown"; raw: Record<string, unknown> & { type: string } };

/** Captures a web search request. Completes when results are returned to the agent. */
export type WebSearchItem = {
  id: string;
  /** Extension call ID; id identifies the enclosing exec item. */
  call_id?: string;
  type: "web_search";
  query: string;
  action: WebSearchAction;
  /** Lifecycle status of the standalone search. */
  status?: string;
  error?: string;
};

/** Describes a non-fatal error surfaced as an item. */
export type ErrorItem = {
  id: string;
  type: "error";
  message: string;
};

/** An item in the agent's to-do list. */
export type TodoItem = {
  text: string;
  completed: boolean;
};

/**
 * Tracks the agent's running to-do list. Starts when the plan is issued, updates as steps change,
 * and completes when the turn ends.
 */
export type TodoListItem = {
  id: string;
  type: "todo_list";
  items: TodoItem[];
};

/** Additive item from a producer newer than the SDK. Its wire payload is preserved. */
export type UnknownThreadItem = {
  id: string;
  type: "unknown";
  raw: Record<string, unknown> & { id: string; type: string };
};

/** Canonical union of thread items and their type-specific payloads. */
export type ThreadItem =
  | AgentMessageItem
  | PlanItem
  | ReasoningItem
  | ContextCompactionItem
  | CommandExecutionItem
  | CodeModeCellItem
  | CodeModeToolCallItem
  | FileChangeItem
  | McpToolCallItem
  | CollabToolCallItem
  | WebSearchItem
  | TodoListItem
  | ErrorItem
  | UnknownThreadItem;
