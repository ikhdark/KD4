// Adapters over native readers. No context or history is removed.
// No new authority is granted, and no producer or source is reopened on restore.
(() => {
  const hash = value => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
  const tool = name => {
    const call = resolve_tool(name);
    if (typeof call !== "function") throw new TypeError(`required tool unavailable: ${name}`);
    return call;
  };
  const fail = (message, evidence) => {
    const error = new Error(`read_context: ${message}`);
    error.evidence = evidence;
    throw error;
  };
  const complete = initial => initial?.complete === true &&
    Array.isArray(initial.results) && initial.results.length > 0 &&
    initial.results.every(row => row.status === "ok" && row.complete === true);
  const hasOwner = r => typeof r?.canonical_uri === "string" && typeof r.environment_id === "string";
  const sameOwner = (a, b) => hasOwner(a) && a.canonical_uri === b?.canonical_uri && a.environment_id === b.environment_id;
  // Native JSON selectors compare object fields by name, not insertion order.
  // Keep array order and every value (including nested selector options) in the key.
  const key = query => JSON.stringify([
    query.path, query.detail, query.selectors ?? null,
  ], (_, value) => value && typeof value === "object" && !Array.isArray(value)
    ? Object.fromEntries(Object.keys(value).sort().map(name => [name, value[name]]))
    : value);
  // A successful recheck can seed the next recheck without retaining or
  // serializing the original body. This is not a new acquisition receipt.
  const freshness = new WeakMap();
  const rememberUnchanged = (result, queryKey, prior) => {
    const { canonical_uri, environment_id, source_sha256 } = prior;
    freshness.set(result, { queryKey, prior: { canonical_uri, environment_id, source_sha256 } });
    return result;
  };

  Object.defineProperty(globalThis, "read_context", {
    value: async function read_context(path, options = {}) {
      if (!options || typeof options !== "object" || Array.isArray(options) ||
          Reflect.ownKeys(options).some(key => !["selectors", "preview_lines", "previous", "detail"].includes(key)))
        throw new TypeError("read_context expects local read options");
      let { selectors } = options;
      const { preview_lines, previous,
        detail = selectors !== undefined ? "ranges" : preview_lines !== undefined ? "preview" : "full",
      } = options;
      if (typeof path !== "string" || !path || /^(?:context|skill):/.test(path))
        throw new TypeError("read_context requires a filesystem path");
      if (!["ranges", "preview", "full", "defer"].includes(detail))
        throw new TypeError("read_context detail must be ranges, preview, full or defer");
      if (detail === "ranges") {
        if (!Array.isArray(selectors) || !selectors.length)
          throw new TypeError("ranges requires native read_file selectors");
        selectors = JSON.parse(JSON.stringify(selectors));
      } else if (selectors !== undefined) {
        throw new TypeError("selectors is only valid for ranges");
      }
      if (detail === "preview") {
        if (!Number.isSafeInteger(preview_lines) || preview_lines < 1)
          throw new TypeError("preview requires a positive preview_lines");
        selectors = [{ kind: "lines", start: 1, end: preview_lines }];
      } else if (preview_lines !== undefined) {
        throw new TypeError("preview_lines is only valid for preview");
      }

      const query = { path, detail, selectors };
      const queryKey = key(query);
      const refreshed = freshness.get(previous);
      const acquired = previous?.initial;
      const prior = detail === "defer" ? undefined :
        refreshed?.queryKey === queryKey ? refreshed.prior :
        previous?.query && key(previous.query) === queryKey &&
        previous.selection_complete === true && acquired?.unchanged !== true &&
        hash(acquired?.source_sha256) && hasOwner(acquired) &&
        (detail === "full" ? previous.file_complete === true : complete(acquired))
          ? acquired : undefined;
      if (detail === "full") {
        const [row] = await read_files([path], {
          full: true,
          ...(prior && { refresh_hashes: Object.fromEntries([[path, prior.source_sha256]]) }),
        });
        if (row.status !== "fulfilled") throw row.reason;
        const result = row.value;
        const receipt = { ...result, query, selection_complete: result.file_complete === true };
        if (!result.unchanged) return receipt;
        if (!sameOwner(prior, result.initial))
          fail("freshness receipt did not identify the previous owner", result);
        return rememberUnchanged(receipt, queryKey, prior);
      }

      const initial = await tool("read_file")({
        path, selectors: detail === "defer" ? [{ kind: "bytes", start: 0, end: 1 }] : selectors,
        ...(prior && { if_source_hash: prior.source_sha256 }),
      });
      if (initial?.unchanged === true) {
        if (!sameOwner(prior, initial) || initial.source_sha256 !== prior.source_sha256 ||
            initial.complete !== false || initial.retained_bytes !== 0 ||
            initial.artifact_id || !Array.isArray(initial.results) || initial.results.length !== 0)
          fail("inconsistent freshness receipt", initial);
        return rememberUnchanged(
          { query, initial, pages: [], selection_complete: false, unchanged: true }, queryKey, prior,
        );
      }

      if (detail === "defer") {
        const sha256 = initial?.canonical_sha256 ?? initial?.source_sha256;
        const bytes = initial?.canonical_bytes;
        if (!complete(initial) || initial.retained_artifact_complete !== true ||
            typeof initial.artifact_id !== "string" || !initial.artifact_id ||
            !hash(sha256) || !Number.isSafeInteger(bytes) || bytes < 1)
          fail("no complete native snapshot; use full or ranges", initial);
        return { artifact_id: initial.artifact_id, sha256, bytes };
      }
      return { query, initial, pages: [], selection_complete: complete(initial) };
    },
  });

  Object.defineProperty(globalThis, "search_context", {
    value: async function search_context(pattern, { owners = [], consumers = [], ...options } = {}) {
      if (!Array.isArray(owners) || !Array.isArray(consumers) || options.preferred_paths !== undefined)
        throw new TypeError("search_context takes owners and consumers instead of preferred_paths");
      const preferred_paths = [...new Set([...owners, ...consumers])];
      if (preferred_paths.length > 32 || preferred_paths.some(path => typeof path !== "string" || !path))
        throw new TypeError("search_context requires at most 32 distinct, nonempty result paths");
      if (preferred_paths.length && (options.hydrate === false || options.count_only === true))
        throw new TypeError("search_context preferences require hydration");
      // On continuation the cursor owns the original hydration choice.
      const hydrate = options.hydrate ?? (options.cursor === undefined ? options.count_only !== true : undefined);
      return search_files(pattern, { ...options, hydrate,
        ...(preferred_paths.length && { preferred_paths }) });
    },
  });

  Object.defineProperty(globalThis, "restore_context", {
    value: async function restore_context({ artifact_id, sha256, bytes }, selectors) {
      if (!hash(sha256) || !Number.isSafeInteger(bytes) || bytes < 1)
        throw new TypeError("restore_context requires the complete deferred snapshot locator");
      const selected = await select_output({ artifact_id, selectors }, {
        expected_sha256: sha256, expected_bytes: bytes,
      });
      if (selected.initial.historical_authenticity !== "authenticated")
        fail("restoration did not return an authenticated snapshot", selected);
      return selected;
    },
  });

  Object.defineProperty(globalThis, "pack_context_rows", {
    value: function pack_context_rows(rows, columns) {
      if (!Array.isArray(rows) || !Array.isArray(columns) || !columns.length ||
          new Set(columns).size !== columns.length || columns.some(key => typeof key !== "string"))
        throw new TypeError("pack_context_rows requires rows and distinct string columns");
      if (!rows.length || rows.some(row => !row || Array.isArray(row) || typeof row !== "object" ||
          Object.keys(row).length !== columns.length ||
          columns.some(key => !Object.prototype.propertyIsEnumerable.call(row, key) || row[key] === undefined)))
        return rows;
      return { columns: [...columns], rows: rows.map(row => columns.map(key => row[key])) };
    },
  });
})();
