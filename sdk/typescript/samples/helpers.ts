import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";

import type { RunResult } from "@openai/codex-sdk";

export const repositoryStatusPrompt = [
  "Summarize this repository's staged, unstaged, and untracked changes.",
  "Run only `git --no-optional-locks status --short --branch --untracked-files=normal` once.",
  "Do not inspect other files or make edits.",
  "Return one JSON object matching the output schema.",
].join(" ");

export function codexPathOverride(): string | undefined {
  const override = process.env.CODEX_EXECUTABLE;
  if (override !== undefined) return override || undefined;
  const local = fileURLToPath(new URL("../../../codex-rs/target/debug/codex.exe", import.meta.url));
  return statSync(local, { throwIfNoEntry: false })?.isFile() ? local : undefined;
}

export function structuredResult(turn: RunResult): unknown {
  if (turn.surfacedResult !== undefined) return turn.surfacedResult.value;
  const result: unknown = JSON.parse(turn.finalResponse);
  return result;
}
