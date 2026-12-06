import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { copyFile, link, mkdir, mkdtemp, rm, stat, writeFile } from "node:fs/promises";
import { spawnSync } from "node:child_process";
import os from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { Codex, TurnRunError } from "../dist/index.js";

let workingDirectory;
const initialDirectory = process.cwd();
const fixture = new URL("./exec-fixture.cjs", import.meta.url);
const sdk = new URL("../dist/index.js", import.meta.url);
const override = (scenario, env = {}) =>
  new Codex({
    codexPathOverride: process.execPath,
    env: { KD4_SDK_SCENARIO: scenario, ...env },
  });

before(async () => {
  workingDirectory = await mkdtemp(path.join(os.tmpdir(), "codex-sdk-exec-test-"));
  await copyFile(fixture, path.join(workingDirectory, "exec"));
  process.chdir(workingDirectory);
});

after(async () => {
  process.chdir(initialDirectory);
  if (workingDirectory) await rm(workingDirectory, { recursive: true, force: true });
});

test("passes options and literal resumed session names and image paths to exec", async () => {
  const codex = new Codex({
    codexPathOverride: process.execPath,
    env: { KD4_SDK_SCENARIO: "args", codex_internal_originator_override: "fixture" },
    baseUrl: "http://invalid.test/a\"b",
    apiKey: "synthetic-key",
    config: { web_search: "cached", nested: { "with.dot": [true, "a\tb"] } },
  });
  const thread = codex.resumeThread("--last", {
    model: "test-model",
    sandboxMode: "read-only",
    workingDirectory,
    additionalDirectories: ["extra", "-extra"],
    modelReasoningEffort: "high",
    networkAccessEnabled: false,
    webSearchMode: "indexed",
    webSearchEnabled: true,
    skipGitRepoCheck: true,
    approvalPolicy: "never",
  });
  const { events } = await thread.runStreamed(
    [
      { type: "text", text: "hello" },
      { type: "local_image", path: "-image with space,comma.png" },
      { type: "text", text: "world" },
    ],
    { outputSchema: { type: "object" }, allowNoProse: true },
  );
  let received;
  for await (const event of events) {
    if (event.type === "unknown" && event.raw.type === "fixture.arguments") received = event.raw;
  }
  assert.ok(received);
  assert.equal(received.prompt, "hello\n\nworld");
  assert.deepEqual(received.schema, { type: "object" });
  assert.equal(received.origin, "fixture");
  assert.equal(received.apiKey, "synthetic-key");
  const args = received.args;
  assert.deepEqual(args.slice(-4), [
    "resume",
    "--image-path=-image with space,comma.png",
    "--",
    "--last",
  ]);
  assert.deepEqual(args.slice(0, 2), ["--experimental-json", "--json-progress"]);
  assert.deepEqual(args.slice(args.indexOf("--model"), args.indexOf("--model") + 2), [
    "--model",
    "test-model",
  ]);
  assert.deepEqual(args.filter((arg, i) => args[i - 1] === "--config"), [
    'web_search="cached"',
    'nested."with.dot"=[true, "a\\tb"]',
    'openai_base_url="http://invalid.test/a\\"b"',
    'model_reasoning_effort="high"',
    "sandbox_workspace_write.network_access=false",
    'web_search="indexed"',
    'approval_policy="never"',
  ]);
  assert.ok(args.includes("--skip-git-repo-check"));
  assert.ok(args.includes("--allow-no-prose"));
  assert.ok(args.includes("--add-dir"));
  assert.ok(args.includes("--add-dir=-extra"));
  await assert.rejects(stat(args[args.indexOf("--output-schema") + 1]), { code: "ENOENT" });
  assert.equal(thread.id, "fcabcdb9-6dc4-4fc8-beba-f78ef723b033");
});

test("rejects unavailable interactive approval policies without launching exec", async () => {
  const codex = new Codex({ codexPathOverride: path.join(workingDirectory, "must-not-run.exe") });
  for (const approvalPolicy of ["on-request", "on-failure", "untrusted"]) {
    const thread = codex.startThread({ approvalPolicy });
    await assert.rejects(thread.run("hello"), /headless exec does not support interactive approvals/);
  }
});

test("returns one latest settled snapshot per item, including revisions", async () => {
  const result = await override("revised").startThread().run("test");
  assert.deepEqual(
    result.items.map(({ id, text }) => [id, text]),
    [
      ["first", "revised plan"],
      ["second", "later plan"],
    ],
  );
  assert.equal(result.finalResponse, "revised plan");
});

test("legacy item tracking warning does not abort an otherwise successful turn", async () => {
  const result = await override("warning").startThread().run("test");
  assert.equal(result.finalResponse, "");
  assert.deepEqual(result.finalAnswer, { message: null });
  assert.deepEqual(result.surfacedResult, { adapter: "test", value: { ok: true } });
  assert.deepEqual(result.warnings?.map(({ code }) => code), ["item_tracking_limit"]);
});

test("drains fatal terminal accounting and the stderr tail", async () => {
  await assert.rejects(override("failed").startThread().run("test"), (error) => {
    assert.ok(error instanceof TurnRunError);
    assert.equal(error.message, "terminal error");
    assert.equal(error.disposition, "transport_lost");
    assert.equal(error.usage, null);
    assert.equal(error.timing, null);
    assert.equal(error.streamError.code, "transport");
    assert.equal(error.partial.response, "preview");
    assert.match(error.cause.message, /code 1: final stderr/);
    return true;
  });
});

test("a paused reader drains buffered events after the producer exits", async () => {
  const { events } = await override("backpressure").startThread().runStreamed("test");
  try {
    const started = (await events.next()).value;
    assert.equal(started.type, "thread.started");
    await waitForExit(started.fixturePid);
    await stat("producer-wrote");
    await sleep(1250); // exceeds the executor's stalled-pipe deadline
    let records = 0;
    let terminal = false;
    for await (const event of events) {
      if (event.type === "unknown") records += 1;
      if (event.type === "turn.completed") terminal = true;
    }
    assert.equal(records, 2050);
    assert.equal(terminal, true);
  } finally {
    await events.return();
  }
});

test("abort releases a paused child, and closing the iterator unlocks the thread", async () => {
  const controller = new AbortController();
  const thread = override("wait").startThread();
  const emptySignal = AbortSignal.abort("already cancelled");
  const { events: preAborted } = await thread.runStreamed("test", { signal: emptySignal });
  await assert.rejects(preAborted.next(), { name: "AbortError", cause: "already cancelled" });
  const { events } = await thread.runStreamed("test", { signal: controller.signal });
  try {
    const started = (await events.next()).value;
    await assert.rejects(thread.run("concurrent"), /already running/);
    controller.abort("cancelled");
    await waitForExit(started.fixturePid);
    await assert.rejects(events.next(), { name: "AbortError", cause: "cancelled" });
  } finally {
    await events.return();
  }
  const { events: reopened } = await thread.runStreamed("test");
  const reopenedStart = (await reopened.next()).value;
  await reopened.return();
  await waitForExit(reopenedStart.fixturePid);
});

test("launches the pinned native optional package with its helper directory in Path", async () => {
  const modules = path.join(workingDirectory, "node_modules", "@openai");
  const launcher = path.join(modules, "codex");
  const native = path.join(modules, "codex-win32-fixture");
  const vendor = path.join(native, "vendor", "fixture-windows");
  const helpers = path.join(vendor, "codex-path");
  const version = "1.2.3-kd4-fixture";
  await mkdir(path.join(vendor, "bin"), { recursive: true });
  await mkdir(helpers);
  await mkdir(launcher);
  await writeFile(
    path.join(launcher, "package.json"),
    JSON.stringify({
      optionalDependencies: { "@openai/codex-win32-fixture": "npm:@openai/codex@" + version },
      codexNativeTargets: {
        [process.platform + "-" + process.arch]: {
          targetTriple: "fixture-windows",
          package: "@openai/codex-win32-fixture",
          binary: "codex.exe",
        },
      },
    }),
  );
  const manifest = path.join(native, "package.json");
  await writeFile(manifest, JSON.stringify({ name: "@openai/codex", version }));
  const marker = path.join(vendor, "codex-package.json");
  await writeFile(marker, "{}");
  const binary = path.join(vendor, "bin", "codex.exe");
  try {
    await link(process.execPath, binary);
  } catch {
    await copyFile(process.execPath, binary);
  }
  const script = `
import { Codex } from ${JSON.stringify(sdk.href)};
const thread = new Codex({
  env: { KD4_SDK_SCENARIO: "args", Path: "original", PATH: "duplicate" },
}).startThread();
for await (const event of (await thread.runStreamed("package")).events) {
  if (event.type === "unknown") console.log(JSON.stringify(event.raw));
}`;
  const imports = process.execArgv.filter((arg) => arg.startsWith("--import="));
  const run = () =>
    spawnSync(process.execPath, [...imports, "--input-type=module", "-e", script], {
      cwd: workingDirectory,
      env: { NODE_PATH: path.dirname(modules) },
      encoding: "utf8",
      timeout: 5000,
    });
  const result = run();
  assert.equal(result.status, 0, result.stderr || String(result.error));
  assert.equal(JSON.parse(result.stdout).fullPath, [helpers, "duplicate"].join(path.delimiter));

  await writeFile(manifest, JSON.stringify({ name: "@openai/codex", version: "0.0.0" }));
  assert.match(run().stderr, /Native package version mismatch/);
  await writeFile(manifest, JSON.stringify({ name: "@openai/codex", version }));
  await rm(marker);
  assert.match(run().stderr, /Unable to locate Codex CLI binaries for fixture-windows/);
});

async function waitForExit(pid) {
  // The PID always comes from a disposable child started by this test.
  for (let attempt = 0; attempt < 100; attempt += 1) {
    try {
      process.kill(pid, 0);
    } catch (error) {
      if (error.code === "ESRCH") return;
      throw error;
    }
    await sleep(20);
  }
  assert.fail("disposable child did not exit");
}
