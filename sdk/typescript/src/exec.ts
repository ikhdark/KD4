import { spawn } from "node:child_process";
import { statSync } from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { createRequire } from "node:module";

import type { CodexConfigObject, CodexConfigValue } from "./codexOptions";
import { SandboxMode, ModelReasoningEffort, ApprovalMode, WebSearchMode } from "./threadOptions";

export type CodexExecArgs = {
  input: string;

  baseUrl?: string;
  apiKey?: string;
  threadId?: string | null;
  images?: string[];
  // --model
  model?: string;
  // --sandbox
  sandboxMode?: SandboxMode;
  // --cd
  workingDirectory?: string;
  // --add-dir
  additionalDirectories?: string[];
  // --skip-git-repo-check
  skipGitRepoCheck?: boolean;
  // --output-schema
  outputSchemaFile?: string;
  // --allow-no-prose (turn-scoped; does not waive work, schemas, or hooks)
  allowNoProse?: boolean;
  // --config model_reasoning_effort
  modelReasoningEffort?: ModelReasoningEffort;
  // AbortSignal to cancel the execution
  signal?: AbortSignal;
  // --config sandbox_workspace_write.network_access
  networkAccessEnabled?: boolean;
  // --config web_search
  webSearchMode?: WebSearchMode;
  // Boolean shorthand for --config web_search (live/disabled)
  webSearchEnabled?: boolean;
  // --config approval_policy
  approvalPolicy?: ApprovalMode;
};

const INTERNAL_ORIGINATOR_ENV = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";
const TYPESCRIPT_SDK_ORIGINATOR = "codex_sdk_ts";
const CODEX_NPM_NAME = "@openai/codex";
const CHILD_TERMINATION_GRACE_MS = 1_000;
const STDERR_TAIL_MAX_BYTES = 64 * 1024;
const STDERR_DRAIN_GRACE_MS = 1_000;
// Descendants may inherit stdout after the owned executor exits.
const STDOUT_DRAIN_GRACE_MS = 1_000;
const STDERR_TRUNCATION_MARKER = `[stderr truncated; showing last ${STDERR_TAIL_MAX_BYTES} bytes]\n`;

type NativeTarget = {
  targetTriple: string;
  package: string;
  binary: string;
};

type CodexPackageManifest = {
  codexNativeTargets?: Record<string, unknown>;
  optionalDependencies?: Record<string, unknown>;
};

const moduleRequire = createRequire(import.meta.url);

type CodexPathResolution = {
  executablePath: string;
  pathDirs: string[];
};

export class CodexExec {
  private executablePath: string;
  private pathDirs: string[];
  private envOverride?: Record<string, string>;
  private configOverrides?: CodexConfigObject;

  constructor(
    executablePath: string | null = null,
    env?: Record<string, string>,
    configOverrides?: CodexConfigObject,
  ) {
    if (executablePath) {
      this.executablePath = executablePath;
      this.pathDirs = [];
    } else {
      const resolved = findCodexPath();
      this.executablePath = resolved.executablePath;
      this.pathDirs = resolved.pathDirs;
    }
    this.envOverride = env;
    this.configOverrides = configOverrides;
  }

  async *run(args: CodexExecArgs): AsyncGenerator<string> {
    throwIfAborted(args.signal);
    if (args.approvalPolicy !== undefined && args.approvalPolicy !== "never") {
      throw new Error(
        'KD4 headless exec does not support interactive approvals; use approvalPolicy: "never" or omit it.',
      );
    }
    // thread.ts consumes item.progress for streaming and for partial text on failure.
    const commandArgs: string[] = ["exec", "--experimental-json", "--json-progress"];

    if (this.configOverrides) {
      for (const override of serializeConfigOverrides(this.configOverrides)) {
        commandArgs.push("--config", override);
      }
    }

    if (args.baseUrl) {
      commandArgs.push(
        "--config",
        `openai_base_url=${toTomlValue(args.baseUrl, "openai_base_url")}`,
      );
    }

    if (args.model) {
      appendCliValue(commandArgs, "--model", args.model);
    }

    if (args.sandboxMode) {
      commandArgs.push("--sandbox", args.sandboxMode);
    }

    if (args.workingDirectory) {
      appendCliValue(commandArgs, "--cd", args.workingDirectory);
    }

    if (args.additionalDirectories?.length) {
      for (const dir of args.additionalDirectories) {
        appendCliValue(commandArgs, "--add-dir", dir);
      }
    }

    if (args.skipGitRepoCheck) {
      commandArgs.push("--skip-git-repo-check");
    }

    if (args.outputSchemaFile) {
      appendCliValue(commandArgs, "--output-schema", args.outputSchemaFile);
    }
    if (args.allowNoProse === true) {
      commandArgs.push("--allow-no-prose");
    }

    if (args.modelReasoningEffort) {
      commandArgs.push(
        "--config",
        `model_reasoning_effort=${toTomlValue(args.modelReasoningEffort, "model_reasoning_effort")}`,
      );
    }

    if (args.networkAccessEnabled !== undefined) {
      commandArgs.push(
        "--config",
        `sandbox_workspace_write.network_access=${args.networkAccessEnabled}`,
      );
    }

    if (args.webSearchMode) {
      commandArgs.push("--config", `web_search=${toTomlValue(args.webSearchMode, "web_search")}`);
    } else if (args.webSearchEnabled === true) {
      commandArgs.push("--config", `web_search="live"`);
    } else if (args.webSearchEnabled === false) {
      commandArgs.push("--config", `web_search="disabled"`);
    }

    if (args.approvalPolicy) {
      commandArgs.push(
        "--config",
        `approval_policy=${toTomlValue(args.approvalPolicy, "approval_policy")}`,
      );
    }

    if (args.threadId != null) {
      if (typeof args.threadId !== "string" || args.threadId.trim().length === 0) {
        throw new Error("A nonblank thread ID is required to resume a conversation");
      }
      commandArgs.push("resume");
    }

    if (args.images?.length) {
      for (const image of args.images) {
        appendCliValue(commandArgs, "--image-path", image);
      }
    }

    // Resume accepts an opaque name as well as a UUID. Keep names such as
    // "--last" positional so they cannot select a different session.
    if (args.threadId != null) commandArgs.push("--", args.threadId);

    const env: Record<string, string> = {};
    if (this.envOverride) {
      Object.assign(env, this.envOverride);
    } else {
      for (const [key, value] of Object.entries(process.env)) {
        if (value !== undefined) {
          env[key] = value;
        }
      }
    }
    const originatorKey = childEnvKey(env, INTERNAL_ORIGINATOR_ENV);
    if (!env[originatorKey]) {
      env[originatorKey] = TYPESCRIPT_SDK_ORIGINATOR;
    }
    if (args.apiKey) {
      env.CODEX_API_KEY = args.apiKey;
    }
    if (this.pathDirs.length > 0) {
      prependPathDirs(env, this.pathDirs);
    }

    const child = spawn(this.executablePath, commandArgs, { env, stdio: "pipe" });
    const { stdin, stdout, stderr } = child;
    let processExited = false;
    let failure: Error | undefined;
    let cancelled: Error | undefined;
    let termination: Promise<void> | undefined;
    let stdinError: Error | undefined;
    const stderrTail = new StderrTail();
    stderr.on("data", (data) => stderrTail.append(data));
    const stderrDrained = new Promise<boolean>((resolve) => {
      stderr.once("end", () => resolve(true));
      stderr.once("close", () => resolve(false));
    });

    const rl = readline.createInterface({ input: stdout, crlfDelay: Infinity });
    let stdoutClosed = false;
    let stdoutDrainStopped = false;
    let waitingForStdout = false;
    let stdoutDrainRemaining = STDOUT_DRAIN_GRACE_MS;
    let stdoutDrainStarted = 0;
    let stdoutDrainTimer: ReturnType<typeof setTimeout> | undefined;
    const pauseStdoutDrain = () => {
      if (stdoutDrainTimer === undefined) return;
      clearTimeout(stdoutDrainTimer);
      stdoutDrainTimer = undefined;
      stdoutDrainRemaining -= performance.now() - stdoutDrainStarted;
    };
    const startStdoutDrain = () => {
      // Readline may pause the pipe at its high-water mark while the consumer
      // holds a yielded event. That pause is not an inherited/stalled pipe.
      if (!processExited || !waitingForStdout || stdoutClosed || stdoutDrainTimer !== undefined) {
        return;
      }
      stdoutDrainStarted = performance.now();
      stdoutDrainTimer = setTimeout(() => {
        stdoutDrainStopped = true;
        closeReader();
      }, Math.max(stdoutDrainRemaining, 0));
    };
    const closeReader = () => {
      if (!stdoutClosed) rl.close();
      stdout.destroy();
    };
    rl.once("close", () => {
      stdoutClosed = true;
      pauseStdoutDrain();
    });

    const exitPromise = new Promise<{ code: number | null; signal: NodeJS.Signals | null }>(
      (resolve) => {
        child.once("exit", (code, signal) => {
          processExited = true;
          startStdoutDrain();
          resolve({ code, signal });
        });
      },
    );
    let interruptWait: () => void = () => {};
    const interrupted = new Promise<undefined>((resolve) => {
      interruptWait = () => resolve(undefined);
    });
    const stop = () => {
      interruptWait();
      pauseStdoutDrain();
      closeReader();
      // Start independently of iteration, including when the consumer is paused
      // at yield. Defer the body so a synchronous kill error cannot reenter it.
      termination ??= Promise.resolve().then(async () => {
        stdin.destroy();
        try {
          if (!processExited && child.pid !== undefined) {
            try {
              child.kill("SIGTERM");
            } catch {
              // Still give the existing process a bounded chance to exit.
            }
            if (!(await resolvesBeforeDeadline(exitPromise, CHILD_TERMINATION_GRACE_MS))) {
              if (!processExited) {
                try {
                  child.kill("SIGKILL");
                } catch {
                  // The process may have exited during escalation.
                }
                await resolvesBeforeDeadline(exitPromise, CHILD_TERMINATION_GRACE_MS);
              }
            }
          }
        } finally {
          stderr.destroy();
        }
      });
      return termination;
    };
    const onFailure = (error: Error) => {
      failure ??= error;
      args.signal?.removeEventListener("abort", onAbort);
      void stop();
    };
    const onAbort = () => {
      cancelled ??= abortError(args.signal);
      args.signal?.removeEventListener("abort", onAbort);
      void stop();
    };
    const throwIfStopped = () => {
      // The state check also handles a cancellation that wins just as the
      // process exits or a buffered line becomes available.
      if (cancelled) throw cancelled;
      throwIfAborted(args.signal);
      if (failure) throw failure;
    };

    child.on("error", onFailure);
    rl.on("error", onFailure);
    stderr.on("error", onFailure);
    stdin.on("error", (error) => {
      stdinError = error;
    });
    args.signal?.addEventListener("abort", onAbort, { once: true });
    if (args.signal?.aborted) onAbort();

    try {
      throwIfStopped();
      stdin.end(args.input);
      if (!stdoutClosed) {
        const lines = rl[Symbol.asyncIterator]();
        try {
          while (true) {
            waitingForStdout = true;
            startStdoutDrain();
            const line = await lines.next();
            pauseStdoutDrain();
            waitingForStdout = false;
            throwIfStopped();
            if (line.done) break;
            yield line.value as string;
            throwIfStopped();
          }
        } finally {
          try {
            await lines.return?.();
          } finally {
            pauseStdoutDrain();
            waitingForStdout = false;
          }
        }
      }

      throwIfStopped();
      const exit = await Promise.race([exitPromise, interrupted]);
      throwIfStopped();
      if (!exit) throw new Error("Codex Exec was interrupted before exit");
      const { code, signal } = exit;
      let stderrComplete = false;
      const stderrSettled = stderrDrained.then((complete) => { stderrComplete = complete; });
      await resolvesBeforeDeadline(
        Promise.race([stderrSettled, interrupted]),
        STDERR_DRAIN_GRACE_MS,
      );
      throwIfStopped();
      if (code !== 0 || signal) {
        const detail = signal ? `signal ${signal}` : `code ${code ?? 1}`;
        throw new Error(`Codex Exec exited with ${detail}: ${stderrTail.render()}`);
      }
      if (stdoutDrainStopped || !stderrComplete) {
        throw new Error(
          `Codex Exec exited with code 0, but output capture did not reach EOF: ${stderrTail.render()}`,
        );
      }
      if (stdinError) throw stdinError;
    } finally {
      args.signal?.removeEventListener("abort", onAbort);
      await stop();
    }
    throwIfAborted(args.signal);
  }
}

function appendCliValue(args: string[], flag: string, value: string): void {
  // A separate dash-leading value would be parsed as another option.
  if (value.startsWith("-")) args.push(`${flag}=${value}`);
  else args.push(flag, value);
}

function abortError(signal?: AbortSignal): Error {
  return Object.assign(new Error("The operation was aborted", { cause: signal?.reason }), {
    name: "AbortError",
    code: "ABORT_ERR",
  });
}

export function throwIfAborted(signal?: AbortSignal): void {
  if (signal?.aborted) throw abortError(signal);
}

class StderrTail {
  private bytes = Buffer.alloc(0);
  private start = 0;
  private length = 0;
  private truncated = false;

  append(data: unknown): void {
    const chunk =
      typeof data === "string"
        ? Buffer.from(data, "utf8")
        : Buffer.isBuffer(data)
          ? data
          : Buffer.from(data as Uint8Array);
    if (chunk.length === 0) {
      return;
    }
    if (this.bytes.length === 0) {
      this.bytes = Buffer.allocUnsafe(STDERR_TAIL_MAX_BYTES);
    }

    if (chunk.length >= STDERR_TAIL_MAX_BYTES) {
      this.truncated ||= this.length > 0 || chunk.length > STDERR_TAIL_MAX_BYTES;
      chunk.copy(this.bytes, 0, chunk.length - STDERR_TAIL_MAX_BYTES);
      this.start = 0;
      this.length = STDERR_TAIL_MAX_BYTES;
      return;
    }

    const end = (this.start + this.length) % STDERR_TAIL_MAX_BYTES;
    const firstLength = Math.min(chunk.length, STDERR_TAIL_MAX_BYTES - end);
    chunk.copy(this.bytes, end, 0, firstLength);
    if (firstLength < chunk.length) {
      chunk.copy(this.bytes, 0, firstLength);
    }

    const overflow = this.length + chunk.length - STDERR_TAIL_MAX_BYTES;
    if (overflow > 0) {
      this.truncated = true;
      this.start = (this.start + overflow) % STDERR_TAIL_MAX_BYTES;
    }
    this.length = Math.min(this.length + chunk.length, STDERR_TAIL_MAX_BYTES);
  }

  render(): string {
    const end = this.start + this.length;
    const bytes =
      end <= STDERR_TAIL_MAX_BYTES
        ? this.bytes.subarray(this.start, end)
        : Buffer.concat(
            [this.bytes.subarray(this.start), this.bytes.subarray(0, end - STDERR_TAIL_MAX_BYTES)],
            this.length,
          );
    let start = 0;
    if (this.truncated) {
      while (start < Math.min(3, bytes.length) && (bytes[start]! & 0xc0) === 0x80) {
        start += 1;
      }
    }
    const text = bytes.subarray(start).toString("utf8");
    return this.truncated ? STDERR_TRUNCATION_MARKER + text : text;
  }
}

/** @internal Whether a cleanup promise fulfills before the deadline. */
export function resolvesBeforeDeadline<T>(
  promise: Promise<T>,
  timeoutMs: number,
): Promise<boolean> {
  return new Promise((resolve) => {
    const timeout = setTimeout(() => resolve(false), timeoutMs);
    const settle = (resolved: boolean) => {
      clearTimeout(timeout);
      resolve(resolved);
    };
    // A rejection is not a resolution; consume it so it cannot escape as unhandled.
    void promise.then(
      () => settle(true),
      () => settle(false),
    );
  });
}

function serializeConfigOverrides(configOverrides: CodexConfigObject): string[] {
  const overrides: string[] = [];
  flattenConfigOverrides(configOverrides, "", overrides);
  return overrides;
}

function flattenConfigOverrides(
  value: CodexConfigValue,
  prefix: string,
  overrides: string[],
): void {
  if (!isPlainObject(value)) {
    if (prefix) {
      overrides.push(`${prefix}=${toTomlValue(value, prefix)}`);
      return;
    } else {
      throw new Error("Codex config overrides must be a plain object");
    }
  }

  const entries = Object.entries(value);
  if (!prefix && entries.length === 0) {
    return;
  }

  if (prefix && entries.length === 0) {
    overrides.push(`${prefix}={}`);
    return;
  }

  for (const [key, child] of entries) {
    if (!key) {
      throw new Error("Codex config override keys must be non-empty strings");
    }
    if (child === undefined) {
      continue;
    }
    const segment = formatTomlKey(key);
    const path = prefix ? `${prefix}.${segment}` : segment;
    if (isPlainObject(child)) {
      flattenConfigOverrides(child, path, overrides);
    } else {
      overrides.push(`${path}=${toTomlValue(child, path)}`);
    }
  }
}

function toTomlValue(value: CodexConfigValue, path: string): string {
  if (typeof value === "string") {
    return toTomlString(value);
  } else if (typeof value === "number") {
    if (!Number.isFinite(value)) {
      throw new Error(`Codex config override at ${path} must be a finite number`);
    }
    return `${value}`;
  } else if (typeof value === "boolean") {
    return value ? "true" : "false";
  } else if (Array.isArray(value)) {
    const rendered = value.map((item, index) => toTomlValue(item, `${path}[${index}]`));
    return `[${rendered.join(", ")}]`;
  } else if (isPlainObject(value)) {
    const parts: string[] = [];
    for (const [key, child] of Object.entries(value)) {
      if (!key) {
        throw new Error("Codex config override keys must be non-empty strings");
      }
      if (child === undefined) {
        continue;
      }
      parts.push(`${formatTomlKey(key)} = ${toTomlValue(child, `${path}.${key}`)}`);
    }
    return `{${parts.join(", ")}}`;
  } else if (value === null) {
    throw new Error(`Codex config override at ${path} cannot be null`);
  } else {
    const typeName = typeof value;
    throw new Error(`Unsupported Codex config override value at ${path}: ${typeName}`);
  }
}

function toTomlString(value: string): string {
  // JSON permits literal DEL, but TOML basic strings require it to be escaped.
  return JSON.stringify(value).replace(/\u007f/g, "\\u007f");
}

const TOML_BARE_KEY = /^[A-Za-z0-9_-]+$/;
function formatTomlKey(key: string): string {
  return TOML_BARE_KEY.test(key) ? key : toTomlString(key);
}

function isPlainObject(value: unknown): value is CodexConfigObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function findCodexPath(): CodexPathResolution {
  const { platform, arch } = process;
  let codexPackageJsonPath: string;
  try {
    codexPackageJsonPath = moduleRequire.resolve(`${CODEX_NPM_NAME}/package.json`);
  } catch {
    throw new Error(
      `Unable to locate Codex CLI binaries. Ensure ${CODEX_NPM_NAME} is installed with optional dependencies.`,
    );
  }

  const manifest = moduleRequire(codexPackageJsonPath) as CodexPackageManifest;
  const nativeTarget = resolveNativeTarget(manifest, platform, arch);
  if (!nativeTarget) {
    throw new Error(`Unsupported platform: ${platform} (${arch})`);
  }

  let platformPackageJsonPath: string;
  const codexRequire = createRequire(codexPackageJsonPath);
  try {
    platformPackageJsonPath = codexRequire.resolve(`${nativeTarget.package}/package.json`);
  } catch {
    throw new Error(
      `Unable to locate Codex CLI binaries. Ensure ${CODEX_NPM_NAME} is installed with optional dependencies.`,
    );
  }

  const dependency = manifest.optionalDependencies?.[nativeTarget.package];
  const expectedVersion =
    typeof dependency === "string" && dependency.startsWith("npm:")
      ? dependency.slice(dependency.lastIndexOf("@") + 1)
      : dependency;
  if (typeof expectedVersion !== "string" || !expectedVersion) {
    throw new Error(`Invalid native dependency metadata for ${nativeTarget.package}`);
  }
  const installedVersion = (codexRequire(platformPackageJsonPath) as { version?: unknown }).version;
  if (installedVersion !== expectedVersion) {
    throw new Error(
      `Native package version mismatch for ${nativeTarget.package}: expected ${expectedVersion}, found ${installedVersion ?? "no version"}. Reinstall this KD4 package from the same fork release artifact.`,
    );
  }
  const vendorRoot = path.join(path.dirname(platformPackageJsonPath), "vendor");
  const nativePackage = resolveNativePackage(
    vendorRoot,
    nativeTarget.targetTriple,
    nativeTarget.binary,
  );
  if (!nativePackage) {
    throw new Error(
      `Unable to locate Codex CLI binaries for ${nativeTarget.targetTriple}. Ensure ${CODEX_NPM_NAME} is installed with optional dependencies.`,
    );
  }

  return nativePackage;
}

export function resolveNativeTarget(
  manifest: CodexPackageManifest,
  platform: string,
  arch: string,
): NativeTarget | null {
  const candidate = manifest.codexNativeTargets?.[`${platform}-${arch}`];
  if (
    typeof candidate !== "object" ||
    candidate === null ||
    !("targetTriple" in candidate) ||
    typeof candidate.targetTriple !== "string" ||
    !("package" in candidate) ||
    typeof candidate.package !== "string" ||
    !("binary" in candidate) ||
    typeof candidate.binary !== "string"
  ) {
    return null;
  }
  return candidate as NativeTarget;
}

export function resolveNativePackage(
  vendorRoot: string,
  targetTriple: string,
  codexBinaryName: string,
): CodexPathResolution | null {
  const packageRoot = path.join(vendorRoot, targetTriple);
  const packageBinaryPath = path.join(packageRoot, "bin", codexBinaryName);
  if (isFile(packageBinaryPath) && isFile(path.join(packageRoot, "codex-package.json"))) {
    return {
      executablePath: packageBinaryPath,
      pathDirs: existingDirs(path.join(packageRoot, "codex-path")),
    };
  }

  return null;
}

function existingDirs(...dirs: string[]): string[] {
  return dirs.filter(isDirectory);
}

export function prependPathDirs(env: Record<string, string>, pathDirs: string[]): void {
  const windows = process.platform === "win32";
  const pathKey = childEnvKey(env, "PATH");
  if (windows) {
    for (const key of Object.keys(env)) {
      if (key.toLowerCase() === "path" && key !== pathKey) delete env[key];
    }
  }

  const prepend = [...new Set(pathDirs)];
  const existing = env[pathKey];
  const existingEntries = (existing === undefined ? [] : existing.split(path.delimiter))
    .filter((entry) => (!windows || entry.length > 0) && !prepend.includes(entry));
  env[pathKey] = [...prepend, ...existingEntries].join(path.delimiter);
}

function childEnvKey(env: Record<string, string>, name: string): string {
  // Match Node's Windows child-process environment deduplication. Updating a
  // different spelling may leave a caller override shadowed by an earlier key.
  if (process.platform !== "win32") return name;
  return Object.keys(env).sort().find((key) => key.toUpperCase() === name) ?? name;
}

function isFile(filePath: string): boolean {
  try {
    return statSync(filePath).isFile();
  } catch {
    return false;
  }
}

function isDirectory(filePath: string): boolean {
  try {
    return statSync(filePath).isDirectory();
  } catch {
    return false;
  }
}
