const __codex_search_inventory_limit = 128;
const FreshnessStatus = Object.freeze({Unknown: "unknown", Changed: "changed", Matches: "matches"});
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
const __codex_paginate_search = (search) => {
  const legacyPrefix = "__search_files_v1_";
  const prefix = "__search_files_v2_";
  const continuation = (key, index) => `search-v2:${key}:${index}`;
  const ttl = 15 * 60 * 1000;
  const token = () => Math.random().toString(36).slice(2) + Math.random().toString(36).slice(2);
  const inventory = async (options) => {
    const nativeSearch = __codex_native_search();
    const result = await nativeSearch({ operation: "search", arguments: {
      paths: options.path, globs: options.glob,
      hidden: options.hidden, no_ignore: options.no_ignore, inventory: true,
    } });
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
      const error = new Error(`paged search scope exceeds ${__codex_search_inventory_limit} files (${paths.length} eligible); narrow path or glob, or omit page_size and cursor for unpaged discovery`);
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
        if (result.status === FreshnessStatus.Unknown && result.reason === "representation_unavailable") {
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
  const present = (result, pattern, contextLines) => {
    if (Array.isArray(pattern) || result.pagination ||
        (result.complete && (result.files?.length >= 4 ||
          result.files?.some(file => file.lines?.length >= 4 || file.hydration?.complete)))) {
      registerSearchProjection(result, contextLines);
    }
    return result;
  };
  return async function search_files(pattern, options = {}) {
    if (!options || typeof options !== "object" || Array.isArray(options) ||
        Reflect.ownKeys(options).some(key => ![
          "path", "glob", "ignore_case", "fixed", "hidden", "no_ignore", "lines", "max_per_file", "force_fresh",
          "hydrate", "enclosing", "context_lines", "max_hydrated_files", "preferred_paths", "count_only",
          "overlapping", "page_size", "cursor",
        ].includes(key)))
      throw new TypeError("search_files expects local search options; specify the root as { path: ... }");
    // Preferred paths only affect hydration. Keep an explicit false (and
    // count-only searches), but do not silently drop an unqualified preference.
    const defaultHydration = options.count_only !== true &&
      Array.isArray(options.preferred_paths) && options.preferred_paths.length > 0;
    if (options.page_size === undefined && options.cursor === undefined) {
      const effective = options.hydrate === undefined && defaultHydration
        ? { ...options, hydrate: true } : options;
      return present(await search(pattern, effective), pattern);
    }
    const invalidScope = "invalid paged search paths or globs";
    if (options.path === null || options.glob === null)
      throw new TypeError(invalidScope);
    const validPageSize = size => Number.isInteger(size) && size >= 1 && size <= 1000;
    if (options.page_size !== undefined && !validPageSize(options.page_size))
      throw new TypeError("page_size must be from 1 through 1000");
    if (options.count_only) throw new TypeError("count_only cannot paginate results");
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
    const request = JSON.parse(JSON.stringify({ pattern, options: {
      path: typeof (options.path ?? ".") === "string" ? [options.path ?? "."] : options.path,
      glob: typeof (options.glob ?? []) === "string" ? [options.glob] : options.glob ?? [],
      ignore_case: !semantics.case_sensitive, fixed: semantics.fixed,
      hidden: options.hidden ?? false, no_ignore: options.no_ignore ?? false,
      lines: true, max_per_file: options.max_per_file ?? 10,
      force_fresh: true,
      hydrate: options.hydrate === undefined ? defaultHydration : options.hydrate ?? false,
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
        opts.path.some(path => typeof path !== "string" || !path.trim()) ||
        !Array.isArray(opts.glob) || opts.glob.length > 64 ||
        opts.glob.some(glob => typeof glob !== "string" || !glob))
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
          pagination: { consistent: false, reason: "search_incomplete", count_scope: "search" } }, request.pattern);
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
          consistency: "guarded_observations_not_atomic_snapshot" } }, request.pattern, opts.context_lines);
    } catch (cause) {
      // Preserve owner-issued live handles and exact-capture recovery on failure.
      if (cause?.evidence?.scope) currentScope = { ...cause.evidence.scope,
        limits: { ...currentScope.limits } };
      return { ...incomplete(pattern, "traversal_unavailable", cause?.message ?? String(cause)),
        ...(cause?.evidence?.inventory_limit ? {
          hint: cause.message, evidence: { ...cause.evidence, scope: currentScope },
        } : cause?.evidence ? { evidence: cause.evidence } : {}),
        ...(cause?.tool_failure ? { tool_failure: cause.tool_failure } : {}) };
    }
  };
};
