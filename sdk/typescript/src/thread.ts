import {
  CommandOutputProgress,
  ItemProgressEvent,
  ThreadEvent,
  ThreadError,
  TurnCompletedEvent,
  TurnFailedEvent,
  Usage,
} from "./events";
import { CodexExec, throwIfAborted } from "./exec";
import { ThreadItem } from "./items";
import { ThreadOptions } from "./threadOptions";
import { TurnOptions } from "./turnOptions";
import { createOutputSchemaFile } from "./outputSchemaFile";
import { canonicalThreadId, validateThreadEvent } from "./eventValidation";

/** Completed turn. */
export type Turn = {
  items: ThreadItem[];
  finalResponse: string;
  usage: Usage | null;
  /** Owner timing; absence, unavailable (null), and measured zero remain distinct. */
  timing?: TurnCompletedEvent["timing"];
  /** Authoritative typed result when a tool directly completes the turn. */
  surfacedResult?: TurnCompletedEvent["surfaced_result"];
  finalAnswer?: NonNullable<TurnCompletedEvent["timing"]>["finalAnswer"];
  /** Nonfatal diagnostics sent as top-level errors by older exec producers. */
  warnings?: ThreadError[];
};

/** Alias for `Turn` to describe the result of `run()`. */
export type RunResult = Turn;

/** Non-authoritative command output received before a command's completed snapshot. */
export type PartialCommandEvidence = {
  item_id: string;
  call_id: string;
} & CommandOutputProgress;

/** Non-authoritative observations for unfinished items in a failed turn. */
export type PartialTurnEvidence = {
  /** Latest provisional text, separate from any answer accepted by the owner. */
  response: string;
  /** Agent and MCP progress, in stream order, separate from item snapshots and command progress. */
  progress: Extract<ItemProgressEvent, { kind: "agent_message" | "mcp" }>[];
  /** Producer/SDK truncation or dropped progress records; snapshots are unaffected. */
  progressTruncated: boolean;
};

/** Failed or incomplete turn, including observations collected before failure. */
export class TurnRunError extends Error {
  readonly name = "TurnRunError";
  constructor(
    message: string,
    public readonly threadId: string | null,
    public readonly items: ThreadItem[],
    public readonly finalResponse: string,
    public readonly terminal: TurnFailedEvent | TurnCompletedEvent | undefined,
    public readonly streamError: ThreadError | undefined,
    options?: ErrorOptions,
    public readonly commandProgress: PartialCommandEvidence[] = [],
    public readonly commandProgressTruncated = false,
    public readonly partial: PartialTurnEvidence = {
      response: "",
      progress: [],
      progressTruncated: false,
    },
  ) {
    super(message, options);
  }

  get usage() {
    return this.terminal?.usage;
  }
  get timing() {
    return this.terminal?.timing;
  }
  get disposition() {
    return this.terminal?.type === "turn.failed" ? this.terminal.disposition : undefined;
  }
}

/** The result of the `runStreamed` method. */
export type StreamedTurn = {
  events: AsyncGenerator<ThreadEvent>;
};

/** Alias for `StreamedTurn` to describe the result of `runStreamed()`. */
export type RunStreamedResult = StreamedTurn;

/** An input to send to the agent. */
export type UserInput =
  | {
      type: "text";
      text: string;
    }
  | {
      type: "local_image";
      path: string;
    };

export type Input = string | UserInput[];

/** Represent a thread of conversation with the agent. One thread can have multiple consecutive turns. */
export class Thread {
  private _exec: CodexExec;
  private _id: string | null;
  private _threadOptions: ThreadOptions;
  private _running = false;

  /** Returns the ID of the thread. Populated after the first turn starts. */
  public get id(): string | null {
    return this._id;
  }

  private constructor(
    exec: CodexExec,
    threadOptions: ThreadOptions,
    id: string | null = null,
  ) {
    this._exec = exec;
    this._id = id;
    this._threadOptions = {
      ...threadOptions,
      additionalDirectories: threadOptions.additionalDirectories?.slice(),
    };
  }

  /** @internal */
  static create(
    exec: CodexExec,
    threadOptions: ThreadOptions,
    id: string | null = null,
  ): Thread {
    return new Thread(exec, threadOptions, id);
  }

  /** Provides the input to the agent and streams events as they are produced during the turn. */
  async runStreamed(input: Input, turnOptions: TurnOptions = {}): Promise<StreamedTurn> {
    return { events: this.runStreamedInternal(normalizeInput(input), { ...turnOptions }) };
  }

  private async *runStreamedInternal(
    { prompt, images }: ReturnType<typeof normalizeInput>,
    turnOptions: TurnOptions,
  ): AsyncGenerator<ThreadEvent> {
    if (this._running) {
      throw new Error(
        "A turn is already running on this Thread; finish or close its stream before starting another.",
      );
    }
    throwIfAborted(turnOptions.signal);
    this._running = true;
    try {
      const { schemaPath, cleanup } = await createOutputSchemaFile(turnOptions.outputSchema);
      try {
        throwIfAborted(turnOptions.signal);
        const options = this._threadOptions;
        const generator = this._exec.run({
          input: prompt,
          threadId: this._id,
          images,
          model: options?.model,
          permissions: options?.permissions,
          workingDirectory: options?.workingDirectory,
          skipGitRepoCheck: options?.skipGitRepoCheck,
          outputSchemaFile: schemaPath,
          allowNoProse: turnOptions.allowNoProse,
          modelReasoningEffort: options?.modelReasoningEffort,
          signal: turnOptions.signal,
          approvalPolicy: options?.approvalPolicy,
          additionalDirectories: options?.additionalDirectories,
        });
        let terminalSeen = false;
        let threadStarted = false;
        let turnStarted = false;
        let establishedId = this._id === null ? null : canonicalThreadId(this._id);
        for await (const item of generator) {
          let parsed: ThreadEvent;
          try {
            parsed = validateThreadEvent(JSON.parse(item));
          } catch (error) {
            throw new Error(`Failed to parse item: ${item}`, { cause: error });
          }
          if (
            terminalSeen &&
            (parsed.type === "thread.started" ||
              parsed.type === "turn.started" ||
              parsed.type === "item.started" ||
              parsed.type === "item.updated" ||
              parsed.type === "item.completed" ||
              parsed.type === "item.progress" ||
              parsed.type === "turn.completed" ||
              parsed.type === "turn.failed")
          ) {
            throw new Error(
              parsed.type === "turn.completed" || parsed.type === "turn.failed"
                ? "Invalid turn stream: multiple terminal events received"
                : "Invalid turn stream: lifecycle mutation after terminal",
            );
          }
          if (parsed.type === "thread.started") {
            if (threadStarted || turnStarted) {
              throw new Error("Invalid turn stream: repeated or late thread.started");
            }
            threadStarted = true;
            const identity = canonicalThreadId(parsed.thread_id) ?? parsed.thread_id;
            if (establishedId !== null && establishedId !== identity) {
              throw new Error("Invalid turn stream: thread identity changed");
            }
            establishedId = identity;
            this._id = parsed.thread_id;
          }
          if (parsed.type === "turn.started") {
            if (turnStarted) throw new Error("Invalid turn stream: repeated turn.started");
            turnStarted = true;
          }
          // A failed bootstrap may have no start events, but it must never be
          // treated as a successful turn with no resumable thread identity.
          if (parsed.type === "turn.completed" && (!threadStarted || !turnStarted)) {
            throw new Error("Invalid turn stream: thread.started and turn.started required before completion");
          }
          terminalSeen ||= parsed.type === "turn.completed" || parsed.type === "turn.failed";
          throwIfAborted(turnOptions.signal);
          yield parsed;
        }
        if (!terminalSeen) {
          throw new Error(
            "Incomplete turn stream: turn.completed or turn.failed event not received",
          );
        }
      } finally {
        await cleanup();
      }
      throwIfAborted(turnOptions.signal);
    } finally {
      this._running = false;
    }
  }

  /** Provides the input to the agent and returns the completed turn. */
  async run(input: Input, turnOptions: TurnOptions = {}): Promise<Turn> {
    const submittedInput = normalizeInput(input);
    const { signal, ...submittedOptions } = turnOptions;
    const controller = new AbortController();
    const abort = () => controller.abort(signal?.reason);
    if (signal?.aborted) abort();
    else signal?.addEventListener("abort", abort, { once: true });
    const generator = this.runStreamedInternal(submittedInput, {
      ...submittedOptions,
      signal: controller.signal,
    });
    const completedItems = new Map<string, { item: ThreadItem; order: number }>();
    const warnings: ThreadError[] = [];
    const partialItems = new Map<string, { item: ThreadItem; order: number }>();
    const commandProgress = new ProgressTail<PartialCommandEvidence>();
    const otherProgress = new ProgressTail<
      PartialTurnEvidence["progress"][number] & { order: number }
    >();
    let order = 0;
    let partialResponseItemId: string | undefined;
    let partialPlan = "";
    let agentMessageSeen = false;
    let terminal: TurnFailedEvent | TurnCompletedEvent | undefined;
    let streamError: ThreadError | undefined;
    let cause: unknown;
    let failureTimer: ReturnType<typeof setTimeout> | undefined;
    let trailingEvents = 0;
    const boundFailureDrain = () => {
      // The CLI emits error before its terminal accounting, then exits nonzero.
      // Give that evidence a bounded drain, not an unbounded new model phase.
      failureTimer ??= setTimeout(() => controller.abort(), 1_000);
    };
    try {
      for await (const event of generator) {
        const isTerminal = event.type === "turn.completed" || event.type === "turn.failed";
        // At the bound, retain a terminal that has already been decoded;
        // do not read past a nonterminal trailer to look for one.
        if (failureTimer && ++trailingEvents > 128 && !isTerminal) {
          controller.abort();
          break;
        }
        if (event.type === "turn.started") {
          // Bootstrap items belong to no active turn. Raw streams still expose them.
          completedItems.clear();
          partialItems.clear();
          commandProgress.clear();
          otherProgress.clear();
          order = 0;
          partialResponseItemId = undefined;
          partialPlan = "";
          agentMessageSeen = false;
        }
        order += 1;
        let snapshotOrder = order;
        if (
          event.type === "item.started" ||
          event.type === "item.updated" ||
          event.type === "item.completed"
        ) {
          const previous = completedItems.get(event.item.id);
          // Neither a late start nor a provisional update can reopen a settled item.
          if (
            previous &&
            (event.type === "item.started" || (event.type === "item.updated" && isOpenSnapshot(event.item)))
          ) {
            continue;
          }
          // An unchanged replay must not displace a newer answer on success or failure.
          if (previous && isSameResponseSnapshot(previous.item, event.item)) {
            snapshotOrder = previous.order;
          } else if (event.item.type === "agent_message") {
            partialResponseItemId = event.item.id;
          }
          partialItems.set(event.item.id, { item: event.item, order });
        }
        if (event.type === "item.progress") {
          const { type, kind, item_id, call_id } = event;
          switch (kind) {
            case "agent_message": {
              const delta = event.delta.slice(-PROGRESS_TEXT_LIMIT);
              otherProgress.push({
                type,
                kind,
                item_id,
                call_id,
                delta,
                order,
                truncated: event.truncated || delta.length < event.delta.length,
              });
              partialResponseItemId = item_id;
              break;
            }
            case "mcp": {
              const message = event.message.slice(-PROGRESS_TEXT_LIMIT);
              otherProgress.push({
                type,
                kind,
                item_id,
                call_id,
                message,
                order,
                progress: event.progress,
                total: event.total,
                truncated: event.truncated || message.length < event.message.length,
              });
              break;
            }
            case "command_output": {
              const delta = event.delta.slice(-PROGRESS_TEXT_LIMIT);
              // Keep command output in its own tail so agent/MCP chatter cannot evict it.
              const record = {
                type,
                kind,
                item_id,
                call_id,
                delta,
                stream: event.stream,
                decoding_lossy: event.decoding_lossy,
                truncated: event.truncated || delta.length < event.delta.length,
              };
              commandProgress.push(record);
              break;
            }
          }
        }
        if (
          event.type === "item.completed" ||
          (event.type === "item.updated" && completedItems.has(event.item.id))
        ) {
          completedItems.set(event.item.id, { item: event.item, order: snapshotOrder });
          if (event.item.type === "command_execution") commandProgress.complete(event.item.id);
          else if (event.item.type === "agent_message" || event.item.type === "mcp_tool_call") {
            otherProgress.complete(event.item.id);
          }
          if (finalResponseRank(event.item) >= 2) {
            agentMessageSeen = true;
          } else if (event.item.type === "plan" && !agentMessageSeen && snapshotOrder === order) {
            partialResponseItemId = undefined;
            partialPlan = event.item.text;
          }
        } else if (event.type === "turn.completed") {
          terminal = event;
        } else if (event.type === "turn.failed") {
          terminal = event;
          boundFailureDrain();
        } else if (event.type === "error") {
          const { type: _type, ...error } = event;
          if (error.code === "item_tracking_limit") {
            // Older exec exposed this nonfatal tracking diagnostic as an error
            // while continuing toward a normal terminal event.
            warnings.push(error);
          } else {
            streamError ??= error;
            boundFailureDrain();
          }
        }
      }
    } catch (error) {
      cause = error;
    } finally {
      clearTimeout(failureTimer);
      signal?.removeEventListener("abort", abort);
    }
    const completed = terminal?.type === "turn.completed" ? terminal : undefined;
    const surfacedResult = completed?.surfaced_result;
    const finalAnswer = completed?.timing?.finalAnswer;
    const finalResponse = surfacedResult
      ? (surfacedResult.canonicalMessage ?? "")
      : finalAnswer !== undefined
        ? (finalAnswer.message?.text ?? "")
        : fallbackFinalResponse(completedItems.values());
    if (streamError || terminal?.type !== "turn.completed" || cause !== undefined) {
      const message =
        terminal?.type === "turn.failed"
          ? terminal.error.message
          : (streamError?.message ??
            (cause &&
            typeof cause === "object" &&
            "message" in cause &&
            typeof cause.message === "string"
              ? cause.message
              : cause !== undefined
                ? String(cause)
                : "Incomplete turn stream: turn.completed event not received"));
      // Use only deltas after the most recent snapshot of the provisional item.
      // Never write incomplete text back into a canonical snapshot.
      let partialResponse = partialPlan;
      if (partialResponseItemId !== undefined) {
        const candidate = partialItems.get(partialResponseItemId);
        const preview = otherProgress.records
          .flatMap((record) =>
            record.kind === "agent_message" &&
            record.item_id === partialResponseItemId &&
            record.order > (candidate?.order ?? 0)
              ? [record.delta]
              : [],
          )
          .join("");
        partialResponse = (candidate?.item.type === "agent_message" ? candidate.item.text : "") + preview;
      }
      throw new TurnRunError(
        message,
        this._id,
        [...partialItems.values()].map(({ item }) => item),
        terminal?.type === "turn.completed" &&
          (terminal.surfaced_result !== undefined || terminal.timing?.finalAnswer !== undefined)
          ? finalResponse
          : partialResponse || finalResponse,
        terminal,
        streamError,
        { cause },
        commandProgress.records,
        commandProgress.truncated,
        {
          response: partialResponse,
          progress: otherProgress.records.map(({ order: _order, ...record }) => record),
          progressTruncated: otherProgress.truncated,
        },
      );
    }
    return {
      items: [...completedItems.values()].map(({ item }) => item),
      finalResponse,
      usage: terminal.usage,
      ...("timing" in terminal ? { timing: terminal.timing } : {}),
      ...(finalAnswer !== undefined ? { finalAnswer } : {}),
      ...(surfacedResult ? { surfacedResult } : {}),
      ...(warnings.length > 0 ? { warnings } : {}),
    };
  }
}

function isOpenSnapshot(item: ThreadItem): boolean {
  // A provisional update must not reopen a settled item, even when the
  // producer could not track the item across recovery.
  return (
    ("status" in item && (item.status === "in_progress" || item.status === "inProgress")) ||
    (item.type === "code_mode_cell" && item.status === "yielded")
  );
}

function isSameResponseSnapshot(previous: ThreadItem, current: ThreadItem): boolean {
  if (previous.type === "agent_message" && current.type === "agent_message") {
    return (
      previous.text === current.text &&
      previous.phase === current.phase &&
      previous.interruption === current.interruption
    );
  }
  return previous.type === "plan" && current.type === "plan" && previous.text === current.text;
}

// Mirror native exec's legacy final-message ranking when there is no receipt.
function finalResponseRank(item: ThreadItem): number {
  if (item.type === "agent_message" && item.interruption === undefined) {
    if (item.phase === "final_answer") return 3;
    if (item.phase === undefined) return 2;
  }
  return item.type === "plan" && item.text.length > 0 ? 1 : 0;
}

function fallbackFinalResponse(snapshots: Iterable<{ item: ThreadItem; order: number }>): string {
  let selectedRank = 0;
  let selectedOrder = 0;
  let response = "";
  for (const { item, order } of snapshots) {
    if (item.type !== "agent_message" && item.type !== "plan") continue;
    const rank = finalResponseRank(item);
    if (rank === 0 || rank < selectedRank || (rank === selectedRank && order < selectedOrder)) {
      continue;
    }
    selectedRank = rank;
    selectedOrder = order;
    response = item.text;
  }
  return response;
}

// Each failure-evidence tail retains at most 128 records and 4,096 UTF-16
// code units of preview text per record, excluding the original identifiers.
const PROGRESS_RECORD_LIMIT = 128;
const PROGRESS_TEXT_LIMIT = 4096;

class ProgressTail<T extends { item_id: string; truncated: boolean }> {
  readonly records: T[] = [];
  truncated = false;

  push(record: T): void {
    if (this.records.length >= PROGRESS_RECORD_LIMIT) {
      this.records.shift();
      this.truncated = true;
    }
    this.records.push(record);
    this.truncated ||= record.truncated;
  }

  clear(): void {
    this.records.length = 0;
    this.truncated = false;
  }

  complete(itemId: string): void {
    for (let i = this.records.length - 1; i >= 0; i -= 1) {
      if (this.records[i]?.item_id === itemId) this.records.splice(i, 1);
    }
  }
}

function normalizeInput(input: Input): { prompt: string; images: string[] } {
  if (typeof input === "string") {
    return { prompt: input, images: [] };
  }
  const promptParts: string[] = [];
  const images: string[] = [];
  for (const item of input) {
    if (item.type === "text") {
      promptParts.push(item.text);
    } else if (item.type === "local_image") {
      images.push(item.path);
    }
  }
  return { prompt: promptParts.join("\n\n"), images };
}
