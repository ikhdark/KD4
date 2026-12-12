import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";

import type { RunResult } from "@openai/codex-sdk";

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
