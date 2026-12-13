// PowerShell from sdk/typescript with the SDK built:
// $env:CODEX_EXECUTABLE = 'C:\path\to\KD4\codex.exe'
// pnpm exec ts-node-esm --files samples/structured_output.ts

import { Codex } from "@openai/codex-sdk";

import { codexPathOverride, repositoryStatusPrompt, structuredResult } from "./helpers.ts";

const codex = new Codex({ codexPathOverride: codexPathOverride() });

const thread = codex.startThread();

const schema = {
  type: "object",
  properties: {
    summary: { type: "string" },
    status: { type: "string", enum: ["ok", "action_required"] },
  },
  required: ["summary", "status"],
  additionalProperties: false,
} as const;

const turn = await thread.run(repositoryStatusPrompt, { outputSchema: schema });
const result = structuredResult(turn);
if (
  typeof result !== "object" ||
  result === null ||
  Array.isArray(result) ||
  !("summary" in result) ||
  typeof result.summary !== "string" ||
  !("status" in result) ||
  !schema.properties.status.enum.some((status) => status === result.status) ||
  Object.keys(result).some((key) => !Object.hasOwn(schema.properties, key))
) {
  throw new Error("Structured result does not match the repository status schema.");
}
console.log(JSON.stringify(result));
