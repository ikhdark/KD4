#!/usr/bin/env node

const { execFile } = require("node:child_process");
const fs = require("node:fs/promises");
const path = require("node:path");
const { promisify } = require("node:util");

const DEFAULT_URL =
  "https://developers.openai.com/api/docs/guides/latest-model.md";
const DEFAULT_BASE_URL = "https://developers.openai.com";
const NETWORK_TIMEOUT_MS = 15_000;
const MAX_NETWORK_BYTES = 4 * 1024 * 1024;
const REQUIRED_FIELDS = ["model", "migrationGuide", "promptingGuide"];
const execFileAsync = promisify(execFile);

function parseArgs(argv) {
  const args = {
    source: process.env.LATEST_MODEL_URL || DEFAULT_URL,
    baseUrl: process.env.LATEST_MODEL_BASE_URL || DEFAULT_BASE_URL,
  };
  for (let i = 2; i < argv.length; i += 2) {
    const option = argv[i];
    const key = option === "--base-url" ? "baseUrl"
      : option === "--source" || option === "--url" ? "source" : null;
    if (key === null) {
      throw new Error(`unknown option ${option}; use --source <path-or-url> [--base-url <url>]`);
    }
    const value = argv[i + 1];
    if (!value?.trim() || value.startsWith("--")) {
      throw new Error(`${option} requires a value`);
    }
    args[key] = value;
  }
  args.baseUrl = httpUrl(args.baseUrl, "--base-url");
  return args;
}

function httpUrl(value, label, base) {
  const url = new URL(value, base);
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error(`${label} must be an HTTP or HTTPS URL`);
  }
  return url;
}

async function readSource(source) {
  if (/^file:\/\//i.test(source)) {
    return fs.readFile(new URL(source), "utf8");
  }
  if (!/^https?:\/\//i.test(source)) {
    return fs.readFile(path.resolve(source), "utf8");
  }

  const url = httpUrl(source, "--source");
  const env = { ...process.env };
  let proxyConfigured = false;
  for (const key of ["http_proxy", "https_proxy", "all_proxy", "no_proxy"]) {
    const upper = key.toUpperCase();
    const value = env[key] ?? env[upper];
    delete env[upper];
    if (value !== undefined) {
      env[key] = value;
      if (key !== "no_proxy" && value) proxyConfigured = true;
    }
  }
  // Curl honors proxy bypass and protocol-specific environment settings.
  // Do not silently fall back to a direct request if configured proxy transport fails.
  if (proxyConfigured || typeof fetch !== "function") {
    try {
      const { stdout } = await execFileAsync("curl", [
        "--disable", "--silent", "--show-error", "--fail", "--location",
        "--proto", "=http,https", "--proto-redir", "=http,https",
        "--max-time", String(NETWORK_TIMEOUT_MS / 1_000),
        "--max-filesize", String(MAX_NETWORK_BYTES),
        "--header", "Accept: text/markdown,text/plain,*/*",
        "--url", url.href,
      ], {
        env, timeout: NETWORK_TIMEOUT_MS, maxBuffer: MAX_NETWORK_BYTES, windowsHide: true,
      });
      return stdout;
    } catch (error) {
      const reason = error.code === "ENOENT" ? "curl is not installed"
        : error.killed || error.code === 28 ? "request deadline exceeded"
        : `curl failed (${error.code ?? "unknown error"})`;
      throw new Error(`failed to fetch latest model metadata: ${reason}`);
    }
  }
  const response = await fetch(url, {
    headers: { accept: "text/markdown,text/plain,*/*" },
    signal: AbortSignal.timeout(NETWORK_TIMEOUT_MS),
  });
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error(`failed to fetch latest model metadata: HTTP ${response.status}`);
  }

  const decoder = new TextDecoder();
  let bytes = 0;
  let content = "";
  for await (const chunk of response.body ?? []) {
    bytes += chunk.byteLength;
    if (bytes > MAX_NETWORK_BYTES) {
      throw new Error("latest model metadata exceeds the response size limit");
    }
    content += decoder.decode(chunk, { stream: true });
  }
  return content + decoder.decode();
}

function parseScalar(raw) {
  const value = raw.trim();
  // Support a documented scalar subset, and reject structures, ambiguous
  // implicit values, and unsupported escapes instead of guessing at YAML.
  if (value.startsWith("'")) {
    const quoted = /^'((?:[^']|'')*)'(?:[ \t]+#.*)?$/.exec(value);
    if (quoted) return quoted[1].replace(/''/g, "'");
  } else if (value.startsWith('"')) {
    const quoted = /^("(?:[^"\\]|\\.)*")(?:[ \t]+#.*)?$/.exec(value);
    if (quoted) return JSON.parse(quoted[1]);
  } else {
    let comment = 0;
    while ((comment = value.indexOf("#", comment)) >= 0) {
      if (comment === 0 || value[comment - 1] === " " || value[comment - 1] === "\t") break;
      comment += 1;
    }
    const plain = (comment < 0 ? value : value.slice(0, comment)).trimEnd();
    if (
      plain && !/^(?:[-?:](?:\s|$)|[!&*{}\[\],#|>@`%])/.test(plain)
      && !/:($|[ \t])/.test(plain)
      && !/^(?:null|true|false|yes|no|on|off|~|[+-]?(?:\d|\.\d)[\d_.eE+-]*|[+-]?\.(?:inf|nan))$/i.test(plain)
    ) {
      return plain;
    }
  }
  throw new Error("latestModelInfo fields must be nonempty string scalars");
}

function parseFields(lines) {
  const fields = Object.create(null);
  let indent;
  for (const line of lines) {
    if (/^\s*(?:#.*)?$/.test(line)) continue;
    const match = /^( *)([A-Za-z][A-Za-z0-9_-]*):(?:[ \t]+|$)(.*)$/.exec(line);
    if (!match || (indent !== undefined && match[1].length !== indent)) {
      throw new Error("latestModelInfo must be a single consistently indented scalar mapping");
    }
    indent ??= match[1].length;
    const [, , key, value] = match;
    if (Object.hasOwn(fields, key)) throw new Error(`duplicate latestModelInfo field: ${key}`);
    fields[key] = parseScalar(value);
  }
  return fields;
}

function extractLatestModelInfo(markdown) {
  const lines = markdown.replace(/^\uFEFF/, "").split(/\r?\n/);
  const blocks = [];
  let i = 0;
  if (/^---[ \t]*$/.test(lines[0])) {
    const end = lines.findIndex((line, index) => index > 0 && /^(?:---|\.\.\.)[ \t]*$/.test(line));
    if (end < 0) throw new Error("unclosed YAML frontmatter");
    for (i = 1; i < end; i += 1) {
      if (!/^latestModelInfo:[ \t]*(?:#.*)?$/.test(lines[i])) continue;
      const start = i + 1;
      while (i + 1 < end && /^(?:[ \t]+|$|#)/.test(lines[i + 1])) i += 1;
      const body = lines.slice(start, i + 1);
      if (!body.some((line) => /^ +[A-Za-z]/.test(line))) {
        throw new Error("latestModelInfo frontmatter must be an indented mapping");
      }
      blocks.push(parseFields(body));
    }
    i = end + 1;
  }

  let fence;
  for (; i < lines.length; i += 1) {
    const line = lines[i];
    const delimiter = /^ {0,3}(`{3,}|~{3,})(.*)$/.exec(line);
    if (fence) {
      if (delimiter && delimiter[1][0] === fence[0] && delimiter[1].length >= fence.length
          && !delimiter[2].trim()) fence = undefined;
      continue;
    }
    if (delimiter && (delimiter[1][0] === "~" || !delimiter[2].includes("`"))) {
      fence = delimiter[1];
      continue;
    }
    if (!/^ {0,3}<!--[ \t]*latestModelInfo[ \t]*$/.test(line)) continue;
    const start = i + 1;
    for (i = start; i < lines.length && !lines[i].includes("-->"); i += 1) {}
    if (i === lines.length) throw new Error("unclosed latestModelInfo comment");
    const suffix = lines[i].slice(0, lines[i].indexOf("-->"));
    blocks.push(parseFields([...lines.slice(start, i), suffix]));
  }
  if (!blocks.length) return undefined;
  const [first] = blocks;
  if (blocks.some((block) => REQUIRED_FIELDS.some((key) => block[key] !== first[key]))) {
    throw new Error("conflicting latestModelInfo blocks");
  }
  return first;
}

function normalizeInfo(info, baseUrl) {
  const values = REQUIRED_FIELDS.map((key) => info[key]?.trim());
  if (values.some((value) => !value)) {
    throw new Error("latestModelInfo must include model, migrationGuide, and promptingGuide");
  }
  const [model, migrationGuide, promptingGuide] = values;
  return {
    model,
    modelSlug: model.replace(/\./g, "p"),
    migrationGuideUrl: httpUrl(migrationGuide, "migrationGuide", baseUrl).href,
    promptingGuideUrl: httpUrl(promptingGuide, "promptingGuide", baseUrl).href,
  };
}

async function main() {
  const { source, baseUrl } = parseArgs(process.argv);
  const markdown = await readSource(source);
  const info = extractLatestModelInfo(markdown);
  if (!info) throw new Error(`latestModelInfo block not found in ${source}`);
  process.stdout.write(`${JSON.stringify(normalizeInfo(info, baseUrl), null, 2)}\n`);
}

main().catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
