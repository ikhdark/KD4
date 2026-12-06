// This script stands in for the first argument to the disposable Node child:
// CodexExec spawns process.execPath with "exec" as its first argument.
const { readFileSync, writeFileSync } = require("node:fs");

const scenario = process.env.KD4_SDK_SCENARIO;
const args = process.argv.slice(2);
const thread = "fcabcdb9-6dc4-4fc8-beba-f78ef723b033";
const emit = (event) => process.stdout.write(JSON.stringify(event) + "\n");
const started = () => {
  emit({ type: "thread.started", thread_id: thread, fixturePid: process.pid });
  emit({ type: "turn.started" });
};
const completed = (fields = {}) => emit({ type: "turn.completed", usage: null, ...fields });
const plan = (type, id, text) => emit({ type, item: { type: "plan", id, text } });

if (scenario === "wait") {
  started();
  setInterval(() => {}, 1000);
} else if (scenario === "backpressure") {
  started();
  for (let index = 0; index < 1300; index += 1) process.stdout.write('{"type":"x"}\n');
  setTimeout(() => {
    for (let index = 0; index < 750; index += 1) process.stdout.write('{"type":"x"}\n');
    completed();
    writeFileSync("producer-wrote", String(process.pid));
  }, 200);
} else {
  const prompt = readFileSync(0, "utf8");
  started();
  if (scenario === "args") {
    const schemaAt = args.indexOf("--output-schema");
    emit({
      type: "fixture.arguments",
      args,
      prompt,
      schema: schemaAt === -1 ? null : JSON.parse(readFileSync(args[schemaAt + 1], "utf8")),
      origin: process.env.CODEX_INTERNAL_ORIGINATOR_OVERRIDE,
      apiKey: process.env.CODEX_API_KEY,
      path: process.env.PATH?.split(";")[0],
      fullPath: process.env.PATH,
    });
    completed();
  } else if (scenario === "revised") {
    plan("item.completed", "first", "old plan");
    plan("item.completed", "second", "later plan");
    plan("item.updated", "first", "revised plan");
    plan("item.updated", "not-settled", "a provisional update");
    completed();
  } else if (scenario === "warning") {
    emit({ type: "error", code: "item_tracking_limit", message: "tracking degraded" });
    completed({
      timing: { finalAnswer: { message: null } },
      surfaced_result: { adapter: "test", value: { ok: true } },
    });
  } else if (scenario === "failed") {
    emit({ type: "error", code: "transport", message: "stream error" });
    emit({
      type: "item.progress",
      item_id: "unfinished",
      call_id: "a",
      kind: "agent_message",
      delta: "preview",
      truncated: false,
    });
    emit({
      type: "turn.failed",
      disposition: "transport_lost",
      error: { message: "terminal error" },
      usage: null,
      timing: null,
    });
    process.stderr.write("final stderr");
    process.exitCode = 1;
  } else {
    completed();
  }
}
