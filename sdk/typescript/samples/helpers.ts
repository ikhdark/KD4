import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";

export function codexPathOverride(): string | undefined {
  const override = process.env.CODEX_EXECUTABLE;
  if (override !== undefined) return override || undefined;
  const local = fileURLToPath(new URL("../../../codex-rs/target/debug/codex.exe", import.meta.url));
  return statSync(local, { throwIfNoEntry: false })?.isFile() ? local : undefined;
}
