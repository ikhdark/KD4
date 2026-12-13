// PowerShell from sdk/typescript with the SDK built:
// $env:CODEX_EXECUTABLE = 'C:\path\to\KD4\codex.exe'
// pnpm exec ts-node-esm --files samples/structured_output_zod.ts

import { Codex } from "@openai/codex-sdk";
import { codexPathOverride, repositoryStatusPrompt, structuredResult } from "./helpers.ts";
import z from "zod";
import zodToJsonSchema from "zod-to-json-schema";

const codex = new Codex({ codexPathOverride: codexPathOverride() });
const thread = codex.startThread();

const schema = z
  .object({
    summary: z.string(),
    status: z.enum(["ok", "action_required"]),
  })
  .strict();

const turn = await thread.run(repositoryStatusPrompt, {
  outputSchema: zodToJsonSchema(schema, { target: "openAi" }),
});
console.log(JSON.stringify(schema.parse(structuredResult(turn))));
