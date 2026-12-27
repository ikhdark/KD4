// Normalize search requests and bind paged results to guarded source identities.
const __codex_search_inventory_limit = 128;
const searchPartitionHint = "partition the original scope into bounded path/glob searches preserving matching, path eligibility and the required result mode; report any uncovered scope.";
const searchCaptureRecovery = "Recover retained bytes from their owner-issued recipes when present; capture does not establish complete search coverage. Do not automatically replay the search. " +
  "For outstanding required results that can be acquired, " + searchPartitionHint +
  " Use files or count instead of line output only for files-only or totals-only requirements.";

function __codex_search_failure(cause, operation, options, evidence = {}) {
  const failure = cause?.tool_failure;
  const wrap = message => Object.assign(new Error(message, { cause }), {
    ...(failure === undefined ? {} : { tool_failure: failure }), evidence,
  });
  evidence.cause = cause;
  if (failure?.dispatch_state === ToolDispatchState.NotAdmitted)
    return wrap(`${operation} not dispatched: ${failure.message}`);

  // Match the native capture envelope, not one failure reason. Exact retained
  // bytes (whole streams or prefixes) are not proof of a complete search.
  const capture = failure?.details;
  if (capture?.search_backend === "native_file_search" &&
      typeof capture.capture_failure === "string" && Array.isArray(capture.captures)) {
    evidence.result = capture;
    evidence.coverage = { ...capture.coverage, scope: __codex_search_scope(options, capture) };
    evidence.delivery = capture.delivery;
    evidence.recovery = capture.captures;
    return wrap(`${operation}: ${failure.message}. ${searchCaptureRecovery}`);
  }
  return wrap(`${operation} could not run rg (ripgrep): ${cause?.message ?? cause}`);
}
const {FreshnessStatus, FreshnessReason} = statuses;
// rg already accepts literal path operands and directly matched dotfiles.
// A glob like .github/** does not match the directory itself, so traversal
// stops before reaching its files. Never whitelist the directory: that would
// also override ignore rules. --hidden is global, so require every inclusion
// to name the same number of dot components, including a literal dot directory.
function __codex_search_visibility(globs, hidden) {
  const standard = { glob: globs, hidden: hidden ?? false };
  if (hidden !== undefined) return standard;
  let depth = 0;
  for (const glob of globs) {
    if (glob.startsWith("!")) continue;
    if (glob.startsWith("#") || /[\\{}\[\]]/.test(glob)) return standard;
    const parts = glob.split("/");
    const dots = parts.filter(part => part.startsWith(".") && part !== "." && part !== "..");
    if (!dots.length || dots.some(part => /[*?]/.test(part) || /^\.git$/i.test(part)) ||
        (dots.length === 1 && dots[0] === parts.at(-1)) ||
        (depth && dots.length !== depth)) return standard;
    depth = dots.length;
  }
  if (!depth) return standard;
  // Keep unrequested dot ancestors, nested dotfiles and repository metadata
  // out of wildcard matches. Bind the effective filters to scope and cursors.
  return { hidden: true, glob: [...globs, "!.git", "!" + "**/.*/".repeat(depth) + "**/.*"] };
}
// Intended scope comes from the existing launch/path owner, never match paths.
// Missing old-host provenance remains unknown, including on empty searches.
const __codex_search_scope = (options, result) => {
  const receipt = result?.environment_receipt;
  const environment = [...(receipt?.roots ?? []), ...(receipt?.shared_instance_references ?? [])]
    .map(root => root.environment).find(env => Array.isArray(env?.search_roots)) ??
    (Array.isArray(receipt?.unobserved_launch_environment?.search_roots)
      ? receipt.unobserved_launch_environment : undefined);
  const paths = typeof options.path === "string" ? [options.path] : options.path ?? ["."];
  const globs = typeof options.glob === "string" ? [options.glob] : options.glob ?? [];
  const roots = environment?.search_roots ?? paths.map(requested => ({ requested, resolved: null,
    error: "launch_scope_unavailable" }));
  return { kind: "intended", paths: [...paths], globs: [...globs],
    environment_id: environment?.environment_id ?? null, cwd: environment?.cwd ?? null,
    resolved_roots: roots, resolution: "lexical_not_canonical_or_access_verified",
    resolution_complete: !!environment && roots.every(root => typeof root.resolved === "string"),
    filters: { include: globs.filter(glob => !glob.startsWith("!")),
      exclude: globs.filter(glob => glob.startsWith("!")), precedence: "ordered_ripgrep_globs" },
    hidden: options.hidden ?? false, no_ignore: options.no_ignore ?? false, binary: "text",
    policies: { hidden: options.hidden ? "included" : "ripgrep_default; explicit_paths_or_globs_can_override",
      ignored: options.no_ignore ? "ignore_files_disabled; globs_still_apply"
        : "ripgrep_default_ignore_files; explicit_paths_or_globs_can_override",
      symlinks: "ripgrep_default_no_follow", configuration: "--no-config" },
    limits: { max_depth: null, max_directories: null,
      max_matches_per_file: options.page_size !== undefined ? null : options.lines ? options.max_per_file ?? 10 : null,
      page_size: options.page_size ?? null, inventory_files: options.page_size !== undefined ? __codex_search_inventory_limit : null,
      diagnostic_lines: 20, exact_capture: "bounded_by_native_file_search" } };
};

// Key rg records by the launch owner's lexical roots, without changing rg argv,
// proving physical file identity, or folding case on case-sensitive directories.
const __codex_search_path_key = scope => {
  const windows = scope.resolved_roots.some(({ resolved }) =>
    /^(?:[a-z]:[\\/]|\\\\)/i.test(resolved ?? ""));
  const spelling = path => (windows ? path.replaceAll("\\", "/") : path).replace(/^(\.\/)+/, "");
  const relative = path => !path.startsWith("/") && !(windows && /^[a-z]:/i.test(path));
  const roots = scope.resolved_roots.flatMap(({ requested, resolved }) => {
    if (typeof resolved !== "string" || typeof requested !== "string") return [];
    const path = spelling(requested);
    // On POSIX, a symlink followed by ".." is not a lexical parent.
    if (!relative(path) || (!windows && path.split("/").includes(".."))) return [];
    const from = path.replace(/\/+$/, "") || ".";
    return [{ from, to: spelling(resolved), prefix: from + "/" }];
  }).sort((a, b) => (b.from === "." ? 0 : b.from.length) - (a.from === "." ? 0 : a.from.length));
  return file => {
    const path = spelling(file);
    if (!relative(path)) return path;
    const root = roots.find(({ from, prefix }) =>
      from === "." || path === from || path.startsWith(prefix));
    if (!root) return path;
    const tail = root.from === "." ? path : path.slice(root.prefix.length).replace(/^\/+/, "");
    return tail ? root.to.replace(/\/+$/, "") + "/" + tail : root.to;
  };
};

// Extend the existing rg helper, session store and guarded checksum owners.
// State is immutable after admission: concurrent/repeated cursors select the
// same page, without a shared advancing offset, detached tasks or new locks.
// Share effective matching settings with ordinary results and cursor refusals.
// Default only omitted values: null/non-booleans must never select another mode.
const __codex_search_semantics = (pattern, {
  fixed = Array.isArray(pattern), ignore_case = false, overlapping = false,
} = {}) => {
  for (const [name, value] of Object.entries({ fixed, ignore_case, overlapping }))
    if (typeof value !== "boolean") throw new TypeError(`${name} must be boolean`);
  if (Array.isArray(pattern) && !fixed)
    throw new TypeError("multi-pattern search supports fixed strings only");
  if (overlapping && !fixed) throw new TypeError("overlapping requires fixed strings");
  return { fixed, case_sensitive: !ignore_case,
    case_folding: !ignore_case ? "none" : fixed && (Array.isArray(pattern) || overlapping)
      ? "ascii" : "ripgrep_unicode" };
};
const SearchResult = Object.freeze({
  Files: "files", Count: "count", Lines: "lines", Context: "context",
  Enclosing: "enclosing", Excerpts: "excerpts",
});
const __codex_native_search = () => {
  const search = resolveNativeTool("inspect_files", "search");
  if (typeof search !== "function")
    throw new TypeError("search_files requires the admitted inspect_files/search operation; use read_file search selectors for known files");
  return search;
};
// At most `limit` calls in flight, each slot refilled when its call settles
// rather than when a fixed batch does. Results keep input order. After a
// rejection nothing new starts, every started call settles, and the
// lowest-index rejection is thrown: the one a fixed batch reported.
const __codex_bounded_in_order = async (items, limit, run) => {
  const results = new Array(items.length);
  let next = 0, failedAt = -1, failure;
  const worker = async () => {
    while (failedAt < 0 && next < items.length) {
      const index = next++;
      try {
        results[index] = await run(items[index]);
      } catch (reason) {
        if (failedAt < 0 || index < failedAt) { failedAt = index; failure = reason; }
      }
    }
  };
  const workers = [];
  for (let slot = 0; slot < limit && slot < items.length; ++slot) workers.push(worker());
  await Promise.all(workers);
  if (failedAt >= 0) throw failure;
  return results;
};
const __codex_paginate_search = (search, {integer, capped}) => {
  const legacyPrefix = "__search_files_v1_";
  const prefix = "__search_files_v2_";
  const continuation = (key, index) => `search-v2:${key}:${index}`;
  const ttl = 15 * 60 * 1000;
  const token = () => Math.random().toString(36).slice(2) + Math.random().toString(36).slice(2);
  const inventory = async (options) => {
    const nativeSearch = __codex_native_search();
    let result;
    try {
      result = await nativeSearch({ operation: "search", arguments: {
        paths: options.path, globs: options.glob,
        hidden: options.hidden, no_ignore: options.no_ignore, inventory: true,
      } });
    } catch (cause) {
      throw __codex_search_failure(cause, "search inventory", options);
    }
    if (![0, 1].includes(result?.exit_code) || result.streams_complete !== true ||
        typeof result.stdout !== "string" || result.stderr ||
        (result.stdout && !result.stdout.endsWith("\0"))) {
      const error = new Error("search inventory is incomplete");
      error.evidence = { result, scope: __codex_search_scope(options, result) };
      throw error;
    }
    const receipt = __codex_search_scope(options, result);
    const keyFor = __codex_search_path_key(receipt);
    const files = new Map();
    for (const path of result.stdout.split("\0").filter(Boolean)) {
      const key = keyFor(path), previous = files.get(key);
      if (previous === undefined || path < previous) files.set(key, path);
    }
    const paths = [...files.values()].sort();
    if (paths.length > __codex_search_inventory_limit) {
      const error = new Error(`paged search scope exceeds ${__codex_search_inventory_limit} files (${paths.length} eligible). For the requested paging, ${searchPartitionHint} Exhaust the pages in each partition.`);
      error.evidence = { scope: receipt, inventory_files: paths.length, inventory_limit: __codex_search_inventory_limit };
      throw error;
    }
    return { paths, receipt };
  };
  const identities = async (scope) => {
    const environment = scope.receipt.environment_id;
    if (scope.paths.length && (typeof environment !== "string" || !environment))
      throw new Error("search inventory owner unavailable");
    const acquire = async (path) => {
      const source = await capability("inspect_files")({ operation: "checksum", arguments: { path } });
      if (source.environment_id !== environment || typeof source.path !== "string" ||
          !/^[0-9a-f]{64}$/.test(source.sha256) || typeof source.source_identity !== "string")
        throw new Error("source identity unavailable");
      return { path: source.path, environment_id: source.environment_id, sha256: source.sha256,
        source_identity: source.source_identity, bytes_hashed: source.bytes_hashed };
    };
    return __codex_bounded_in_order(scope.paths, 8, acquire);
  };
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const identitiesMatch = async (scope, expected) => {
    // Keep the same guarded raw checksums and the same inventory sandwiches.
    // Batch only the dispatch, not the freshness decision or the observation time.
    const check = resolveNativeTool("inspect_files", "freshness");
    const environment = scope.receipt.environment_id;
    if (!Array.isArray(expected) || expected.length !== scope.paths.length) return false;
    if (expected.length < 2 || typeof check !== "function" || typeof environment !== "string")
      return same(await identities(scope), expected);
    if (!expected.every(source => source?.environment_id === environment)) return false;

    let matches = true;
    for (let offset = 0; offset < expected.length; offset += 32) {
      const sources = expected.slice(offset, offset + 32);
      // The new inventory supplies the paths. Stored identities are only
      // expectations, never authority to check a different file or environment.
      const checks = sources.map((source, index) => ({
        path: scope.paths[offset + index],
        source_sha256: source.sha256,
      }));
      const { results } = await check({ operation: "freshness", arguments: { checks } });
      if (!Array.isArray(results) || results.length !== checks.length)
        throw new Error("incomplete search source freshness batch");
      for (let index = 0; index < results.length; ++index) {
        const result = results[index], source = sources[index];
        if (result?.input_index !== index || result.path !== checks[index].path ||
            result.environment_id !== environment || result.source_sha256 !== source.sha256)
          throw new Error("search source freshness identity unavailable");
        if (result.status === FreshnessStatus.Unknown && result.reason === FreshnessReason.RepresentationUnavailable) {
          // Hashes here came from checksum_file, not a rendered snapshot.
          // This hash-only batch reports representation uncertainty only after
          // a raw mismatch. Do not let a later read erase that observation.
          matches = false;
        } else if (result.status === FreshnessStatus.Changed) {
          matches = false;
        } else if (result.status === FreshnessStatus.Matches && result.checked_sha256 === source.sha256 &&
            typeof result.source_identity === "string" && Number.isSafeInteger(result.bytes_hashed)) {
          matches = result.source_identity === source.source_identity &&
            result.bytes_hashed === source.bytes_hashed && matches;
        } else {
          throw new Error(`search source identity unavailable: ${result.reason ?? "unverified"}`);
        }
      }
    }
    return matches;
  };
  // The display owner decides what is routine; even a miss prints its receipt.
  const present = (result, contextLines) => {
    registerSearchProjection(result, contextLines);
    return result;
  };
  const fields = [
    "path", "glob", "ignore_case", "fixed", "hidden", "no_ignore", "lines", "max_per_file", "force_fresh",
    "hydrate", "enclosing", "context_lines", "max_hydrated_files", "preferred_paths", "count_only",
    "overlapping", "match_context", "page_size", "cursor",
  ];
  const booleanOptions = ["hidden", "no_ignore", "lines", "force_fresh", "hydrate", "enclosing", "count_only"];
  // Translate a single requested shape before hydration defaults or cursor
  // comparison. Keep the legacy request representation, including stored pages.
  const normalize = (input, context = false) => {
    if (!input || typeof input !== "object" || Array.isArray(input) ||
        Reflect.ownKeys(input).some(key => key !== "result" && !fields.includes(key) &&
          !(context && (key === "owners" || key === "consumers"))))
      throw new TypeError("search_files expects local search options; specify the root as { path: ... }");
    const { result } = input;
    // Copy by field so a non-enumerable scope cannot turn into a wider search.
    const options = Object.fromEntries(fields.map(name => [name, input[name]]));
    for (const name of booleanOptions)
      if (options[name] !== undefined && typeof options[name] !== "boolean")
        throw new TypeError(`${name} must be boolean`);
    if (options.match_context !== undefined) integer(options.match_context, 0, 1000, "match_context");
    if (options.max_per_file !== undefined) integer(options.max_per_file, 1, 1000, "max_per_file");
    if (options.context_lines !== undefined) integer(capped(options.context_lines, 20), 0, 20, "context_lines");
    if (options.max_hydrated_files !== undefined) integer(options.max_hydrated_files, 1, 32, "max_hydrated_files");
    if (context) {
      const { owners = [], consumers = [] } = input;
      if (!Array.isArray(owners) || !Array.isArray(consumers) || options.preferred_paths !== undefined)
        throw new TypeError("search_context takes owners and consumers instead of preferred_paths");
      const preferred = [...new Set([...owners, ...consumers])];
      if (preferred.length > 32 || preferred.some(path => typeof path !== "string" || !path))
        throw new TypeError("search_context requires at most 32 distinct, nonempty result paths");
      if (preferred.length && (options.hydrate === false || options.count_only === true))
        throw new TypeError("search_context preferences require hydration");
      if (preferred.length) options.preferred_paths = preferred;
    }
    const paged = options.page_size !== undefined || options.cursor !== undefined;
    if (result === undefined) {
      // A legacy limit names its only applicable output. Never infer a new
      // shape for totals or a continuation, or override an explicit opt-out.
      if (!options.count_only && options.cursor === undefined) {
        if (!paged && options.max_per_file !== undefined) options.lines ??= true;
        const priority = Array.isArray(options.preferred_paths) && options.preferred_paths.length > 0;
        const source = options.lines !== false &&
          (options.context_lines !== undefined || options.max_hydrated_files !== undefined);
        if (priority || (!options.match_context && (context || source))) options.hydrate ??= true;
      }
      return options;
    }
    for (const key of ["lines", "hydrate", "enclosing", "count_only"])
      if (options[key] !== undefined) throw new TypeError(`use result instead of ${key}, not both`);
    switch (result) {
      case SearchResult.Files:
        if (paged) throw new TypeError("paged searches require matching lines");
        break;
      case SearchResult.Count:
        options.count_only = true;
        break;
      case SearchResult.Lines:
        options.lines = true;
        options.hydrate = false; // Never inherit a hydrated cursor for an explicit lines request.
        break;
      case SearchResult.Context:
      case SearchResult.Enclosing:
        options.hydrate = true;
        options.enclosing = result === SearchResult.Enclosing;
        break;
      case SearchResult.Excerpts:
        if (options.match_context === undefined) options.match_context = 80;
        if (!options.match_context) throw new TypeError("excerpts require positive match_context");
        break;
      default:
        throw new TypeError(`search_files result must be one of ${Object.values(SearchResult).join(", ")}`);
    }
    if (result !== SearchResult.Excerpts && options.match_context !== undefined)
      throw new TypeError("match_context requires excerpts");
    if (!options.hydrate && (options.context_lines !== undefined ||
        options.max_hydrated_files !== undefined || options.preferred_paths !== undefined))
      throw new TypeError("context_lines, max_hydrated_files and preferred_paths require context or enclosing");
    if (options.max_per_file !== undefined && (paged || result === SearchResult.Count || result === SearchResult.Files))
      throw new TypeError("max_per_file requires unpaged matching lines");
    return options;
  };
  Object.defineProperty(globalThis, "search_context", {
    value: async function search_context(pattern, input = {}) {
      return dispatch(pattern, normalize(input, true));
    },
  });
  async function search_files(pattern, input = {}) {
    return dispatch(pattern, normalize(input));
  }
  async function dispatch(pattern, options) {
    const paged = options.page_size !== undefined || options.cursor !== undefined;
    const invalidScope = "invalid paged search paths or globs";
    const invalidGlob = paged ? invalidScope : "glob must be a nonempty string or at most 64 nonempty strings";
    const { glob = [] } = options;
    const input = typeof glob === "string" ? [glob] : glob;
    if (!Array.isArray(input) || input.length > 64) throw new TypeError(invalidGlob);
    // Inspect and dispatch the same bounded copy, even for accessor-backed globs.
    const globs = Array.from({ length: input.length }, (_, index) => input[index]);
    if (globs.some(value => typeof value !== "string" || !value)) throw new TypeError(invalidGlob);
    Object.assign(options, __codex_search_visibility(globs, options.hidden));
    if (!paged) return present(await search(pattern, options));
    if (options.path === null) throw new TypeError(invalidScope);
    const validPageSize = size => Number.isInteger(size) && size >= 1 && size <= 1000;
    if (options.page_size !== undefined && !validPageSize(options.page_size))
      throw new TypeError("page_size must be from 1 through 1000");
    if (options.count_only) throw new TypeError("count_only cannot paginate results");
    if (options.match_context) {
      const message = "match_context cannot paginate excerpts. For the requested excerpts, start an unpaged excerpt search with the same pattern and original scope; it is not a continuation of a prior traversal. " +
        "If capture limits prevent delivery, " + searchPartitionHint;
      throw new TypeError(message);
    }
    if (options.cursor !== undefined && typeof options.cursor !== "string")
      throw new TypeError("cursor must be an opaque search continuation string");
    const semantics = __codex_search_semantics(pattern, options);
    let currentScope;
    const incomplete = (pattern, reason, message) => ({
      pattern, semantics, files: [], file_count: 0, match_count: 0,
      success: false, complete: false, search_complete: false, continuation: null,
      coverage: { complete: false, lower_bound: true, consistent: false,
        scope: currentScope, scope_exhausted: null, result_limit_hit: null,
        read_errors: { present: null }, reasons: [reason] },
      delivery: { complete: false, truncated: false },
      pagination: { consistent: false, reason, count_scope: null },
      ...(message ? { errors: [message] } : {}),
    });
    // Copy the complete effective request before any native await, including
    // pattern identities and ordered globs. Later caller mutation cannot rebind it.
    const request = JSON.parse(reparsedJson({ pattern, options: {
      path: typeof (options.path ?? ".") === "string" ? [options.path ?? "."] : options.path,
      glob: options.glob,
      ignore_case: !semantics.case_sensitive, fixed: semantics.fixed,
      hidden: options.hidden, no_ignore: options.no_ignore ?? false,
      lines: true, max_per_file: options.max_per_file ?? 10,
      force_fresh: true,
      hydrate: options.hydrate ?? false,
      enclosing: options.enclosing ?? false,
      context_lines: options.context_lines ?? 3, max_hydrated_files: options.max_hydrated_files ?? 8,
      preferred_paths: options.preferred_paths,
      count_only: false, overlapping: options.overlapping ?? false,
    }, page_size: options.page_size }));
    const opts = request.options;
    const comparisonKey = request => {
      const { pattern, options } = request;
      return typeof pattern === "string" && pattern.length > 0 &&
        !options.ignore_case && !options.overlapping && !/[^A-Za-z0-9_]/.test(pattern)
        ? { ...request, options: { ...options, fixed: true } } : request;
    };
    if (!Array.isArray(opts.path) || opts.path.length < 1 || opts.path.length > 32 ||
        opts.path.some(path => typeof path !== "string" || !path.trim()))
      throw new TypeError(invalidScope);
    currentScope = __codex_search_scope({ ...opts, page_size: request.page_size });
    let state, key, index = 0, storageError;
    if (options.cursor !== undefined) {
      const current = /^search-v2:([0-9]{13}_[a-z0-9]+):(\d+)$/.exec(options.cursor);
      const legacy = current ? null : /^search-v1:([a-z0-9]+):(\d+):([a-z0-9]+)$/.exec(options.cursor);
      const parts = current ?? legacy;
      if (!parts) return incomplete(pattern, "invalid_cursor");
      key = parts[1];
      const storeKey = (current ? prefix : legacyPrefix) + key;
      state = load(storeKey);
      index = Number(parts[2]);
      if (!state || state.version !== (current ? 2 : 1) || Date.now() >= state.expires_at) {
        if (state?.version === (current ? 2 : 1) && Date.now() >= state.expires_at) deleteStored(storeKey);
        return incomplete(pattern, "traversal_state_expired");
      }
      if (!Number.isSafeInteger(index) || index < 1 ||
          !validPageSize(state.request?.page_size) || typeof state.request?.options?.hydrate !== "boolean" ||
          index >= Math.ceil(state.result?.match_count / state.request.page_size) ||
          (legacy && state.cursors?.[index] !== options.cursor) ||
          (current && continuation(key, index) !== options.cursor))
        return incomplete(pattern, "invalid_cursor");
      // The bound traversal already chose its size and hydration. Omitted
      // values reuse those choices; supplied values must still match below.
      if (options.hydrate === undefined) opts.hydrate = state.request.options.hydrate;
      if (request.page_size === undefined) {
        request.page_size = state.request.page_size;
        currentScope = __codex_search_scope({ ...opts, page_size: request.page_size });
      }
      if (!same(request, state.request) && !same(comparisonKey(request), comparisonKey(state.request))) return incomplete(pattern, "search_parameters_changed");
    }
    try {
      const scope = await inventory(opts);
      currentScope = { ...scope.receipt, limits: { ...scope.receipt.limits,
        max_matches_per_file: null, page_size: request.page_size, inventory_files: __codex_search_inventory_limit } };
      if (state && !same(scope, state.scope)) return incomplete(pattern, "search_scope_changed");
      const sources = state ? state.sources : await identities(scope);
      if (state && !await identitiesMatch(scope, sources)) return incomplete(pattern, "source_changed");
      if (state && !same(scope, await inventory(opts))) return incomplete(pattern, "search_scope_changed");
      if (!state) {
        const result = await search(request.pattern, opts, true);
        if (!result.search_complete) return present({ ...result, success: false, continuation: null,
          coverage: { ...result.coverage, scope: currentScope },
          pagination: { consistent: false, reason: "search_incomplete", count_scope: "search" } });
        const after = await inventory(opts);
        if (!same(scope, after)) return incomplete(pattern, "search_scope_changed");
        if (!await identitiesMatch(after, sources)) return incomplete(pattern, "source_changed");
        // Native parsing already deduplicates path/line identities. Sort once,
        // then retain exact page positions, independent of rg's worker order.
        for (const entry of result.files) entry.lines.sort((a, b) => a.line - b.line);
        const now = Date.now(), expires_at = now + ttl;
        const pages = Math.ceil(result.match_count / request.page_size);
        state = { version: 2, expires_at, request, scope, sources, result };
        if (pages > 1) {
          try {
            for (const expired of expiredSearchKeys(now)) deleteStored(expired);
            do { key = `${String(expires_at).padStart(13, "0")}_${token()}`; }
            while (load(prefix + key) !== undefined);
            store(prefix + key, state);
          } catch (cause) {
            // Acquisition and freshness already succeeded. Return the bounded
            // first page with totals, but never promise an uncommitted cursor.
            storageError = cause?.message ?? String(cause);
          }
        }
      }
      if (Date.now() >= state.expires_at) return incomplete(pattern, "traversal_state_expired");
      const start = index * request.page_size, end = Math.min(start + request.page_size, state.result.match_count);
      let offset = 0;
      const files = [];
      for (const entry of state.result.files) {
        const selected = entry.lines.slice(Math.max(0, start - offset), Math.max(0, end - offset));
        offset += entry.lines.length;
        if (!selected.length) continue;
        // A page slices lines, not the acquired source and its verification
        // receipt. Do not present whole-file counts as page checks. An
        // incomplete selection cannot say which page owns a verified hit.
        const hydrationScope = entry.hydration && selected.length !== entry.count ? {
          hydration_scope: {
            kind: "whole_file_search", matching_lines: entry.count,
            page_matches_verified: entry.hydration.complete === true &&
              entry.matches_verified === entry.count ? selected.length : null,
          },
        } : {};
        files.push({ ...entry, ...hydrationScope, lines: selected, count: selected.length,
          pattern_counts: entry.pattern_counts.map(item => ({ ...item,
            occurrences: selected.reduce((sum, line) => sum + (line.pattern_counts.find(p => p.id === item.id)?.occurrences ?? 0), 0),
            matching_lines: selected.filter(line => line.pattern_counts.some(p => p.id === item.id)).length })) });
      }
      const more = end < state.result.match_count;
      // The page fields count only selected rows (including each file row).
      // Their completeness flags are search-relative, not cursor exhaustion.
      const coversSearch = start === 0 && !more;
      const pattern_counts = state.result.pattern_counts.map(item => ({ ...item,
        occurrences: files.reduce((sum, file) => sum + file.pattern_counts.find(p => p.id === item.id).occurrences, 0),
        matching_lines: files.reduce((sum, file) => sum + file.pattern_counts.find(p => p.id === item.id).matching_lines, 0),
        matching_files: files.filter(file => file.pattern_counts.some(p => p.id === item.id && p.matching_lines > 0)).length,
        complete: coversSearch, lower_bound: !coversSearch }));
      return present({ ...state.result, semantics, files, file_count: files.length, match_count: end - start,
        pattern_counts, counts: { occurrences: pattern_counts.reduce((sum, p) => sum + p.occurrences, 0),
          matching_lines: end - start, matching_files: files.length, complete: coversSearch, lower_bound: !coversSearch },
        complete: !more && state.result.complete, search_complete: !more,
        coverage: { ...state.result.coverage, scope: currentScope, complete: !more, lower_bound: more, consistent: true,
          result_limit_hit: more, reasons: more ? ["page_limit"] : [] },
        continuation: more && storageError === undefined
          ? (state.version === 1 ? state.cursors[index + 1] : continuation(key, index + 1))
          : null,
        pagination: { consistent: true, start, end, total_matching_lines: state.result.match_count,
          ...(storageError === undefined ? {} : {
            reason: "traversal_storage_unavailable", storage_error: storageError,
            acquired_search_complete: true,
          }),
          // Only the admitted, uncapped search supplies totals; never sum
          // page file counts or promote partial results to full counts.
          count_scope: "page",
          totals: { ...state.result.counts,
            pattern_counts: state.result.pattern_counts.map(({ id, occurrences, matching_lines, matching_files }) =>
              ({ id, occurrences, matching_lines, matching_files })) },
          expires_at: state.expires_at, source_count: state.sources.length,
          consistency: "guarded_observations_not_atomic_snapshot" } }, opts.context_lines);
    } catch (cause) {
      // Preserve owner-issued live handles and exact-capture recovery on failure.
      const captureDelivery = cause?.evidence?.delivery;
      const observedScope = cause?.evidence?.scope ??
        (captureDelivery && cause.evidence.coverage?.scope);
      if (observedScope) currentScope = { ...observedScope, limits: { ...currentScope.limits } };
      return { ...incomplete(pattern, "traversal_unavailable", cause?.message ?? String(cause)),
        ...(captureDelivery ? { delivery: captureDelivery } : {}),
        ...(cause?.evidence?.inventory_limit ? {
          hint: cause.message, evidence: { ...cause.evidence, scope: currentScope },
        } : cause?.evidence ? { evidence: cause.evidence } : {}),
        ...(cause?.tool_failure ? { tool_failure: cause.tool_failure } : {}) };
    }
  }

  Object.defineProperty(search_files, "pages", {
    value: async function pages(pattern, input = {}, {max_pages = 8} = {}) {
      if (!Number.isInteger(max_pages) || max_pages < 1 || max_pages > 32)
        throw new TypeError("search_files.pages max_pages must be from 1 through 32");
      const options = normalize(input);
      // Keep the selected mode, scope and matching parameters fixed across
      // awaits. Every page still passes through the original cursor owner.
      const declared = Object.fromEntries(fields.map(name => [name, options[name]]));
      const request = JSON.parse(reparsedJson({pattern, options: declared}));
      // JSON must not turn an explicit scope (or other option) into a default.
      if (fields.some(name => declared[name] !== undefined && !Object.hasOwn(request.options, name)))
        throw new TypeError("search_files.pages requires serializable search options");
      if (request.options.page_size === undefined && request.options.cursor === undefined)
        throw new TypeError("search_files.pages requires page_size or a search continuation cursor");
      const pages = [];
      let cursor = request.options.cursor;
      for (let i = 0; i < max_pages; i++) {
        const page = await search_files(request.pattern, {...request.options, cursor});
        pages.push(page);
        cursor = page.continuation;
        if (typeof cursor !== "string") break;
      }
      const last = pages.at(-1);
      return {
        pages, continuation: cursor,
        // Only a committed cursor yields a pending request. Keep the
        // exact normalized options used by this batch, not the display scope.
        ...(typeof cursor === "string" && {
          continuation_arguments: [request.pattern, { ...request.options, cursor }],
        }),
        traversal_complete: cursor === null && last.search_complete === true &&
          last.coverage?.complete === true && last.pagination?.consistent === true,
        delivery_complete: pages.every(page => page.delivery?.complete === true),
      };
    },
  });
  return search_files;
};
