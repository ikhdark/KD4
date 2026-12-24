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
  const debug = new URL("../../../codex-rs/target/debug/", import.meta.url);
  const local = fileURLToPath(new URL("codex.exe", debug));
  if (!statSync(local, { throwIfNoEntry: false })?.isFile()) return undefined;
  const host = new URL("codex-code-mode-host.exe", debug);
  return process.env.CODEX_CODE_MODE_HOST_PATH || statSync(host, { throwIfNoEntry: false })?.isFile()
    ? local
    : undefined;
}

export function structuredResult(turn: RunResult): unknown {
  if (turn.surfacedResult !== undefined) return turn.surfacedResult.value;
  const result: unknown = JSON.parse(turn.finalResponse);
  return result;
}
