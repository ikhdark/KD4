// PowerShell from sdk/typescript with the SDK built:
// $env:CODEX_EXECUTABLE = 'C:\path\to\KD4\codex.exe'
// pnpm exec ts-node-esm --files samples/basic_streaming.ts

import { createInterface } from "node:readline";
import { stdin as input, stdout as output } from "node:process";

import { Codex } from "@openai/codex-sdk";
import type { ThreadItem, TurnCompletedEvent, TurnFailedEvent, Usage } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();

const handleItemCompleted = (item: ThreadItem): void => {
  switch (item.type) {
    case "error":
      console.error(item.message);
      break;
    case "command_execution": {
      const exitText = item.exit_code !== null ? ` Exit code ${item.exit_code}.` : "";
      console.error(`Command ${item.command} ${item.status}.${exitText}`);
      break;
    }
    case "file_change": {
      const { effects } = item;
      const evidence =
        effects === undefined
          ? "committed effects unavailable"
          : `${effects.changes.length} recorded effect(s)${effects.exact ? "" : " (incomplete)"}`;
      console.error(`File change ${item.status}: ${evidence}.`);
      break;
    }
  }
};

const reportUsage = (usage: Usage | null | undefined): void => {
  if (usage == null) {
    console.error("Cumulative thread token usage unavailable.");
    return;
  }
  const { coverage } = usage;
  const complete =
    coverage !== undefined &&
    coverage.receipts > 0 &&
    coverage.reported_receipts === coverage.receipts &&
    coverage.invalid_receipts === 0 &&
    !coverage.saturated &&
    coverage.input_tokens === coverage.receipts &&
    coverage.cached_input_tokens === coverage.receipts &&
    coverage.output_tokens === coverage.receipts &&
    coverage.reasoning_output_tokens === coverage.receipts &&
    usage.reasoning_output_tokens !== undefined;
  const label = complete
    ? "Cumulative thread token usage"
    : "Cumulative thread token usage (known subtotals; incomplete or unknown coverage)";
  const reasoning =
    usage.reasoning_output_tokens === undefined
      ? "reasoning output tokens unavailable"
      : `${usage.reasoning_output_tokens} reasoning output tokens`;
  console.error(
    `${label}: ${usage.input_tokens} input tokens, ${usage.cached_input_tokens} cached input tokens, ${usage.output_tokens} output tokens, ${reasoning}.`,
  );
};

const runTurn = async (inputText: string): Promise<void> => {
  const { events } = await thread.runStreamed(inputText);
  const settledResponses = new Map<string, Extract<ThreadItem, { type: "agent_message" | "plan" }>>();
  const rememberResponse = (item: ThreadItem): void => {
    if (item.type !== "agent_message" && item.type !== "plan") return;
    const previous = settledResponses.get(item.id);
    // A replay must not become more recent than another settled response.
    if (previous?.type === "plan" && item.type === "plan" && previous.text === item.text) return;
    if (
      previous?.type === "agent_message" &&
      item.type === "agent_message" &&
      previous.text === item.text &&
      previous.phase === item.phase &&
      previous.interruption === item.interruption
    ) {
      return;
    }
    settledResponses.delete(item.id);
    settledResponses.set(item.id, item);
  };
  const legacyResponse = (): string => {
    // Only use this for producers that provide no accepted answer receipt.
    let candidate = "";
    let bestRank = 0;
    for (const item of settledResponses.values()) {
      let rank = 0;
      if (item.type === "plan" && item.text.length > 0) rank = 1;
      if (item.type === "agent_message" && item.interruption === undefined) {
        if (item.phase === undefined) rank = 2;
        if (item.phase === "final_answer") rank = 3;
      }
      if (rank > 0 && rank >= bestRank) {
        candidate = item.text;
        bestRank = rank;
      }
    }
    return candidate;
  };

  let terminal: TurnCompletedEvent | TurnFailedEvent | undefined;
  let fatalError = false;
  try {
    for await (const event of events) {
      switch (event.type) {
        case "turn.started":
          settledResponses.clear();
          break;
        case "item.completed":
          rememberResponse(event.item);
          handleItemCompleted(event.item);
          break;
        case "item.updated":
          if (settledResponses.has(event.item.id)) rememberResponse(event.item);
          break;
        case "turn.completed":
          terminal = event;
          break;
        case "turn.failed":
          terminal = event;
          console.error(`Turn failed: ${event.error.message}`);
          break;
        case "error":
          console.error(event.message);
          if (event.code !== "item_tracking_limit") fatalError = true;
          break;
      }
    }
  } finally {
    // A terminal receipt remains accounting evidence even when the child later fails.
    reportUsage(terminal?.usage);
  }

  // The exec exit can fail after a successful terminal event has been read.
  if (fatalError || terminal?.type !== "turn.completed") {
    process.exitCode = 1;
    return;
  }
  const result = terminal.surfaced_result;
  const finalAnswer = terminal.timing?.finalAnswer;
  if (result !== undefined) {
    if (result.canonicalMessage) {
      console.log(`Assistant: ${result.canonicalMessage}`);
    } else {
      console.log(`Tool result (${result.adapter}): ${JSON.stringify(result.value)}`);
    }
  } else {
    const response = finalAnswer === undefined ? legacyResponse() : finalAnswer.message?.text;
    if (response) console.log(`Assistant: ${response}`);
  }
};

const main = async (): Promise<void> => {
  const interactive = Boolean(input.isTTY && output.isTTY);
  const rl = createInterface({ input, output, terminal: interactive, prompt: ">" });
  try {
    if (interactive) rl.prompt();
    // Line iteration drains already-buffered input and stops cleanly at EOF.
    for await (const inputText of rl) {
      if (inputText.trim().length > 0) await runTurn(inputText);
      if (interactive) rl.prompt();
    }
  } finally {
    rl.close();
  }
};

main().catch((err) => {
  const message = err instanceof Error ? err.message : String(err);
  console.error(`Unexpected error: ${message}`);
  process.exitCode = 1;
});
