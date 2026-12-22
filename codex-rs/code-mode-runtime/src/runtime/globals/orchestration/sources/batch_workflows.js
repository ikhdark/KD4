// Bounded composition over the admitted tools. Projections retain their
// owner evidence; they neither grant authority nor turn a miss into success.
function installBatchWorkflows(walkStructured) {
  const WindowStatus = Object.freeze({Complete: "complete", Clipped: "clipped"});
  const define = (name, value) => Object.defineProperty(globalThis, name, { value });
  const check = (condition, message, evidence) => {
    if (!condition) throw Object.assign(new TypeError(message), { evidence });
  };
  const string = s => typeof s === "string" && s.length > 0 && !s.includes("\0");
  const batch = (items, max) => {
    check(Array.isArray(items) && items.length && items.length <= max, "expected 1–" + max + " items");
    return Array.from(items);
  };
  const distinct = (items, max) => {
    const names = batch(items, max);
    check(names.every(string) && new Set(names).size === names.length, "expected distinct nonempty names");
    return names;
  };
  // Match the graph's indexed settled rows. Promise resolution alone must
  // not release a dependent when an individual operation was rejected.
  const settle = async (items, fn) => {
    const rows = await Promise.allSettled(items.map(async item => fn(item)));
    return rows.map((row, input_index) => ({ ...row, input_index }));
  };

  // Only descendants of the supplied instruction boundary. Don't walk the
  // repository, infer that an inaccessible file is absent, or mix siblings.
  define("nested_guidance", async function nested_guidance(root, targets, fallbacks = []) {
    check(string(root) && Array.isArray(fallbacks), "expected a root and optional fallback filenames");
    const names = distinct(["AGENTS.override.md", "AGENTS.md", ...fallbacks], 8);
    const safe = part => string(part) && !/[\\/:*?"<>|]/.test(part) && !/[. ]$/.test(part);
    check(names.every(safe), "invalid guidance filename");
    const dirs = new Map();
    // Bound the actual discovery work, not the number of files sharing
    // ancestors. Snapshot every target before the first asynchronous probe.
    check(Array.isArray(targets) && targets.length, "expected nonempty guidance file targets");
    const files = Array.from(targets);
    // A file can occur once per range in a source batch. Preserve those
    // positions in chains; dirs already shares every ancestor probe.
    for (const [i, target] of files.entries())
      check(string(target), "nested_guidance: expected a nonempty file path at targets[" + i + "]");
    const absolute = /^[a-zA-Z]:[\\/]/;
    let prefix;
    if (files.some(target => absolute.test(target))) {
      const boundary = await capability("inspect_files")({ operation: "paths", arguments: { paths: [root] } });
      const entry = boundary.results?.[0];
      check(boundary.results?.length === 1 && entry?.path === root && entry.status === PathStatus.Resolved &&
        string(entry.absolute_path) && absolute.test(entry.absolute_path),
        "could not establish the guidance root", boundary);
      prefix = entry.absolute_path.replaceAll("\\", "/").replace(/\/$/, "") + "/";
    }
    const paths = files.map((target, index) => {
      let relative = target;
      if (absolute.test(target)) {
        const path = target.replaceAll("\\", "/");
        // Use the owner's exact lexical root, not a case-folded string or a
        // resolved alias that could skip guidance on the requested path.
        check(path.startsWith(prefix), "absolute target is outside the guidance root: " + target);
        relative = path.slice(prefix.length);
      }
      const parts = relative.split(/[\\/]/);
      check(parts.every(safe), "use file targets below the guidance root without dot segments");
      const ancestors = [];
      let base = root.replace(/[\\/]$/, "");
      for (const part of parts.slice(0, -1)) {
        base += "/" + part;
        if (!dirs.has(base)) {
          check((dirs.size + 1) * names.length <= 256,
            "guidance exceeds 256 candidate paths at target[" + index + "]: " + target +
            "; split by subtree and include every target");
          dirs.set(base, names.map(name => base + "/" + name));
        }
        ancestors.push(base);
      }
      return { target, ancestors };
    });
    const candidates = [...dirs.values()].flat();
    const probes = [], selected = new Map();
    for (let i = 0; i < candidates.length; i += 32) {
      const paths = candidates.slice(i, i + 32);
      const page = await capability("inspect_files")({ operation: "paths", arguments: { paths } });
      probes.push(page);
      check(page.results?.length === paths.length &&
        paths.every((path, j) => page.results[j].path === path), "incomplete guidance probe", probes);
    }
    const statuses = new Map(probes.flatMap(page => page.results.map(r => [r.path, r.status])));
    for (const [dir, list] of dirs) {
      for (const path of list) {
        const status = statuses.get(path);
        if (status === PathStatus.NotFound) continue;
        check(status === PathStatus.Resolved, "guidance discovery blocked: " + path, probes);
        selected.set(dir, path);
        break;
      }
    }
    check(selected.size <= 32, "selected " + selected.size +
      " guidance files (limit 32); split targets by subtree and include every target", probes);
    const rows = await read_files([...selected.values()], { full: true });
    const chains = paths.map(({ target, ancestors }) =>
      ({ target, paths: ancestors.flatMap(dir => selected.has(dir) ? [selected.get(dir)] : []) }));
    return { chains, probes, rows, complete: rows.every(r => r.file_complete === true) };
  });

  // A JSON template contains no executable JS. Callers supply the reviewed
  // recipe explicitly; loading a stored template never dispatches a command.
  define("run_recipe", async function run_recipe(recipe, bindings) {
    const { program, args, workdir, tail_lines } = recipe ?? {};
    check(string(program) && Array.isArray(args) && args.length <= 256 &&
      Object.keys(recipe).every(k => ["program", "args", "workdir", "tail_lines"].includes(k)) &&
      (workdir === undefined || string(workdir)) &&
      (tail_lines === undefined || (Number.isInteger(tail_lines) && tail_lines > 0 && tail_lines <= 200)),
      "expected program, argv template, optional workdir and tail_lines");
    const launches = batch(bindings, 8).map(values => {
      let n = 0;
      check(Array.isArray(values), "expected an array per binding");
      const argv = Array.from(args, part => {
        const arg = part === null ? values[n++] : part;
        check(typeof arg === "string" && !arg.includes("\0"), "invalid or missing argv slot");
        return arg;
      });
      check(n === values.length, "unused argv slots");
      return { program, args: argv, ...(workdir !== undefined && { workdir }) };
    });
    return settle(launches, async launch => {
      const command = await run_command(launch);
      if (tail_lines === undefined) return { command };
      check(command.streams_complete === true, "tail requires exact command streams", command);
      const s = command.stdout;
      let start = s.length, omitted_lines = 0;
      for (let i = 0; i < tail_lines && start; ++i) {
        const end = s[start - 1] === "\n" ? start - 1 : start;
        start = end ? s.lastIndexOf("\n", end - 1) + 1 : 0;
      }
      for (let i = 0; i < start; ++i) if (s[i] === "\n") ++omitted_lines;
      return { command, tail: s.slice(start), omitted_lines };
    });
  });

  define("regex_batch", async function regex_batch(patterns, options = {}) {
    const queries = distinct(patterns, 16);
    check(options && typeof options === "object" && !Array.isArray(options) &&
      !("cursor" in options) && !("fixed" in options), "use independent regex queries without a shared cursor");
    const results = await settle(queries, query => search_files(query, { ...options, fixed: false }));
    return results.map((row, i) => ({ query: queries[i], ...row }));
  });

  define("collect_commands", function collect_commands(receipts, options) {
    const group = batch(receipts, 16);
    const handles = new Set();
    for (const r of group) {
      check(r && typeof r === "object", "expected original command receipts");
      if (r.session_id == null) continue;
      const id = r.session_capabilities?.incarnation;
      check(string(id) && !handles.has(id), "missing or duplicate command incarnation");
      handles.add(id);
    }
    return settle(group, r => await_command(r, options));
  });

  // A logical group occupies one native key. Native serialization, quota
  // checks and the single publication are authoritative. Never evict data.
  define("store_bundle", function store_bundle(key, fields) {
    check(string(key) && fields && typeof fields === "object" && !Array.isArray(fields) &&
      [null, Object.prototype].includes(Object.getPrototypeOf(fields)), "expected a named record");
    const keys = Reflect.ownKeys(fields);
    check(keys.length && keys.every(k => string(k) && k !== "toJSON" &&
      Object.getOwnPropertyDescriptor(fields, k)?.enumerable &&
      Object.getOwnPropertyDescriptor(fields, k)?.value !== undefined), "expected named data fields");
    const before = listKeys().usage;
    check(load(key) === undefined, "bundle key already exists; keep the original or choose a new key", before);
    check(before.entries < before.entry_limit, "no free storage entries; retire only obsolete keys", before);
    store(key, fields);
    return { key, keys, before, after: listKeys().usage };
  });

  define("command_json", async function command_json(args, fields) {
    const names = fields === undefined ? null : distinct(fields, 64);
    const command = await run_command(args);
    check(command.ok === true && command.streams_complete === true &&
      typeof command.stdout === "string", "expected complete stdout and exit 0", command);
    try {
      const value = JSON.parse(command.stdout, (_, v) => {
        if (typeof v === "number" && (!Number.isFinite(v) || (Number.isInteger(v) && !Number.isSafeInteger(v))))
          throw new RangeError("unsafe JSON number; inspect original stdout");
        return v;
      });
      if (!names) return { command, value };
      check(value && typeof value === "object" && !Array.isArray(value), "field projection requires an object");
      const missing = names.filter(name => !Object.hasOwn(value, name));
      return { command, value: Object.fromEntries(names.filter(name => Object.hasOwn(value, name))
        .map(name => [name, value[name]])), missing };
    } catch (cause) {
      throw Object.assign(new Error("command_json: " + cause.message, { cause }), { evidence: command });
    }
  });

  define("git_change_check", async function git_change_check(paths) {
    const scope = distinct(paths, 64);
    check(scope.every(p => p.split(/[\\/]/).every(part => part && part !== "." && part !== ".." &&
      !part.includes(":"))), "use repository-relative literal paths");
    const status = await capability("inspect_git")({ operation: "status", arguments: {
      paths: scope, include_ownership: true, ownership_only: true, compact_files: true, max_files: 50,
    } });
    check(string(status.repository_root) && status.ownership_hints, "status unavailable", status);
    const [unstaged, staged] = await settle([[], ["--cached"]], flags => run_command({
      program: "git", args: ["--no-optional-locks", "--literal-pathspecs", "-C", status.repository_root,
        "-c", "core.fsmonitor=false", "diff", "--no-ext-diff", "--no-textconv", "--check", ...flags, "--", ...scope],
    }));
    return { status, unstaged, staged, coherent_snapshot_verified: false };
  });

  define("recent_files", async function recent_files(options, limit = 10) {
    check(Number.isSafeInteger(limit) && limit >= 1 && limit <= 1000 &&
      options && !options.summary_only, "expected a listing scope and 1–1000 results");
    const listing = await capability("inspect_files")({ operation: "list",
      arguments: { ...options, include_metadata: true } });
    check(listing.exists !== false && listing.status !== PathStatus.NotFound, "listing root not found", listing);
    check(listing.complete === true && listing.truncated === false && !listing.errors?.length,
      "cannot rank an incomplete listing", listing);
    const files = listing.entries.filter(e => e.kind === "file");
    check(files.every(f => Number.isSafeInteger(f.metadata?.modified_at_ms)),
      "file modification times unavailable", listing);
    files.sort((a, b) => b.metadata.modified_at_ms - a.metadata.modified_at_ms ||
      (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
    return { files: files.slice(0, limit), total: files.length, listing };
  });

  // Consume each verified page before opening the next one. Retain counts,
  // source identities and malformed-row evidence, not copies of every row.
  define("aggregate_rows", async function aggregate_rows(paths, selector, fields) {
    const inputs = distinct(paths, 16);
    const keys = distinct(fields, 8);
    check(selector?.kind === "structured" && selector.fields === undefined &&
      selector.malformed_rows === undefined, "specify group pointers separately; malformed rows are reported");
    const groups = new Map(), sources = [];
    let matched = 0, missing = 0, groupChars = 0;
    const request = { ...selector, fields: keys };
    try {
      for (const path of inputs) {
        const evidence = await walkStructured(path, request, {}, rows => {
          for (const { value } of rows) {
            ++matched;
            if (!keys.every(key => Object.hasOwn(value, key))) {
              ++missing;
              continue;
            }
            const values = keys.map(key => value[key]);
            check(values.every(v => v === null || typeof v === "string" || typeof v === "boolean" ||
              Number.isSafeInteger(v)), "group by scalar strings, booleans, null or safe integer values");
            const id = JSON.stringify(values);
            if (!groups.has(id)) {
              groupChars += id.length;
              check(groups.size < 10000 && groupChars <= 4194304, "group limit exceeded");
              groups.set(id, { values, count: 0 });
            }
            groups.get(id).count++;
          }
        });
        sources.push({ path, environment_id: evidence.initial.environment_id,
          source_sha256: evidence.initial.source_sha256, rows_scanned: evidence.rows_scanned,
          malformed_rows: evidence.malformed_rows, errors: evidence.errors });
      }
    } catch (error) {
      throw Object.assign(new Error("aggregate_rows: " + error.message, { cause: error }),
        { evidence: { sources, current: error.evidence } });
    }
    return { fields: keys, groups: [...groups.values()], matched, missing, sources,
      complete: sources.every(s => s.malformed_rows === 0) };
  });

  define("snapshot_search", async function snapshot_search(path, selector) {
    check(string(path) && selector?.kind === "search", "expected one native search selector");
    const requested = { ...selector };
    const first = await capability("read_file")({ path, intent: "exact", selectors: [requested] });
    const { artifact_id, canonical_sha256, canonical_bytes } = first;
    const pages = [first], matches = [], hydrated_ranges = [];
    let page = first, start = requested.start_byte ?? 0;
    for (;;) {
      const part = page.results?.[0], value = part?.value;
      check(page.complete === true && page.results?.length === 1 && part != null &&
        selectorComplete(part) && part.selector?.kind === "search" && value?.coverage_complete === true &&
        value.start_byte === start && Array.isArray(value.matches) && Array.isArray(value.hydrated_ranges) &&
        value.matches_returned === value.matches.length, fileReadFailure(page, "incomplete search page"), pages);
      for (const match of value.matches) matches.push(match);
      for (const range of value.hydrated_ranges) hydrated_ranges.push(range);
      const next = part.continuation;
      if (value.search_exhausted === true && next == null) break;
      check(value.search_exhausted === false && next?.kind === "search" &&
        Number.isSafeInteger(next.start_byte) && next.start_byte > start &&
        pages.length < 64 && first.retained_artifact_complete === true && string(artifact_id) &&
        string(canonical_sha256) && Number.isSafeInteger(canonical_bytes),
        fileReadFailure(page, "unavailable, stalled or excessive search continuation"), pages);
      start = next.start_byte;
      try {
        page = await capability("read_tool_output")({ artifact_id, selectors: [next], max_bytes: 1024 * 1024 });
      } catch (cause) {
        throw Object.assign(new Error("search continuation failed", { cause }), { evidence: pages });
      }
      pages.push(page);
      check(sameSnapshotPage(page, artifact_id, canonical_sha256, canonical_bytes) &&
        page.historical_authenticity === Authenticity.Authenticated, "search snapshot changed", pages);
      check(page.delivered_selection_complete === true,
        fileReadFailure(page, "incomplete retained search page"), pages);
    }
    return { path, source_sha256: first.source_sha256, pages, matches, hydrated_ranges,
      match_count: matches.length, start_byte: requested.start_byte ?? 0, search_exhausted: true };
  });

  // Explicit named files only. Never widen an unavailable search capability
  // into a directory walk. Each result retains its own coverage and cursor.
  define("search_snapshots", async function search_snapshots(paths, selector) {
    const inputs = distinct(paths, 16);
    check(selector?.kind === "search", "expected a native search selector");
    const results = await settle(inputs, path => snapshot_search(path, selector));
    return results.map((row, index) => ({ path: inputs[index], ...row }));
  });

  define("read_windows", async function read_windows(requests) {
    const ranges = new Map();
    const order = batch(requests, 64).map(tuple => {
      check(Array.isArray(tuple) && tuple.length === 3, "expected [path,start,end]");
      const [path, start, end] = tuple;
      check(string(path) && Number.isSafeInteger(start) && start > 0 &&
        Number.isSafeInteger(end) && end >= start, "expected inclusive positive line bounds");
      if (!ranges.has(path)) ranges.set(path, []);
      return [path, ranges.get(path).push([start, end]) - 1];
    });
    const rows = await read_files([...ranges.keys()], { line_ranges: Object.fromEntries(ranges) });
    const byPath = new Map(rows.map(row => [row.path, row]));
    const windows = order.map(([path, i]) => {
      const row = byPath.get(path);
      if (row.status === BatchStatus.Rejected) return { path, status: row.status, reason: row.reason };
      const window = row.value.line_windows[i];
      return { path, status: window.requested_end === undefined ? WindowStatus.Complete : WindowStatus.Clipped,
        source_sha256: row.value.initial.source_sha256, ...window };
    });
    return { rows, windows, complete: windows.every(w => w.status === WindowStatus.Complete) };
  });

  define("json_columns", async function json_columns(paths, pointers) {
    const inputs = distinct(paths, 32);
    const fields = distinct(pointers, 64);
    check(fields.every(p => p !== "" && jsonPointer(p)) &&
      inputs.length * fields.length <= 64, "expected up to 64 non-root JSON selections total");
    const selectors = fields.map(pointer => ({ kind: "json_pointer", pointer }));
    const rows = await read_files(inputs, {
      selectors_by_path: Object.fromEntries(inputs.map(p => [p, selectors])),
    });
    const files = rows.map(row => {
      const { path } = row;
      if (row.status === BatchStatus.Rejected) return { path, status: row.status, reason: row.reason };
      const receipt = row.value.initial;
      const parts = new Map(receipt.results.map(part => [part.selector.pointer, part]));
      const values = fields.map(pointer => {
        const part = parts.get(pointer);
        check(part != null && selectorComplete(part) && Object.hasOwn(part, "value"),
          "incomplete JSON projection", rows);
        return part.value;
      });
      return { path, status: row.status, source_sha256: receipt.source_sha256, values };
    });
    return { rows, fields, files, complete: files.every(f => f.status === BatchStatus.Fulfilled) };
  });

  // These operations use exact delivered strings, not fresh source or proof.
  // Keep even a zero count bound to the path and source of the full read.
  const scanLiterals = (rows, terms, visit) => {
    const needles = distinct(terms, 64);
    const inputs = batch(rows, 32);
    check(inputs.length * needles.length <= 512 && needles.every(s => s.isWellFormed()),
      "expected at most 512 file/literal pairs");
    return inputs.map(row => {
      const text = full_read_text(row);
      const { source_sha256, environment_id } = row.value.initial;
      const hits = needles.map(needle => {
        let count = 0;
        for (let at = text.indexOf(needle); at >= 0; at = text.indexOf(needle, at + needle.length)) {
          if (visit) visit(text, needle, at, count);
          ++count;
        }
        return { needle, count };
      });
      return { path: row.path, environment_id, source_sha256, hits };
    });
  };
  define("literal_counts", function literal_counts(rows, terms) {
    return scanLiterals(rows, terms);
  });

  define("literal_context", function literal_context(rows, needle, radius = 80, limit = 20) {
    check(Number.isInteger(radius) && radius >= 0 && radius <= 4096 &&
      Number.isInteger(limit) && limit > 0 && limit <= 100, "invalid literal radius or per-file limit");
    let remaining = 1024 * 1024;
    return batch(rows, 32).map(row => {
      const excerpts = [];
      const [file] = scanLiterals([row], [needle], (text, term, at, index) => {
        if (index >= limit) return;
        let start = Math.max(0, at - radius);
        let end = Math.min(text.length, at + term.length + radius);
        if (start && /[\uDC00-\uDFFF]/.test(text[start])) --start;
        if (end < text.length && /[\uDC00-\uDFFF]/.test(text[end])) ++end;
        remaining -= end - start;
        check(remaining >= 0, "narrow the excerpt scope");
        excerpts.push({ at, start, end, text: text.slice(start, end) });
      });
      const { hits, ...source } = file;
      return { ...source, count: hits[0].count, omitted: hits[0].count - excerpts.length, excerpts };
    });
  });

  define("stream_lines", function stream_lines(command, stream, terms, limit = 100) {
    const needles = distinct(terms, 32);
    check((stream === "stdout" || stream === "stderr") && Number.isInteger(limit) &&
      limit > 0 && limit <= 1000 && needles.every(s => !/[\r\n]/.test(s)), "invalid stream selection");
    check(command?.streams_complete === true && typeof command[stream] === "string" &&
      command.session_id == null && Number.isInteger(command.exit_code),
      "expected a settled command with complete separate streams", command);
    const lines = [];
    let line = 0, matched = 0;
    for (const [text] of command[stream].matchAll(/[^\n]*\n|[^\n]+$/g)) {
      ++line;
      if (needles.some(s => text.includes(s))) {
        ++matched;
        if (lines.length < limit) lines.push({ line, text });
      }
    }
    return { stream, exit_code: command.exit_code, scanned: line, matched, omitted: matched - lines.length, lines };
  });
}
