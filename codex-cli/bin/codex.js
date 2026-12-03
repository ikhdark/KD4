#!/usr/bin/env node
// Unified entry point for the Codex CLI.

import { spawn } from "node:child_process";
import { existsSync, realpathSync } from "fs";
import { createRequire } from "node:module";
import { constants } from "node:os";
import path from "path";
import { fileURLToPath } from "url";

// __dirname equivalent in ESM
const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const require = createRequire(import.meta.url);
async function main() {
  const codexPackageRoot = realpathSync(path.join(__dirname, ".."));
  const { platform, arch } = process;
  const packageJson = require(path.join(codexPackageRoot, "package.json"));
  const nativeTarget = packageJson.codexNativeTargets?.[`${platform}-${arch}`];

  if (nativeTarget === undefined) {
    throw new Error(`Unsupported platform: ${platform} (${arch})`);
  }

  if (
    !nativeTarget ||
    ["targetTriple", "package", "binary"].some(
      (field) =>
        typeof nativeTarget[field] !== "string" ||
        nativeTarget[field].trim().length === 0,
    )
  ) {
    throw new Error(
      `Invalid native target metadata for ${platform} (${arch}). Reinstall this KD4 package from the same fork release artifact.`,
    );
  }

  const targetTriple = nativeTarget.targetTriple;
  const platformPackage = nativeTarget.package;

  function localInstallHint() {
    const recovery =
      `Install the launcher and ${platformPackage} native tarballs from the same local KD4 staging run, not from the public registry.`;
    const version = packageJson.version;
    // Use the default filenames written by stage_npm_packages.py. Only
    // interpolate known platform aliases and a shell-safe package version.
    if (
      platform !== "win32" ||
      (arch !== "x64" && arch !== "arm64") ||
      platformPackage !== `@openai/codex-win32-${arch}` ||
      typeof version !== "string" ||
      !/^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/.test(version)
    ) {
      return recovery;
    }
    return [
      recovery,
      "With the default tarball names, run this in PowerShell from their directory:",
      `  npm install -g --offline --include=optional ".\\codex-npm-${version}.tgz" "${platformPackage}@file:.\\codex-npm-win32-${arch}-${version}.tgz"`,
      "Then run codex --help.",
    ].join("\n");
  }

  function findCodexExecutable() {
    let vendorRoot;
    let resolvedPlatformPackage = false;
    try {
      const packageJsonPath = require.resolve(
        `${platformPackage}/package.json`,
      );
      const dependency = packageJson.optionalDependencies?.[platformPackage];
      // The release builder pins aliases such as npm:@openai/codex@<version>.
      const expectedVersion =
        typeof dependency === "string" && dependency.startsWith("npm:")
          ? dependency.slice(dependency.lastIndexOf("@") + 1)
          : dependency;
      const installedVersion = require(packageJsonPath).version;
      if (typeof expectedVersion !== "string" || !expectedVersion) {
        throw new Error(
          `Invalid native dependency metadata for ${platformPackage}. Reinstall this KD4 package from the same fork release artifact.`,
        );
      }
      if (installedVersion !== expectedVersion) {
        throw new Error(
          `Native package version mismatch for ${platformPackage}: expected ${expectedVersion}, found ${installedVersion ?? "no version"}.\n${localInstallHint()}`,
        );
      }
      vendorRoot = path.join(path.dirname(packageJsonPath), "vendor");
      resolvedPlatformPackage = true;
    } catch (error) {
      if (error.code !== "MODULE_NOT_FOUND") {
        throw error;
      }
      vendorRoot = path.join(__dirname, "..", "vendor");
    }

    const codexExecutable = path.join(
      vendorRoot,
      targetTriple,
      "bin",
      nativeTarget.binary,
    );
    if (existsSync(codexExecutable)) {
      return codexExecutable;
    }

    const reason = resolvedPlatformPackage
      ? `Optional dependency ${platformPackage} is installed but its native executable is missing: ${codexExecutable}.`
      : `Missing optional dependency ${platformPackage}.`;
    throw new Error(`${reason}\n${localInstallHint()}`);
  }

  const binaryPath = findCodexExecutable();

  // Use an asynchronous spawn instead of spawnSync so that Node is able to
  // respond to signals (e.g. Ctrl-C / SIGINT) while the native binary is
  // executing. This allows us to forward those signals to the child process
  // and guarantees that when either the child terminates or the parent
  // receives a fatal signal, both processes exit in a predictable manner.

  function isPnpmOwnedCodexInstall(nodeModulesDir) {
    if (!existsSync(path.join(nodeModulesDir, ".modules.yaml"))) {
      return false;
    }

    try {
      return (
        realpathSync(path.join(nodeModulesDir, "@openai", "codex")) ===
        codexPackageRoot
      );
    } catch {
      return false;
    }
  }

  /**
   * Use heuristics to detect the package manager that was used to install Codex
   * in order to give the user a hint about how to update it.
   */
  function detectPackageManager() {
    // pnpm's owning node_modules directory can be several parents above the
    // package in isolated global layouts. Search ancestors of both the canonical
    // package root and lexical entrypoint because pnpm may link either path.
    const entrypointDir = path.dirname(
      path.resolve(process.argv[1] ?? __filename),
    );
    const visited = new Set();
    for (const startDir of new Set([codexPackageRoot, entrypointDir])) {
      for (
        let currentDir = startDir;
        !visited.has(currentDir);
        currentDir = path.dirname(currentDir)
      ) {
        // Once the two walks meet, every remaining ancestor was already checked.
        // The filesystem root is its own parent, so it is checked exactly once.
        visited.add(currentDir);
        if (isPnpmOwnedCodexInstall(path.join(currentDir, "node_modules"))) {
          return "pnpm";
        }
      }
    }

    const userAgent = process.env.npm_config_user_agent || "";
    if (/\bbun\//.test(userAgent)) {
      return "bun";
    }

    const execName = path.win32
      .basename(process.env.npm_execpath || "")
      .toLowerCase();
    if (/^bun(?:\.exe|\.cmd|\.ps1)?$/.test(execName)) {
      return "bun";
    }

    if (/(?:^|[\\/])\.bun[\\/]install[\\/]global(?:[\\/]|$)/i.test(__dirname)) {
      return "bun";
    }

    return userAgent ? "npm" : null;
  }

  const packageManager = detectPackageManager();
  const packageManagerEnvVar =
    packageManager === "bun"
      ? "CODEX_MANAGED_BY_BUN"
      : packageManager === "pnpm"
        ? "CODEX_MANAGED_BY_PNPM"
        : "CODEX_MANAGED_BY_NPM";
  const env = { ...process.env };
  // Windows environment names are case-insensitive, so a stale variable with
  // different casing would otherwise still reach the native process.
  const managedEnvVars = new Set([
    "CODEX_MANAGED_BY_NPM",
    "CODEX_MANAGED_BY_BUN",
    "CODEX_MANAGED_BY_PNPM",
    "CODEX_MANAGED_PACKAGE_ROOT",
  ]);
  for (const name of Object.keys(env)) {
    if (managedEnvVars.has(name.toUpperCase())) {
      delete env[name];
    }
  }
  env.CODEX_MANAGED_PACKAGE_ROOT = codexPackageRoot;
  env[packageManagerEnvVar] = "1";

  const startupError = (error) =>
    new Error(
      `Unable to start ${binaryPath}: ${error.message ?? String(error)}. Reinstall this KD4 package from the same fork release artifact.`,
    );
  let child;
  try {
    child = spawn(binaryPath, process.argv.slice(2), {
      stdio: "inherit",
      env,
    });
  } catch (error) {
    throw startupError(error);
  }

  // Forward common termination signals to the child so that it shuts down
  // gracefully. In the handler we temporarily disable the default behavior of
  // exiting immediately; once the child has been signaled we simply wait for
  // its exit event which will in turn terminate the parent (see below).
  const forwardSignal = (signal) => {
    // Console Ctrl-C is delivered to every process attached to the console,
    // including the child. On Windows child.kill() is TerminateProcess, which
    // would pre-empt Codex's own Ctrl-C handling, so wait for its exit instead.
    if (platform === "win32" && signal === "SIGINT") {
      return;
    }
    let detail = "the child process may still be running";
    try {
      if (child.kill(signal)) {
        return;
      }
    } catch (error) {
      detail = error.message ?? String(error);
    }
    // A failed kill does not guarantee an exit event. Restore the requested
    // termination behavior instead of leaving the launcher waiting forever.
    // eslint-disable-next-line no-console
    console.error(`Unable to forward ${signal} to Codex: ${detail}.`);
    exitForSignal(signal);
  };

  const forwardedSignals = ["SIGINT", "SIGTERM"];
  const signalHandlers = new Map(
    forwardedSignals.map((signal) => [signal, () => forwardSignal(signal)]),
  );
  for (const [signal, handler] of signalHandlers) {
    process.on(signal, handler);
  }

  const removeSignalHandlers = () => {
    for (const [signal, handler] of signalHandlers) {
      process.off(signal, handler);
    }
  };

  const exitForSignal = (signal) => {
    removeSignalHandlers();
    // Windows does not preserve POSIX signal exit status when signaling self.
    if (platform === "win32") {
      const signalNumber = constants.signals[signal];
      process.exit(signalNumber === undefined ? 1 : 128 + signalNumber);
    }
    process.kill(process.pid, signal);
  };

  // When the child exits, mirror its termination reason in the parent so that
  // shell scripts and other tooling observe the correct exit status.
  // Wrap the lifetime of the child process in a Promise so that we can await
  // its termination in a structured way. The Promise resolves with an object
  // describing how the child exited: either via exit code or due to a signal.
  let childResult;
  try {
    childResult = await new Promise((resolve, reject) => {
      child.once("error", (error) => {
        reject(startupError(error));
      });
      child.once("exit", (code, signal) => {
        if (signal) {
          resolve({ type: "signal", signal });
        } else {
          resolve({ type: "code", exitCode: code ?? 1 });
        }
      });
    });
  } finally {
    removeSignalHandlers();
  }

  if (childResult.type === "signal") {
    exitForSignal(childResult.signal);
  } else {
    process.exit(childResult.exitCode);
  }
}

await main().catch((error) => {
  // eslint-disable-next-line no-console
  console.error(`Codex could not start: ${error.message ?? String(error)}`);
  process.exitCode = 1;
});
