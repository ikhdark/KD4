// Normalize search requests and bind paged results to guarded source identities.
const __codex_search_inventory_limit = 128;
const searchPartitionHint = "partition the original scope into bounded path/glob searches preserving matching, path eligibility and the required result mode; report any uncovered scope.";
const searchCaptureRecovery = "Recover retained bytes from their owner-issued recipes when present; capture does not establish complete search coverage. " +
  "For outstanding required results that can be acquired, " + searchPartitionHint +
  " If only file names are required, use files; if only totals are required, count one pattern in one path per call: that needs no capture of lines.";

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
    const guidance = failure.safe_next_actions?.join(" ") || searchCaptureRecovery;
    return wrap(`${operation}: ${failure.message.replace(/\.$/, "")}. ${guidance}`);
  }
  return wrap(`${operation} failed: ${cause?.message ?? cause}`);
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
// Without a launch receipt the scope remains unknown, including on empty searches.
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
    cwd: environment?.cwd ?? null,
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
  const spelling = path => path.replaceAll("\\", "/").replace(/^(\.\/)+/, "");
  const relative = path => !path.startsWith("/") && !/^[a-z]:/i.test(path);
  const roots = scope.resolved_roots.flatMap(({ requested, resolved }) => {
    if (typeof resolved !== "string" || typeof requested !== "string") return [];
    const path = spelling(requested);
    if (!relative(path)) return [];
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
  fixed = Array.isArray(pattern), ignore_case = false,
} = {}) => {
  for (const [name, value] of Object.entries({ fixed, ignore_case }))
    if (typeof value !== "boolean") throw new TypeError(`${name} must be boolean`);
  if (Array.isArray(pattern) && !fixed)
    throw new TypeError("multi-pattern search supports fixed strings only");
  return { fixed, case_sensitive: !ignore_case,
    case_folding: !ignore_case ? "none" : Array.isArray(pattern) ? "ascii" : "ripgrep_unicode" };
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
// A hydrated page can end early. Assign every row exactly once in the
// sorted traversal, before fetching context, including a ninth file or
// the 33rd hit in a file. A read failure never changes these boundaries.
function hydratedPageEnds(files, size) {
  const ends = [];
  let total = 0, used = 0, fileCount = 0;
  for (const file of files) {
    let left = file.count;
    while (left) {
      const take = Math.min(left, size - used, maxHydratedMatches);
      total += take;
      used += take;
      left -= take;
      ++fileCount;
      if (left || used === size || fileCount === maxHydratedFiles) {
        ends.push(total);
        used = fileCount = 0;
      }
    }
  }
  if (used) ends.push(total);
  return ends;
}

const __codex_paginate_search = (search, {integer, capped, bytes}) => {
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
    if (scope.paths.length && !scope.receipt.cwd) throw new Error("search launch directory unavailable");
    const acquire = async (path) => {
      const source = await capability("inspect_files")({ operation: "checksum", arguments: { path } });
      if (typeof source.path !== "string" ||
          !/^[0-9a-f]{64}$/.test(source.sha256) || typeof source.source_identity !== "string")
        throw new Error("source identity unavailable");
      return { path: source.path, sha256: source.sha256,
        source_identity: source.source_identity, bytes_hashed: source.bytes_hashed };
    };
    return __codex_bounded_in_order(scope.paths, 8, acquire);
  };
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const identitiesMatch = async (scope, expected) => {
    // Keep the same guarded raw checksums and the same inventory sandwiches.
    // Batch only the dispatch, not the freshness decision or the observation time.
    const check = resolveNativeTool("inspect_files", "freshness");
    if (!Array.isArray(expected) || expected.length !== scope.paths.length) return false;
    if (expected.length < 2 || typeof check !== "function" || !scope.receipt.cwd)
      return same(await identities(scope), expected);

    let matches = true;
    for (let offset = 0; offset < expected.length; offset += 32) {
      const sources = expected.slice(offset, offset + 32);
      // The new inventory supplies the paths. Stored identities are only
      // expectations, never authority to check a different file.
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
            result.source_sha256 !== source.sha256)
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
    "path", "glob", "ignore_case", "fixed", "hidden", "no_ignore", "lines", "max_per_file",
    "hydrate", "enclosing", "context_lines", "count_only", "match_context", "page_size", "cursor",
  ];
  const searchOptionsExpected = "search_files takes (pattern, {path, glob, result, fixed, ignore_case, hidden, no_ignore, " +
    "max_per_file, context_lines, match_context, page_size, cursor}); path and glob take one string or an array";
  const booleanOptions = ["hidden", "no_ignore", "lines", "hydrate", "enclosing", "count_only"];
  // Translate a single requested shape before hydration defaults or cursor comparison.
  const normalize = input => {
    if (!input || typeof input !== "object" || Array.isArray(input))
      throw new TypeError(searchOptionsExpected);
    const unknown = Reflect.ownKeys(input).filter(key => key !== "result" && !fields.includes(key));
    if (unknown.length)
      throw new TypeError("unknown search option " + unknown.map(String).join(", ") + "; " + searchOptionsExpected);
    const { result } = input;
    // Copy by field so a non-enumerable scope cannot turn into a wider search.
    const options = Object.fromEntries(fields.map(name => [name, input[name]]));
    for (const name of booleanOptions)
      if (options[name] !== undefined && typeof options[name] !== "boolean")
        throw new TypeError(`${name} must be boolean`);
    if (options.match_context !== undefined) integer(options.match_context, 0, 1000, "match_context");
    if (options.max_per_file !== undefined) integer(options.max_per_file, 1, 1000, "max_per_file");
    if (options.context_lines !== undefined) integer(capped(options.context_lines, 20), 0, 20, "context_lines");
    const paged = options.page_size !== undefined || options.cursor !== undefined;
    if (result === undefined) {
      // A limit on its own names its only applicable output. Never infer a
      // shape for totals or a continuation, or override an explicit opt-out.
      if (!options.count_only && options.cursor === undefined) {
        if (!paged && options.max_per_file !== undefined) options.lines ??= true;
        if (!options.match_context && options.lines !== false && options.context_lines !== undefined)
          options.hydrate ??= true;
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
    if (!options.hydrate && options.context_lines !== undefined)
      throw new TypeError("context_lines require context or enclosing");
    if (options.max_per_file !== undefined && (paged || result === SearchResult.Count || result === SearchResult.Files))
      throw new TypeError("max_per_file requires unpaged matching lines");
    return options;
  };
  return async function search_files(pattern, input = {}) {
    const options = normalize(input);
    const paged = options.page_size !== undefined || options.cursor !== undefined;
    const invalidScope = "invalid paged search paths or globs";
    const invalidGlob = paged ? invalidScope : "glob must be a nonempty string or at most 64 nonempty strings";
    const { glob = [] } = options;
    const requested = typeof glob === "string" ? [glob] : glob;
    if (!Array.isArray(requested) || requested.length > 64) throw new TypeError(invalidGlob);
    // Inspect and dispatch the same bounded copy, even for accessor-backed globs.
    const globs = Array.from({ length: requested.length }, (_, index) => requested[index]);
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
      hydrate: options.enclosing || (options.hydrate ?? false),
      enclosing: options.enclosing ?? false,
      context_lines: capped(options.context_lines ?? 3, 20), count_only: false,
    }, page_size: options.page_size }));
    const opts = request.options;
    const comparisonKey = request => {
      const { pattern, options } = request;
      return typeof pattern === "string" && pattern.length > 0 &&
        !options.ignore_case && !/[^A-Za-z0-9_]/.test(pattern)
        ? { ...request, options: { ...options, fixed: true } } : request;
    };
    if (!Array.isArray(opts.path) || opts.path.length < 1 || opts.path.length > 32 ||
        opts.path.some(path => typeof path !== "string" || !path.trim()))
      throw new TypeError(invalidScope);
    currentScope = __codex_search_scope({ ...opts, page_size: request.page_size });
    let state, key, index = 0, storageError;
    if (options.cursor !== undefined) {
      const parts = /^search-v2:([0-9]{13}_[a-z0-9]+):(\d+)$/.exec(options.cursor);
      if (!parts) return incomplete(pattern, "invalid_cursor");
      key = parts[1];
      state = load(prefix + key);
      index = Number(parts[2]);
      if (!state || Date.now() >= state.expires_at) {
        if (state) deleteStored(prefix + key);
        return incomplete(pattern, "traversal_state_expired");
      }
      if (!Number.isSafeInteger(index) || index < 1 ||
          !validPageSize(state.request?.page_size) || typeof state.request?.options?.hydrate !== "boolean" ||
          state.result?.delivery?.match_records_complete !== true ||
          index >= (state.ends?.length ?? Math.ceil(state.result.match_count / state.request.page_size)) ||
          continuation(key, index) !== options.cursor)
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
        if (!result.search_complete) {
          const page = await materializeSearchPage(result, result.files, opts, bytes);
          return present({ ...result, ...page, success: false, continuation: null,
            coverage: { ...result.coverage, scope: currentScope },
            pagination: { consistent: false, reason: "search_incomplete", count_scope: "search" } });
        }
        // Native parsing already deduplicates path/line identities. Sort once,
        // then retain exact page positions, independent of rg's worker order.
        for (const entry of result.files) entry.lines.sort((a, b) => a[0] - b[0]);
        const ends = opts.hydrate && request.page_size > maxHydratedFiles
          ? hydratedPageEnds(result.files, request.page_size) : undefined;
        state = { expires_at: Date.now() + ttl, request, scope, sources, result, ends };
      }
      if (Date.now() >= state.expires_at) return incomplete(pattern, "traversal_state_expired");
      const start = index && state.ends ? state.ends[index - 1] : index * request.page_size;
      const end = state.ends?.[index] ?? Math.min(start + request.page_size, state.result.match_count);
      let offset = 0;
      const files = [];
      for (const entry of state.result.files) {
        const selected = entry.lines.slice(Math.max(0, start - offset), Math.max(0, end - offset));
        offset += entry.lines.length;
        if (selected.length) files.push({ ...entry, lines: selected, count: selected.length,
          ...(opts.hydrate && selected.length !== entry.count && { hydration_scope: {
            kind: "page", matching_lines: selected.length, search_matching_lines: entry.count,
          } }) });
        if (offset >= end) break;
      }
      // A cursor cannot authorize a new path. Bind every requested read to
      // this inventory before dispatch, then check the returned snapshot or
      // live identity as well as the actual matching bytes and line numbers.
      const keyFor = __codex_search_path_key(scope.receipt);
      const identitiesByPath = new Map(scope.paths.map((path, i) => [keyFor(path), sources[i]]));
      if (opts.hydrate && files.some(file => !identitiesByPath.has(keyFor(file.path))))
        return incomplete(pattern, "search_scope_changed");
      const page = await materializeSearchPage(state.result, files, opts, bytes);
      if (opts.hydrate) {
        for (const file of files) {
          if (file.hydration_scope) file.hydration_scope.page_matches_verified = file.matches_verified ?? null;
          const expected = identitiesByPath.get(keyFor(file.path));
          const revision = liveFileRevision(file.source);
          if (file.hydration.reasons.includes("source_changed") ||
              (file.source?.source_sha256 && file.source.source_sha256 !== expected.sha256) ||
              (revision && (revision !== expected.source_identity || file.source.file_bytes !== expected.bytes_hashed)))
            return incomplete(pattern, "source_changed");
        }
      }
      if (!index) {
        const after = await inventory(opts);
        if (!same(scope, after)) return incomplete(pattern, "search_scope_changed");
        if (!await identitiesMatch(after, sources)) return incomplete(pattern, "source_changed");
        const { expires_at } = state;
        const now = Date.now();
        if (now >= expires_at) return incomplete(pattern, "traversal_state_expired");
        if (end < state.result.match_count) {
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
      for (const file of files) {
        file.pattern_counts = file.pattern_counts.map(item => ({ ...item,
          occurrences: file.lines.reduce((sum, line) => sum + (line.pattern_counts.find(p => p.id === item.id)?.occurrences ?? 0), 0),
          matching_lines: file.lines.filter(line => line.pattern_counts.some(p => p.id === item.id)).length }));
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
      return present({ ...state.result, ...page, semantics, files, file_count: files.length, match_count: end - start,
        pattern_counts, counts: { occurrences: pattern_counts.reduce((sum, p) => sum + p.occurrences, 0),
          matching_lines: end - start, matching_files: files.length, complete: coversSearch, lower_bound: !coversSearch },
        complete: !more && state.result.complete && page.hydration?.complete !== false, search_complete: !more,
        coverage: { ...state.result.coverage, scope: currentScope, complete: !more, lower_bound: more, consistent: true,
          result_limit_hit: more, reasons: more ? ["page_limit"] : [] },
        continuation: more && storageError === undefined
          ? continuation(key, index + 1) : null,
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
  };
};
