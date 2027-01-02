// Turns a search request into native scans and decides how much of the matches the result carries.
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
  // out of wildcard matches. Bind the effective filters to the scope.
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
      max_matches_per_file: options.line_limit ?? null,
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
// For a scan that cannot hold every match, and for excerpts of long lines.
const boundedLinesPerFile = 10;
// Lines that one result carries. The counts always cover every match.
const searchLineBudget = 200;
// Up to this many hits come with the lines around them.
const fewSearchHits = 8;
const fewHitsContext = 2;
const excerptContext = 80;
const filtersOff = "Hidden or ignored files were named and nothing else matched the scope, so they were searched as well.";
const captureOverflow = error => error?.evidence?.result?.search_backend === "native_file_search" &&
  typeof error.evidence.result.capture_failure === "string";

// The same share for every file, as large as the budget allows.
function linesPerFile(files, budget) {
  const counts = files.map(file => file.lines.length);
  const total = limit => counts.reduce((sum, count) => sum + Math.min(count, limit), 0);
  let low = 1, high = Math.max(1, ...counts);
  if (total(high) <= budget) return high;
  while (low < high) {
    const middle = Math.ceil((low + high) / 2);
    if (total(middle) <= budget) low = middle;
    else high = middle - 1;
  }
  return low;
}

function installSearchRequests(search, {integer, capped, bytes}) {
  const fields = [
    "path", "glob", "ignore_case", "fixed", "hidden", "no_ignore", "lines", "max_per_file",
    "hydrate", "enclosing", "context_lines", "count_only", "match_context",
  ];
  const searchOptionsExpected = "search_files takes (pattern, {path, glob, result, fixed, ignore_case, hidden, no_ignore, " +
    "max_per_file, context_lines, match_context}); path and glob take one string or an array";
  const booleanOptions = ["hidden", "no_ignore", "lines", "hydrate", "enclosing", "count_only"];
  // Translate a single requested shape. `auto` leaves the amount of context to the number of hits.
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
    if (result === undefined) {
      // A search is asked to show what matched. Never infer a shape for
      // totals, or override an explicit opt-out.
      if (!options.count_only) {
        options.auto = options.lines === undefined && options.hydrate === undefined && options.enclosing === undefined &&
          options.context_lines === undefined && !options.match_context;
        options.lines ??= true;
        if (!options.match_context && options.lines !== false && options.context_lines !== undefined)
          options.hydrate ??= true;
      }
      return options;
    }
    for (const key of ["lines", "hydrate", "enclosing", "count_only"])
      if (options[key] !== undefined) throw new TypeError(`use result instead of ${key}, not both`);
    switch (result) {
      case SearchResult.Files:
        break;
      case SearchResult.Count:
        options.count_only = true;
        break;
      case SearchResult.Lines:
        options.lines = true;
        break;
      case SearchResult.Context:
      case SearchResult.Enclosing:
        options.hydrate = true;
        options.enclosing = result === SearchResult.Enclosing;
        break;
      case SearchResult.Excerpts:
        if (options.match_context === undefined) options.match_context = excerptContext;
        if (!options.match_context) throw new TypeError("excerpts require positive match_context");
        break;
      default:
        throw new TypeError(`search_files result must be one of ${Object.values(SearchResult).join(", ")}`);
    }
    if (result !== SearchResult.Excerpts && options.match_context !== undefined)
      throw new TypeError("match_context requires excerpts");
    if (!options.hydrate && options.context_lines !== undefined)
      throw new TypeError("context_lines require context or enclosing");
    if (options.max_per_file !== undefined && (result === SearchResult.Count || result === SearchResult.Files))
      throw new TypeError("max_per_file requires matching lines");
    return options;
  };

  // Excerpts come from a scan with a limit per file. What the full scan counted holds for them too.
  const countedExcerpts = (counted, excerpts) => {
    const counts = new Map(counted.files.map(entry => [entry.path ?? entry.path_bytes, entry]));
    let omitted = 0;
    for (const entry of excerpts.files) {
      const whole = counts.get(entry.path ?? entry.path_bytes);
      if (!entry.capped || !whole) continue;
      entry.lines_omitted = whole.count - entry.count;
      omitted += entry.lines_omitted;
      Object.assign(entry, { count: whole.count, pattern_counts: whole.pattern_counts });
      delete entry.capped;
    }
    const { match_count, search_complete, coverage, counts: totals, pattern_counts } = counted;
    return { ...excerpts, match_count, search_complete, coverage, counts: totals, pattern_counts,
      ...(omitted && { lines_omitted: omitted }), complete: search_complete && !omitted };
  };
  // One scan that counts every match. What the result carries of them is decided afterwards.
  const searchLines = async (pattern, options) => {
    let result;
    try {
      result = await search(pattern, options, true);
    } catch (error) {
      // Too many matches to hold at once. A limit per file still shows where they are.
      if (!captureOverflow(error)) throw error;
      return search(pattern, options);
    }
    const settings = { ...options, context_lines: capped(options.context_lines ?? 3, 20) };
    for (const entry of result.files) entry.lines?.sort((a, b) => a[0] - b[0]);
    const listed = result.files.filter(entry => Array.isArray(entry.lines));
    const limit = options.max_per_file ?? linesPerFile(listed, searchLineBudget);
    if (options.auto && result.match_count > 0) {
      if (listed.some(entry => entry.lines.some(([, shown, counts]) => shown.truncated && counts.some(count => count > 1))))
        return countedExcerpts(result, await search(pattern, { ...options, match_context: excerptContext, max_per_file: limit }));
      if (result.match_count <= fewSearchHits && listed.every(entry => !entry.binary && entry.lines.every(row => row[3])))
        Object.assign(settings, { hydrate: true, context_lines: fewHitsContext });
    }
    let omitted = 0;
    for (const entry of listed) {
      if (entry.lines.length <= limit) continue;
      entry.lines_omitted = entry.lines.length - limit;
      omitted += entry.lines_omitted;
      entry.lines = entry.lines.slice(0, limit);
    }
    const page = await materializeSearchPage(result, result.files, settings, bytes);
    return { ...result, ...(omitted && { lines_omitted: omitted }), ...page,
      delivery: { ...page.delivery, complete: page.delivery.complete && !omitted, truncated: page.delivery.truncated || omitted > 0 },
      complete: result.search_complete && !omitted && page.hydration?.complete !== false };
  };
  const run = async (pattern, options) => {
    const result = options.lines || options.hydrate || options.enclosing
      ? options.match_context ? await search(pattern, options) : await searchLines(pattern, options)
      : await search(pattern, options);
    const { complete, reasons } = result.coverage;
    return complete || reasons.every(reason => reason === "line_limit") ? result : { incomplete: reasons, ...result };
  };
  return async function search_files(pattern, input = {}) {
    const options = normalize(input);
    const invalidGlob = "glob must be a nonempty string or at most 64 nonempty strings";
    const { glob = [] } = options;
    const requested = typeof glob === "string" ? [glob] : glob;
    if (!Array.isArray(requested) || requested.length > 64) throw new TypeError(invalidGlob);
    // Inspect and dispatch the same bounded copy, even for accessor-backed globs.
    const globs = Array.from({ length: requested.length }, (_, index) => requested[index]);
    if (globs.some(value => typeof value !== "string" || !value)) throw new TypeError(invalidGlob);
    Object.assign(options, __codex_search_visibility(globs, options.hidden));
    let result = await run(pattern, options);
    // A caller who names a path wants it searched, even if a filter hides it. If the path has files
    // without the globs, only the globs matched nothing.
    const named = options.path !== undefined && [].concat(options.path).every(path => path !== ".");
    if (result.coverage.observed.files_searched === 0 && !result.coverage.read_errors.present && named &&
        input.hidden === undefined && input.no_ignore === undefined &&
        !(globs.length && (await search(pattern, { path: options.path, fixed: options.fixed, ignore_case: options.ignore_case, count_only: true })).coverage.observed.files_searched)) {
      const wider = await run(pattern, { ...options, hidden: true, no_ignore: true });
      if (wider.coverage.observed.files_searched > 0)
        result = { ...wider, hint: [filtersOff, wider.hint].filter(Boolean).join(" ") };
    }
    registerSearchProjection(result);
    return result;
  };
}