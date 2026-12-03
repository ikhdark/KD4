#!/usr/bin/env node
import {
  access,
  mkdir,
  mkdtemp,
  readFile,
  rename,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { constants as fsConstants, realpathSync } from "node:fs";
import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import path from "node:path";
import process from "node:process";
import { pathToFileURL } from "node:url";
import { inspect, promisify } from "node:util";

const DEFAULT_MANUAL_URL = "https://developers.openai.com/codex/codex-manual.md";
const DEFAULT_CACHE_DIR_NAME = "openai-docs-cache";
const CACHE_FILE_NAME = "codex-manual.md";
const OUTLINE_FILE_NAME = "codex-manual.outline.md";
const HASH_HEADER = "x-content-sha256";
const VALIDATOR_FILE_NAME = "codex-manual.validators-v1.json";
const USER_AGENT = "codex-openai-docs";
const execFileAsync = promisify(execFile);

class ManualFetchError extends Error {
  constructor(message, options) {
    super(message, options);
    this.name = "ManualFetchError";
    this.kind = options?.kind ?? "local";
  }
}

const sha256 = (value) => createHash("sha256").update(value).digest("hex");

const withTimeout = async (promiseFactory, timeoutMs) => {
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), timeoutMs);
  try {
    return await promiseFactory(controller.signal);
  } finally {
    clearTimeout(timeout);
  }
};

const proxyConfigured = () =>
  process.env.HTTP_PROXY ||
  process.env.HTTPS_PROXY ||
  process.env.http_proxy ||
  process.env.https_proxy ||
  process.env.ALL_PROXY ||
  process.env.all_proxy;

const responseHeaders = (headers) => ({
  get(name) {
    return headers.get(name.toLowerCase()) ?? null;
  },
});

const makeResponse = ({ body, headers, status, url }) => ({
  url,
  headers: responseHeaders(headers),
  ok: status >= 200 && status < 300,
  status,
  async bytes() {
    return body;
  },
});

const parseCurlHeaders = (rawHeaders) => {
  const normalized = rawHeaders.replace(/\r\n/g, "\n").trim();
  const blocks = normalized.split(/\n\n+/).filter(Boolean);
  const headerBlock = [...blocks]
    .reverse()
    .find((block) => block.startsWith("HTTP/"));

  if (!headerBlock) {
    throw new ManualFetchError("curl did not return HTTP response headers.");
  }

  const [statusLine, ...lines] = headerBlock.split("\n");
  const statusMatch = /^HTTP\/\S+\s+(\d{3})/.exec(statusLine);
  if (!statusMatch) {
    throw new ManualFetchError(
      `Could not parse HTTP status from curl response: ${statusLine}`
    );
  }

  const headers = new Map();
  lines.forEach((line) => {
    const separator = line.indexOf(":");
    if (separator === -1) return;
    const name = line.slice(0, separator).trim().toLowerCase();
    const value = line.slice(separator + 1).trim();
    if (headers.has(name) && ["cache-control", "vary"].includes(name)) {
      headers.set(name, `${headers.get(name)}, ${value}`);
    } else {
      headers.set(name, value);
    }
  });

  return {
    headers,
    status: Number(statusMatch[1]),
  };
};

const tempFilePath = (cacheDir, suffix) =>
  path.join(
    cacheDir,
    `.fetch-codex-manual-${process.pid}-${Date.now()}-${Math.random()
      .toString(16)
      .slice(2)}${suffix}`
  );

const requestManualWithCurl = async (url, { cacheDir, method, timeoutMs, conditional }) => {
  const headerPath = tempFilePath(cacheDir, ".headers");
  const bodyPath = tempFilePath(cacheDir, ".body");
  const curlNames =
    process.platform === "win32" ? ["curl.exe", "curl"] : ["curl"];
  const args = [
    "--silent",
    "--show-error",
    "--location",
    "--dump-header",
    headerPath,
    "--output",
    bodyPath,
    "--user-agent",
    USER_AGENT,
    "--write-out",
    "%{url_effective}",
    "--max-time",
    String(Math.max(1, Math.ceil(timeoutMs / 1000))),
  ];

  if (method === "HEAD") {
    args.push("--head");
  } else {
    args.push("--request", method);
  }
  if (conditional) args.push("--header", conditional.join(": "));
  args.push("--", url);

  let lastError;
  for (const curlName of curlNames) {
    try {
      const { stdout: effectiveUrl } = await execFileAsync(curlName, args, { windowsHide: true });
      const { headers, status } = parseCurlHeaders(await readFile(headerPath, "utf8"));
      // curl may not create an output file when the server sends no body.
      const body = method === "HEAD" || status < 200 || status >= 300
        ? Buffer.alloc(0) : await readFile(bodyPath);
      return makeResponse({ body, headers, status, url: effectiveUrl });
    } catch (error) {
      lastError = error;
      if (error?.code !== "ENOENT") break;
    } finally {
      await Promise.all([
        rm(headerPath, { force: true }),
        rm(bodyPath, { force: true }),
      ]);
    }
  }

  if (lastError?.code === "ENOENT") {
    throw new ManualFetchError("curl is unavailable in this environment.", {
      cause: lastError,
    });
  }
  throw new ManualFetchError(`${method} ${url} could not be fetched.`, {
    cause: lastError,
  });
};

const requestManualWithFetch = async (url, { method, timeoutMs, conditional }) => {
  if (typeof fetch !== "function") {
    throw new ManualFetchError(
      "Native fetch is unavailable in this Node runtime."
    );
  }

  return withTimeout(
    async (signal) => {
      const response = await fetch(url, {
        method,
        headers: { "User-Agent": USER_AGENT, ...(conditional ? Object.fromEntries([conditional]) : {}) },
        signal,
      });
      // A received HTTP status is authoritative. Do not turn an HTTP error
      // into a transport failure by reading an unused error body.
      if (!response.ok || method === "HEAD") {
        await response.body?.cancel().catch(() => {});
        return makeResponse({
          body: Buffer.alloc(0), headers: response.headers,
          status: response.status, url: response.url,
        });
      }
      // Fetch resolves at headers; keep the deadline active through the body.
      return makeResponse({
        body: Buffer.from(await response.arrayBuffer()),
        headers: response.headers,
        status: response.status,
        url: response.url,
      });
    },
    timeoutMs
  );
};

const requestManual = async (url, { cacheDir, method, timeoutMs, conditional }) => {
  const curl = () => requestManualWithCurl(url, { cacheDir, method, timeoutMs, conditional });
  const native = () => requestManualWithFetch(url, { method, timeoutMs, conditional });
  // Do not try a connection that can bypass a configured proxy.
  const transports = proxyConfigured() || typeof fetch !== "function" ? [curl] : [native, curl];
  let lastError;
  for (const transport of transports) {
    let response;
    try {
      response = await transport();
    } catch (error) {
      lastError = error;
      continue;
    }
    if (!response.ok && !(conditional && response.status === 304)) {
      throw new ManualFetchError(`${method} ${url} failed with HTTP ${response.status}.`, {
        kind: "http",
      });
    }
    return response;
  }

  throw new ManualFetchError(`${method} ${url} could not be fetched.`, {
    cause: lastError,
    kind: "transport",
  });
};

const readHeaderSha = (response) => {
  const value = response.headers.get(HASH_HEADER);
  if (!value || !/^[a-f0-9]{64}$/i.test(value)) {
    throw new ManualFetchError(`Manual response is missing ${HASH_HEADER}.`);
  }
  return value.toLowerCase();
};

const nearestExistingParent = async (target) => {
  let current = target;
  while (true) {
    try {
      const info = await stat(current);
      return info.isDirectory() ? current : null;
    } catch (error) {
      if (error?.code !== "ENOENT") return null;
    }

    const parent = path.dirname(current);
    if (parent === current) return null;
    current = parent;
  }
};

const usableCacheDir = async (cacheDir) => {
  if (!cacheDir) return null;
  const resolved = path.resolve(cacheDir);

  try {
    const info = await stat(resolved);
    if (!info.isDirectory()) return null;
  } catch (error) {
    if (error?.code !== "ENOENT") return null;
  }

  const parent = await nearestExistingParent(resolved);
  if (!parent) return null;

  try {
    await access(parent, fsConstants.W_OK | fsConstants.X_OK);
  } catch {
    return null;
  }

  return resolved;
};

const defaultCacheDirCandidates = () => {
  const candidates = [];
  const seen = new Set();
  const pushCandidate = (candidate) => {
    if (!candidate || seen.has(candidate)) return;
    seen.add(candidate);
    candidates.push(candidate);
  };

  [process.env.TMPDIR, process.env.TEMP, process.env.TMP].forEach((baseDir) => {
    if (baseDir) {
      pushCandidate(path.join(baseDir, DEFAULT_CACHE_DIR_NAME));
    }
  });

  if (process.platform !== "win32") {
    pushCandidate(`/private/tmp/${DEFAULT_CACHE_DIR_NAME}`);
    pushCandidate(`/tmp/${DEFAULT_CACHE_DIR_NAME}`);
  }

  return candidates;
};

const resolveCacheDir = async (cacheDir) => {
  if (cacheDir) {
    return usableCacheDir(cacheDir);
  }

  for (const candidate of defaultCacheDirCandidates()) {
    const usable = await usableCacheDir(candidate);
    if (usable) return usable;
  }

  return null;
};

const MANUAL_GENERATION = /^manual-v2-[a-f0-9]{64}(?:-[a-f0-9-]{36})?$/;
const generationName = (sha) => `manual-v2-${sha}`;
const generationPaths = (cacheDir, generation) => {
  const directory = path.join(cacheDir, generation);
  return {
    directory,
    manualPath: path.join(directory, CACHE_FILE_NAME),
    outlinePath: path.join(directory, OUTLINE_FILE_NAME),
  };
};

const manualLines = (manual) => {
  const lines = manual.replace(/\r\n/g, "\n").split("\n");
  if (lines[lines.length - 1] === "") lines.pop();
  return lines;
};

const sectionTitle = (rawTitle) =>
  rawTitle.replace(/\s+#+\s*$/, "").replace(/\s+/g, " ").trim();

const buildOutline = (manual) => {
  const lines = manualLines(manual);
  const headings = [];
  let fence = null;
  const openHeadings = [];

  lines.forEach((line, index) => {
    if (fence) {
      const closing = /^ {0,3}(`{3,}|~{3,})[ \t]*$/.exec(line);
      if (closing && closing[1][0] === fence[0] && closing[1].length >= fence.length) {
        fence = null;
      }
      return;
    }
    const opening = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (opening && (opening[1][0] === "~" || !opening[2].includes("`"))) {
      fence = opening[1];
      return;
    }

    const match = /^ {0,3}(#{1,6})[ \t]+(.+?)[ \t]*$/.exec(line);
    if (!match) return;
    const level = match[1].length;
    while (openHeadings.at(-1)?.level >= level) {
      openHeadings.pop().endLine = index;
    }
    if (level === 2 || level === 3) {
      const heading = {
        level, title: sectionTitle(match[2]),
        startLine: index + 1, endLine: lines.length,
      };
      headings.push(heading);
      openHeadings.push(heading);
    }
  });

  if (headings.length === 0) {
    return {
      headingCount: 0,
      lineCount: lines.length,
      text: "No markdown headings found.",
    };
  }

  const minLevel = headings.reduce((min, heading) => Math.min(min, heading.level), 3);
  return {
    headingCount: headings.length,
    lineCount: lines.length,
    text: headings
      .map((heading) => {
        const indent = "  ".repeat(heading.level - minLevel);
        return `${indent}- ${heading.title} (lines ${heading.startLine}-${heading.endLine})`;
      })
      .join("\n"),
  };
};

const outlineMarkdown = (outline) => `# Codex Manual Outline\n\n${outline.text}\n`;

const manualStatusLine = (status) =>
  status.cacheStatus === "hit"
    ? "Manual status: local manual was already current."
    : "Manual status: local manual was updated.";

const formatResult = ({ status, outlineText }) =>
  [
    `Manual path: ${status.manualPath}`,
    `Outline path: ${status.outlinePath}`,
    manualStatusLine(status),
    "",
    outlineText,
  ].join("\n");

const readCachedManual = async (cacheDir, expectedSha256, generation) => {
  const candidate = generation
    ? generationPaths(cacheDir, generation).manualPath
    : path.join(cacheDir, CACHE_FILE_NAME); // Reuse bytes from a legacy cache.
  try {
    const manual = await readFile(candidate);
    return sha256(manual) === expectedSha256 ? manual : null;
  } catch {
    return null;
  }
};

// Once a generation is visible it is never rewritten: returned paths continue
// to name the exact manual and outline that were verified together.
const publishGeneration = async (cacheDir, sha, manual, outlineText, preferred) => {
  let generation = preferred ?? generationName(sha);
  const matches = async (candidate) => {
    const cached = await readCachedManual(cacheDir, sha, candidate);
    if (cached === null) return false;
    try {
      const outline = await readFile(generationPaths(cacheDir, candidate).outlinePath, "utf8");
      return outline === outlineText;
    } catch {
      return false;
    }
  };
  if (await matches(generation)) return generation;
  const staged = await mkdtemp(path.join(cacheDir, ".manual-stage-"));
  try {
    await writeFile(path.join(staged, CACHE_FILE_NAME), manual);
    await writeFile(path.join(staged, OUTLINE_FILE_NAME), outlineText, "utf8");
    try {
      await rename(staged, generationPaths(cacheDir, generation).directory);
    } catch (error) {
      if (await matches(generation)) return generation;
      // A damaged generation is left untouched for any prior users of its paths.
      if (!["EEXIST", "ENOTEMPTY", "EPERM", "EISDIR", "ENOTDIR"].includes(error.code)) throw error;
      generation = `${generationName(sha)}-${randomUUID()}`;
      await rename(staged, generationPaths(cacheDir, generation).directory);
    }
    return generation;
  } finally {
    await rm(staged, { recursive: true, force: true }).catch(() => {});
  }
};

const validatorPath = (cacheDir) => path.join(cacheDir, VALIDATOR_FILE_NAME);
const conditionalHeader = ({ etag, lastModified }) => {
  if (typeof etag === "string" && /^(W\/)?"[!\x23-\x7e\x80-\xff]*"$/.test(etag)) {
    return ["If-None-Match", etag];
  }
  const timestamp = Date.parse(lastModified);
  return Number.isFinite(timestamp) && new Date(timestamp).toUTCString() === lastModified
    ? ["If-Modified-Since", lastModified] : null;
};

const readValidator = async (cacheDir, url) => {
  try {
    const record = JSON.parse(await readFile(validatorPath(cacheDir), "utf8"));
    return record.url === url && typeof record.effectiveUrl === "string" &&
      /^[a-f0-9]{64}$/.test(record.sha) &&
      (!record.generation || (MANUAL_GENERATION.test(record.generation) &&
        record.generation.startsWith(generationName(record.sha)))) &&
      conditionalHeader(record) ? record : null;
  } catch {
    return null;
  }
};

const mayStoreValidator = (response, prior) => {
  const policy = (response.headers.get("cache-control") ?? (prior ? "public" : "")).split(",")
    .map((part) => part.trim().split("=")[0].toLowerCase());
  const vary = (response.headers.get("vary") ?? "").split(",")
    .map((part) => part.trim().toLowerCase());
  return policy.includes("public") && !policy.includes("private") &&
    !policy.includes("no-store") && !response.headers.get("set-cookie") &&
    vary.every((name) => !name || name === "accept");
};

const updateValidator = async (cacheDir, url, response, sha, generation, outline, prior) => {
  const target = validatorPath(cacheDir);
  const record = {
    url, effectiveUrl: response.url, sha, generation,
    etag: response.headers.get("etag") ?? prior?.etag ?? null,
    lastModified: response.headers.get("last-modified") ?? prior?.lastModified ?? null,
    outlineSha: sha256(outline.text), lineCount: outline.lineCount,
    headingCount: outline.headingCount,
  };
  if (!response.url || !mayStoreValidator(response, response.status === 304 ? prior : null) || !conditionalHeader(record)) {
    await rm(target, { force: true }).catch(() => {});
    return;
  }
  const next = JSON.stringify(record);
  if (prior && JSON.stringify(prior) === next) return;
  const tmp = tempFilePath(cacheDir, ".validators.tmp");
  try {
    await writeFile(tmp, next, "utf8");
    await rename(tmp, target);
  } catch {
    await rm(tmp, { force: true }).catch(() => {});
  }
};

const readValidatedOutline = async (cacheDir, prior) => {
  try {
    if (!prior.generation) return null;
    const file = await readFile(generationPaths(cacheDir, prior.generation).outlinePath, "utf8");
    const text = file.slice("# Codex Manual Outline\n\n".length, -1);
    if (file !== outlineMarkdown({text}) || sha256(text) !== prior.outlineSha ||
        !Number.isSafeInteger(prior.lineCount) || prior.lineCount < 1 ||
        !Number.isSafeInteger(prior.headingCount) || prior.headingCount < 0) return null;
    return { text, lineCount: prior.lineCount, headingCount: prior.headingCount };
  } catch {
    return null;
  }
};

const revalidateManual = async (cacheDir, url, timeoutMs, prior) => {
  if (!prior) return null;
  const cached = await readCachedManual(cacheDir, prior.sha, prior.generation);
  if (cached === null) return null;
  const conditional = conditionalHeader(prior);
  const response = await requestManual(url, {
    cacheDir, method: "GET", timeoutMs, conditional,
  }).catch((error) => {
    if (error.kind === "http") throw error;
    return null;
  });
  if (!response || response.url !== prior.effectiveUrl) return null;

  if (response.status === 304) {
    const etag = response.headers.get("etag");
    const hash = response.headers.get(HASH_HEADER);
    if ((conditional[0] === "If-None-Match" && etag &&
        etag.replace(/^W\//, "") !== prior.etag.replace(/^W\//, "")) ||
        (hash && hash.toLowerCase() !== prior.sha)) return null;
    return { response, expectedSha256: prior.sha, manualText: cached,
      cacheStatus: "hit", prior };
  }
  if (response.status !== 200) return null;
  const expectedSha256 = readHeaderSha(response);
  if (expectedSha256 === prior.sha) {
    const body = await response.bytes();
    if (sha256(body) !== expectedSha256) return null;
    return { response, expectedSha256, manualText: cached, cacheStatus: "hit" };
  }
  return { response, expectedSha256, manualText: await response.bytes(),
    cacheStatus: "updated" };
};

const fetchCodexManual = async ({
  manualUrl = DEFAULT_MANUAL_URL,
  cacheDir,
  timeoutMs = 30000,
} = {}) => {
  const resolvedCacheDir = await resolveCacheDir(cacheDir);
  if (!resolvedCacheDir) {
    throw new ManualFetchError(
      "Manual cache directory is unavailable; pass --cache-dir to override or use OpenAI Docs MCP fallback.",
      { kind: "cache" }
    );
  }
  await mkdir(resolvedCacheDir, { recursive: true });

  const options = { cacheDir: resolvedCacheDir, timeoutMs };
  const previous = await readValidator(resolvedCacheDir, manualUrl);
  let retrieved = await revalidateManual(resolvedCacheDir, manualUrl, timeoutMs, previous);

  if (!retrieved) {
    const headResponse = await requestManual(manualUrl, { ...options, method: "HEAD" });
    const expectedSha256 = readHeaderSha(headResponse);
    const cached = await readCachedManual(resolvedCacheDir, expectedSha256, generationName(expectedSha256))
      ?? await readCachedManual(resolvedCacheDir, expectedSha256);
    if (cached !== null) {
      retrieved = { response: headResponse, expectedSha256, manualText: cached, cacheStatus: "hit" };
    } else {
      const response = await requestManual(manualUrl, { ...options, method: "GET" });
      if (readHeaderSha(response) !== expectedSha256) {
        throw new ManualFetchError(`${HASH_HEADER} changed between HEAD and GET for ${manualUrl}.`);
      }
      retrieved = { response, expectedSha256, manualText: await response.bytes(), cacheStatus: "updated" };
    }
  }

  const { response, expectedSha256, manualText, cacheStatus, prior } = retrieved;
  // A hit already hashed the local bytes; a complete download must be verified
  // before it can replace either the local manual or its derived outline.
  const actualSha256 = cacheStatus === "hit" ? expectedSha256 : sha256(manualText);
  if (actualSha256 !== expectedSha256) {
    throw new ManualFetchError(`${HASH_HEADER} did not match the fetched manual body for ${manualUrl}.`);
  }
  const validated = prior ? await readValidatedOutline(resolvedCacheDir, prior) : null;
  const outline = validated ?? buildOutline(new TextDecoder("utf-8", { fatal: true }).decode(manualText));
  const outlineText = outlineMarkdown(outline);
  const generation = validated ? prior.generation : await publishGeneration(
    resolvedCacheDir, expectedSha256, manualText, outlineText, prior?.generation,
  );
  await updateValidator(resolvedCacheDir, manualUrl, response, expectedSha256, generation, outline, prior);

  const { manualPath, outlinePath } = generationPaths(resolvedCacheDir, generation);
  const checkedAt = new Date().toISOString();
  const manualHashMatches = true;

  return {
    outlineText,
    status: {
      manualUrl,
      headerSha256: expectedSha256,
      fetchedManualSha256: actualSha256,
      manualHashMatches,
      cacheStatus,
      cacheDir: resolvedCacheDir,
      manualPath,
      outlinePath,
      checkedAt,
      lineCount: outline.lineCount,
      headingCount: outline.headingCount,
    },
  };
};

const parseArgs = (argv) => {
  const args = {
    manualUrl: DEFAULT_MANUAL_URL,
    cacheDir: undefined,
    timeoutMs: 30000,
    statusJson: false,
  };

  function operand(index) {
    const value = argv[index + 1];
    if (!value || value.startsWith("--")) {
      throw new ManualFetchError(`${argv[index]} requires a value.`);
    }
    return value;
  }

  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    if (arg === "--manual-url") {
      args.manualUrl = operand(index++);
    } else if (arg === "--cache-dir") {
      args.cacheDir = operand(index++);
    } else if (arg === "--timeout-ms") {
      args.timeoutMs = Number(operand(index++));
    } else if (arg === "--status-json") {
      args.statusJson = true;
    } else {
      throw new ManualFetchError(`Unknown argument: ${arg}`);
    }
  }

  if (!args.manualUrl) {
    throw new ManualFetchError("--manual-url cannot be empty.");
  }
  if (!Number.isFinite(args.timeoutMs) || args.timeoutMs <= 0) {
    throw new ManualFetchError("--timeout-ms must be a positive number.");
  }

  return args;
};

const main = async () => {
  const args = parseArgs(process.argv.slice(2));
  const { outlineText, status } = await fetchCodexManual(args);

  process.stdout.write(formatResult({ status, outlineText }));

  if (args.statusJson) {
    console.error(JSON.stringify(status));
  }
};

const envProxyHint = (error) => {
  if (error?.kind === "cache" || ["EACCES", "EPERM", "EROFS", "ENOSPC", "ENOENT"].includes(error?.code)) {
    return "Hint: choose an available, writable --cache-dir (on Windows, under %TEMP% or %TMP%).";
  }
  if (error?.kind !== "transport") return null;
  if (proxyConfigured()) {
    return "Hint: proxy env vars are present. This helper prefers `curl` in proxied sessions; if requests still fail, verify `curl` is installed and the proxy configuration is valid.";
  }
  if (typeof fetch !== "function") {
    return "Hint: native fetch is unavailable in this Node runtime. Install `curl` or use a newer Node version to fetch the manual.";
  }
  return null;
};

const formatErrorDetails = (error) => {
  const details = inspect(error, {
    breakLength: 120,
    colors: false,
    compact: false,
    depth: 8,
  });
  if (!error?.cause) {
    return details;
  }

  return `${details}\n\nCause:\n${inspect(error.cause, {
    breakLength: 120,
    colors: false,
    compact: false,
    depth: 8,
  })}`;
};

const isCliEntrypoint = () => {
  const entrypoint = process.argv[1];
  if (!entrypoint) {
    return false;
  }

  try {
    return pathToFileURL(realpathSync(entrypoint)).href ===
      pathToFileURL(realpathSync(new URL(import.meta.url))).href;
  } catch {
    return false;
  }
};

if (isCliEntrypoint()) {
  main().catch((error) => {
    console.error(`Error: ${error.message}`);
    const hint = envProxyHint(error);
    if (hint) {
      console.error(hint);
    }
    console.error("");
    console.error("Details:");
    console.error(formatErrorDetails(error));
    process.exitCode = 1;
  });
}

export { DEFAULT_MANUAL_URL, fetchCodexManual };
