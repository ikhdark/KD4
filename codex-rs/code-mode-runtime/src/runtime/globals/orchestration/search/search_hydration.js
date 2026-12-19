function createSearchHydrator({hydrationHits, enclosing, context_lines, read, encoder}) {
  const hydrateFile = async (entry, canRead) => {
    const hits = hydrationHits.get(entry) ?? [];
    const reasons = [];
    let truncated = false;
    if (entry.binary || !entry.path || !hits.length) {
      reasons.push("source_unavailable");
    } else if (!canRead) {
      reasons.push("file_limit");
      truncated = true;
    } else {
      // Match the native structural parser's source extensions (code_sections.rs).
      const structural = enclosing && /\.(rs|py|js|mjs|cjs|jsx|ts|mts|cts|tsx|ps1|psm1)$/i.test(entry.path);
      if (enclosing && !structural) reasons.push("enclosing_unsupported");
      if (entry.count > hits.length) {
        reasons.push("match_limit");
        truncated = true;
      }
      const selectors = hits.flatMap(hit => [
        { kind: "lines", start: Math.max(1, hit.line - context_lines),
          end: hit.line + context_lines },
        ...(structural ? [{ kind: "enclosing", line: hit.line }] : []),
      ]);
      // Structural selector bindings refer to the original request indices.
      // Keep the unmerged requests: native normalization can intentionally
      // decline an oversized union so that smaller windows remain usable.
      let windows = selectors;
      if (!structural && selectors.length > 1) {
        windows = [];
        for (const row of selectors) {
          const last = windows.at(-1);
          if (last && row.start >= last.start && row.start <= last.end + 1)
            last.end = Math.max(last.end, row.end);
          else windows.push({ ...row });
        }
      }
      try {
        let source = entry.source = await read({ path: entry.path, selectors: windows });
        if (windows.length < selectors.length && source.complete !== true &&
            (source.continuation != null || source.results?.some(row =>
              row.status === "selector_too_large" || row.status === "aggregate_omitted"))) {
          // The incomplete union cannot establish the requested coverage.
          // Retain it on drift or a failed split; don't combine snapshots.
          const split = await read({ path: entry.path, selectors });
          if (source.source_sha256 && source.source_sha256 === split.source_sha256 &&
              source.canonical_sha256 === split.canonical_sha256 &&
              source.canonical_uri && source.canonical_uri === split.canonical_uri &&
              source.environment_id && source.environment_id === split.environment_id)
            source = entry.source = split;
          else reasons.push("source_changed");
        }
        // An explicit enclosing selector is strict, but search hydration
        // can use the requested line context where a complete index has
        // no item. Keep the native receipt (including its errors) intact.
        let selectionComplete = source.complete === true;
        if (structural) {
          const spans = new Map();
          const contextOnly = [];
          const bound = new Set();
          for (const binding of source.selector_bindings ?? []) {
            const hit = selectors[binding.selector_index];
            const range = binding.resolved_selectors?.[0];
            if (hit?.kind !== "enclosing" || range?.kind !== "bytes" ||
                !source.results?.some(row => row.status === "ok" && row.complete === true &&
                  typeof row.text === "string" && row.canonical_range?.start <= range.start &&
                  row.canonical_range.end >= range.end)) continue;
            if (binding.parse_complete !== true || binding.syntax_error === true) {
              if (!reasons.includes("enclosing_incomplete")) reasons.push("enclosing_incomplete");
              continue;
            }
            bound.add(hit.line);
            const key = range.start + ":" + range.end;
            if (!spans.has(key)) spans.set(key, { start: range.start, end: range.end, lines: [] });
            spans.get(key).lines.push(hit.line);
          }
          entry.enclosures = [...spans.values()];
          // Match only the complete-index miss emitted by structure.rs;
          // ambiguity, parser recovery, timeouts and omissions stay failures.
          const errors = source.selector_errors ?? [];
          for (const error of errors) {
            const hit = selectors[error.selector_index];
            if (hit?.kind !== "enclosing" || error.parse_complete !== true ||
                error.selector?.line !== hit.line || error.selector.kind !== "enclosing") continue;
            const miss = `no enclosing code item at line ${hit.line}`;
            if (error.message === miss ||
                error.message === miss + " Candidates are nearby code items, not verified enclosures.")
              contextOnly.push(hit.line);
          }
          if (contextOnly.length) {
            entry.context_only_lines = contextOnly;
            selectionComplete = errors.length === contextOnly.length &&
              !source.selector_errors_omitted && !source.selector_bindings_omitted &&
              !source.continuation && source.results?.every(row =>
                row.complete === true && row.status === "ok" && typeof row.text === "string") &&
              selectors.every(request => request.kind === "enclosing" ||
                source.results.some(({ selector }) => selector.kind === "lines" &&
                  selector.start <= request.start && selector.end >= Math.min(request.end, source.total_lines)));
          }
          if (hits.some(hit => !bound.has(hit.line) && !contextOnly.includes(hit.line))) {
            selectionComplete = false;
          }
        }
        if (!selectionComplete) reasons.push("selection_incomplete");
        truncated ||= source.continuation != null || source.results?.some(row =>
          ["selector_too_large", "aggregate_omitted"].includes(row.status) ||
          row.continuation != null) === true;
        // rg and read_file observe mutable files at different instants.
        // Bind only exact hit bytes at their original UTF-8 offsets to
        // this hash; never stamp the rg previews with an unverified hash.
        const ranges = (source.results ?? []).filter(row =>
          row.status === "ok" && typeof row.text === "string" && row.canonical_range
        ).map(row => ({ ...row.canonical_range, bytes: encoder.encode(row.text) }));
        let verified = 0;
        for (const hit of hits) {
          if (!Number.isSafeInteger(hit.start) || hit.start < 0) continue;
          const expected = encoder.encode(hit.text);
          const range = ranges.find(range => range.start <= hit.start &&
            range.end >= hit.start + expected.length);
          if (!range) continue;
          const offset = hit.start - range.start;
          if (expected.every((byte, i) => byte === range.bytes[offset + i])) ++verified;
          else if (!reasons.includes("source_changed")) reasons.push("source_changed");
        }
        entry.matches_verified = verified;
        if (verified !== hits.length && !reasons.includes("source_changed"))
          reasons.push("match_unavailable");
      } catch (cause) {
        reasons.push("read_error");
        entry.hydration_error = { message: cause?.message ?? String(cause),
          ...(cause?.tool_failure ? { tool_failure: cause.tool_failure } : {}) };
      }
    }
    entry.hydration = { complete: reasons.length === 0, truncated, reasons,
      matches_selected: entry.source ? hits.length : 0,
      matches_omitted: entry.count - (entry.source ? hits.length : 0) };
  };
  return hydrateFile;
}
