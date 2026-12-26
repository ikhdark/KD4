// Select a whole diagnostic independently of which physical line matched.
const CARGO_SITE_LIMIT = "Hydration limit: 32 sources and 64 sites per call. Cover the original diagnostic matches in bounded partitions. If filters cannot express disjoint partitions, read exact ranges of this saved log to locate remaining sites. Report sites that remain uninspected.";
// SGR decoration is presentation, not part of a filename or warning code.
function* cargoDiagnostics(body, filter) {
  const re = filter instanceof RegExp ? new RegExp(filter.source, filter.flags) : null;
  const matches = value => {
    if (!re) return value.includes(filter);
    re.lastIndex = 0;
    return re.test(value);
  };
  const lines = body.replace(/^\uFEFF/, "").replace(/\x1b\[[\d;:]*m/g, "").split(/\r?\n/);
  for (let i = 0; i < lines.length;) {
    const start = i++;
    const header = lines[start];
    const short = /^(.+\.rs):(\d+):\d+:\s+(?:warning|error)\b/.exec(header);
    const headerOnly = /^(?:warning|error)(?:\[[^\]]+\])?:/.test(header);
    if (!short && !headerOnly && !/^.+:\s+(?:warning|error)(?:\[[^\]]+\])?:/.test(header)) continue;
    const arrow = headerOnly && /^\s*-->\s+(.+\.rs):(\d+):\d+\s*$/.exec(lines[i]);
    if (arrow) i++;
    // Only rustc excerpts and related notes belong to the header. In
    // particular, Cargo's indented Checking/Finished rows start other work.
    if (headerOnly) {
      while (i < lines.length &&
          /^\s*(?:(?:\d+\s*)?\||(?:-->|:::)\s|(?:=\s*)?(?:note|help):|=\s)/.test(lines[i])) i++;
    }
    const group = lines.slice(start, i);
    if (group.some(matches) || matches(group.join("\n")))
      yield {start, group, site:short || arrow};
  }
}

// Native selectors can coalesce adjacent or nested byte ranges. A sibling
// miss does not invalidate complete, independently bound spans in the receipt.
function cargoSourceItems(row, requested, output) {
  const source = row.value?.initial ?? row.reason?.evidence?.initial;
  output.push(row.path + (source?.source_sha256 ? " @" + source.source_sha256.slice(0, 12) : ""));
  const seen = new Set();
  for (const [index, {line}] of requested.entries()) {
    const binding = source?.selector_bindings?.find(b => b.selector_index === index);
    const delivered = deliveredEnclosure(source, binding, line);
    if (!delivered?.item.text) {
      const failure = source?.selector_errors?.find(e => e.selector_index === index);
      const reason = failure?.message ?? (source?.selector_errors?.length ? null : row.reason?.message);
      output.push("unresolved line " + line + (reason ? ": " + reason : ""));
      continue;
    }
    const {span, item} = delivered;
    const key = span.start + ":" + span.end;
    if (seen.has(key)) continue;
    seen.add(key);
    const range = item.canonical_range;
    let body = item.text;
    if (span.start !== range.start || span.end !== range.end) {
      const bytes = new TextEncoder().encode(body);
      body = new TextDecoder("utf-8", {fatal:true, ignoreBOM:true})
        .decode(bytes.subarray(span.start - range.start, span.end - range.start));
    }
    if (binding.qualified_name) output.push(binding.qualified_name);
    output.push(numberedSourceText(body, binding.start_line));
  }
}

function cargoPath(value) {
  return value.replaceAll("\\", "/").replace(/^\/\/\?\/UNC\//i, "//")
    .replace(/^\/\/\?\//, "").replace(/^(?:\.\/)+/, "");
}

// Resolve only local Rust sites in a report the caller has selected. The
// report supplies locations, never commands, permissions or source revisions.
Object.defineProperty(globalThis, "show_cargo_diagnostics", {
  value: async function show_cargo_diagnostics(report, filter = /./) {
    if (typeof report !== "string" || !report.trim() ||
        !(typeof filter === "string" || filter instanceof RegExp))
      throw new TypeError("expected a report path or unique path glob and literal or RegExp filter");
    const list = resolveNativeTool("inspect_files", "list");
    if (typeof list !== "function")
      throw new TypeError("show_cargo_diagnostics requires inspect_files/list");
    const inventory = args => list({operation:"list", arguments:{
      path:".", include_ignored:true, include_hidden:true, ...args,
    }});
    const pattern = cargoPath(report);
    const parts = pattern.split("/");
    const first = parts.findIndex(part => /[*?]/.test(part));
    if (first !== -1) {
      if (pattern.includes(":") || parts.some(part => !part || part === "." || part === ".."))
        throw new TypeError("expected a cwd-relative Cargo report glob");
      const tail = parts.slice(first);
      const found = await inventory({
        path:parts.slice(0, first).join("/") || ".",
        include_paths:[tail.join("/")], include_metadata:true,
        // Prune below the last possible match instead of charging unrelated
        // descendants against the depth and traversal limits.
        ...(tail.includes("**") ? {max_depth:64} : {
          max_depth:tail.length - 1,
          exclude_directory_paths:[tail.map(() => "*").join("/")],
        }),
      });
      const [entry] = found.entries;
      if (!found.complete || found.entries.length !== 1 ||
          entry.kind !== "file" || entry.metadata?.is_symlink !== false) {
        text({report, complete:false, candidates:found.entries.map(e => e.path),
          listing_complete:found.complete, errors:found.errors, unexplored:found.unexplored});
        return;
      }
      report = entry.path;
    }
    const [log] = await read_files([report], {full:true, intent:first === -1 ? "exact" : "confined"});
    if (log.reason?.evidence?.initial?.read_mode === ReadMode.UnsupportedText) {
      throw Object.assign(new Error(log.reason.message +
        "; Cargo diagnostics require plain text (use --color never for colored reports)"),
        {evidence:log.reason.evidence});
    }
    const body = full_read_text(log);
    let cwd;
    const sites = new Map();
    const output = [report + " @" + log.value.source_sha256.slice(0, 12) +
      " (filtered from " + log.value.initial.total_lines + " lines; source is current, not build-pinned)"];
    let count = 0;
    for (const {start, group, site} of cargoDiagnostics(body, filter)) {
      output.push(numberedSourceText(group.join("\n"), start + 1));
      if (!site) continue;
      let path = cargoPath(site[1]);
      if (/^(?:[A-Za-z]:|\/)/.test(path)) {
        if (cwd === undefined) {
          const root = await inventory({exclude_directories:["*"], max_entries:1});
          cwd = cargoPath(root.path).replace(/\/?$/, "/");
        }
        if (path.startsWith(cwd)) path = path.slice(cwd.length);
      }
      const number = Number(site[2]);
      const invalid = path.split("/").some(part => !part || /[<>:"|?*\x00-\x1f]|[. ]$/.test(part) ||
        /^(?:con|prn|aux|nul|com[1-9]|lpt[1-9])(?:\.|$)/i.test(part));
      if (invalid || !path.endsWith(".rs") || !Number.isSafeInteger(number) || number < 1) {
        output.push("unresolved site: not a local Rust source location");
        continue;
      }
      if (!sites.has(path)) sites.set(path, new Set());
      const numbers = sites.get(path);
      if (!numbers.has(number)) count++;
      numbers.add(number);
    }
    if (!count || sites.size > 32 || count > 64) {
      output.push(count
        ? CARGO_SITE_LIMIT
        : "No matching local Rust sites");
      text(output.join("\n"));
      return;
    }

    // Authorize each automatic open at the handle, not by checking names
    // from a prior walk. Missing files and links stay unresolved.
    const selectors = new Map();
    for (const [path, numbers] of sites)
      selectors.set(path, Array.from(numbers, line => ({kind:"enclosing", line})));
    const rows = await read_files([...selectors.keys()], {
      intent:"confined", selectors_by_path:Object.fromEntries(selectors),
    });
    for (const row of rows) cargoSourceItems(row, selectors.get(row.path), output);
    text(output.join("\n"));
  },
});
