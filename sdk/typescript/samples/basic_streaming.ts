#!/usr/bin/env -S NODE_NO_WARNINGS=1 pnpm ts-node-esm --files

import { createInterface } from "node:readline/promises";
import { stdin as input, stdout as output } from "node:process";

import { Codex } from "@openai/codex-sdk";
import type { ThreadEvent, ThreadItem } from "@openai/codex-sdk";
import { codexPathOverride } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();
const rl = createInterface({ input, output });

// Keep provisional display separate from the answer accepted at turn completion.
let liveItemId: string | undefined;
const finishLiveText = (): void => {
  if (liveItemId !== undefined) process.stderr.write("\n");
  liveItemId = undefined;
};

const handleItemCompleted = (item: ThreadItem): void => {
  switch (item.type) {
    case "agent_message":
      if (item.interruption !== undefined) {
        console.error(`Assistant (interrupted prefix): ${item.text}`);
        if (item.interruption) console.error(item.interruption);
      } else if (item.phase === "commentary" || item.phase === "partial_answer") {
        const label = item.phase === "commentary" ? "commentary" : "provisional";
        console.error(`Assistant (${label}): ${item.text}`);
      }
      break;
    case "error":
      console.error(item.message);
      break;
    case "reasoning":
      console.log(`Reasoning: ${item.text}`);
      break;
    case "command_execution": {
      const exitText = item.exit_code !== null ? ` Exit code ${item.exit_code}.` : "";
      console.log(`Command ${item.command} ${item.status}.${exitText}`);
      break;
    }
    case "file_change": {
      for (const change of item.changes) {
        console.log(`File ${change.kind} ${change.path}`);
      }
      break;
    }
  }
};

const handleItemUpdated = (item: ThreadItem): void => {
  switch (item.type) {
    case "todo_list": {
      console.log(`Todo:`);
      for (const todo of item.items) {
        console.log(`\t ${todo.completed ? "x" : " "} ${todo.text}`);
      }
      break;
    }
  }
};

const createEventHandler = (): ((event: ThreadEvent) => void) => {
  const settledResponses = new Map<string, Extract<ThreadItem, { type: "agent_message" | "plan" }>>();
  const rememberResponse = (item: ThreadItem): void => {
    const previous = settledResponses.get(item.id);
    if (previous?.type === "plan" && item.type === "plan" && previous.text === item.text) return;
    if (item.type !== "agent_message" && item.type !== "plan") return;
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

  return (event) => {
    if (event.type !== "item.progress" || event.kind !== "agent_message") finishLiveText();
    switch (event.type) {
      case "item.progress":
        if (event.kind === "agent_message") {
          if (liveItemId !== event.item_id) {
            finishLiveText();
            process.stderr.write("Assistant (provisional): ");
            liveItemId = event.item_id;
          }
          process.stderr.write(event.delta);
          if (event.truncated) process.stderr.write(" [preview truncated]");
        }
        break;
      case "item.completed": {
        const { item } = event;
        rememberResponse(item);
        handleItemCompleted(item);
        break;
      }
      case "item.updated":
        if (settledResponses.has(event.item.id)) rememberResponse(event.item);
        handleItemUpdated(event.item);
        break;
      case "item.started":
        handleItemUpdated(event.item);
        break;
      case "turn.completed": {
        const result = event.surfaced_result;
        const finalAnswer = event.timing?.finalAnswer;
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
        const usage = event.usage;
        if (usage === null) {
          console.log("Token usage unavailable.");
        } else {
          const reasoning =
            usage.reasoning_output_tokens === undefined
              ? ""
              : `, ${usage.reasoning_output_tokens} reasoning output tokens`;
          console.log(
            `Used ${usage.input_tokens} input tokens, ${usage.cached_input_tokens} cached input tokens, ${usage.output_tokens} output tokens${reasoning}.`,
          );
        }
        break;
      }
      case "error":
        if (event.code === "item_tracking_limit") console.error(event.message);
        break;
      case "turn.failed":
        console.error(`Turn failed: ${event.error.message}`);
        break;
    }
  };
};

const main = async (): Promise<void> => {
  try {
    while (true) {
      const inputText = await rl.question(">");
      const trimmed = inputText.trim();
      if (trimmed.length === 0) {
        continue;
      }
      const { events } = await thread.runStreamed(inputText);
      const handleEvent = createEventHandler();
      for await (const event of events) {
        handleEvent(event);
      }
    }
  } finally {
    finishLiveText();
    rl.close();
  }
};

main().catch((err) => {
  const message = err instanceof Error ? err.message : String(err);
  console.error(`Unexpected error: ${message}`);
  process.exit(1);
});
