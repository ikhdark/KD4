// Expand history only. Never dispatch a directory row or infer a producer's
// outcome from a successful read of the containing cell.
function installRecoveryDirectory({ bytes, fail, nativeIsArray, nativeStringify }) {
  const version = 1;
  const columns = ["call_id_suffix", "tool_name", "artifact_id", "canonical_bytes",
    "canonical_sha256", "summary_or_null"];
  const parse = JSON.parse;
  const select = globalThis.select_output;
  const record = value => value !== null && typeof value === "object" && !nativeIsArray(value);
  const nonempty = value => typeof value === "string" && value.length > 0;

  function directoryText(selection, selector) {
    const { initial, pages } = selection;
    if (initial.historical_authenticity !== Authenticity.Authenticated)
      fail("recovery_directory: expected an authenticated cell artifact", selection);
    if (selector.kind === "json_pointer") {
      const [part] = initial.results;
      if (pages.length || initial.results.length !== 1 || part.selector?.pointer !== selector.pointer ||
          typeof part.value !== "string")
        fail("recovery_directory: expected an intact text item", selection);
      return part.value;
    }
    let offset = selector.start;
    const chunks = [];
    const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
    for (const page of [initial, ...pages]) {
      for (const part of page.results) {
        if (selectorOmitted(part.status)) continue;
        const range = part.canonical_range;
        if (!selectorComplete(part) || range?.start !== offset || range.end > selector.end ||
            range.end - offset !== part.exact_bytes)
          fail("recovery_directory: noncontiguous directory bytes", selection);
        offset = range.end;
        try {
          // Text parts are independently valid UTF-8. Flush any preceding
          // binary fragments before crossing that boundary.
          if (typeof part.text === "string") {
            if (bytes(part.text) !== part.exact_bytes) throw new RangeError();
            chunks.push(decoder.decode(), part.text);
          } else {
            const data = Uint8Array.fromBase64(part.data_base64, { lastChunkHandling: "strict" });
            if (data.length !== part.exact_bytes) throw new RangeError();
            chunks.push(decoder.decode(data, { stream: offset !== selector.end }));
          }
        } catch { fail("recovery_directory: invalid directory bytes", selection); }
      }
    }
    if (offset !== selector.end) fail("recovery_directory: missing directory bytes", selection);
    return chunks.join("");
  }

  Object.defineProperty(globalThis, "recovery_directory", {
    value: async function recovery_directory(input) {
      let directory = input;
      let source_thread_id;
      const locator = input?.nested_result_directory;
      let evidence = input;
      if (locator !== undefined) {
        const { kind, start, end, pointer } = locator?.selector ?? {};
        const route = input.recovery?.arguments;
        const id = input.artifact_id ?? route?.artifact_id;
        const selector = kind === "bytes" && Number.isSafeInteger(start) && Number.isSafeInteger(end) &&
            start >= 0 && end > start ? { kind, start, end } :
          kind === "json_pointer" && typeof pointer === "string" && /^\/\d+\/text$/.test(pointer)
            ? { kind, pointer } : null;
        if (locator?.version !== version || !nonempty(id) || !selector ||
            (route?.artifact_id !== undefined && route.artifact_id !== id))
          fail("recovery_directory: invalid version or locator", input);
        source_thread_id = route?.source_thread_id ?? input.source_thread_id;
        evidence = await select({ artifact_id: id, source_thread_id, selectors: [selector] },
          { expected_sha256: input.canonical_sha256, expected_bytes: input.canonical_bytes });
        directory = directoryText(evidence, selector);
      }
      if (typeof directory === "string") {
        try {
          directory = parse(directory, (_, value, context) =>
            typeof value === "number" && !Number.isSafeInteger(value) && /^-?[0-9]+$/.test(context.source)
              ? BigInt(context.source) : value);
        } catch { fail("recovery_directory: expected intact directory JSON", evidence); }
      }
      const rows = directory?.nested_result_recovery_directory;
      const header = directory?.read_rows;
      if (!nativeIsArray(rows) || (header !== undefined &&
          ((header?.version !== undefined && header.version !== version) || header?.failed !== false ||
           !nonempty(header.call_id_prefix) || nativeStringify(header.columns) !== nativeStringify(columns))))
        fail("recovery_directory: invalid directory or read_rows header", evidence);
      return rows.map(row => {
        // Inline results, pending retention, failures and nonstandard routes
        // keep every field and their original status, even in a mixed batch.
        if (record(row) && nonempty(row.call_id) && nonempty(row.tool_name)) {
          const outcome = row.outcome, recovery = outcome?.recovery, args = recovery?.arguments;
          if (!source_thread_id || recovery?.tool !== "read_tool_output" || !record(args) ||
              args.source_thread_id != null || args.artifact_id !== outcome.artifact_id) return row;
          return {...row, outcome: {...outcome, recovery: {...recovery,
            arguments: {...args, source_thread_id}}}};
        }
        if (!header || !nativeIsArray(row) || row.length !== columns.length)
          fail("recovery_directory: invalid row", evidence);
        const [suffix, tool, id, size, digest, summary] = row;
        if (!nonempty(suffix) || !nonempty(tool) || !nonempty(id) || !Number.isSafeInteger(size) ||
            size <= 0 || typeof digest !== "string" || !/^[a-f0-9]{64}$/.test(digest) ||
            (summary !== null && !record(summary)))
          fail("recovery_directory: invalid compact read", evidence);
        const recovery = { tool: "read_tool_output", arguments: { artifact_id: id,
          ...(source_thread_id ? {source_thread_id} : {}),
          selectors: [{ kind: "bytes", start: 0, end: size }] } };
        return { call_id: header.call_id_prefix + suffix, tool_name: tool, failed: false,
          outcome: { artifact_id: id, canonical_bytes: size, canonical_sha256: digest,
            ...(summary === null ? {} : { summary }), recovery } };
      });
    },
  });
}
