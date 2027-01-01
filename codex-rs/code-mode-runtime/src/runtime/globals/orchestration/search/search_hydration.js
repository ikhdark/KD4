// Hydrate and verify the requested search rows within the native selection limits.
const {EnclosureStatus, StructuralExtensions} = statuses;
const maxHydratedFiles = 8;
// A hit takes at most two of the native owner's 64 selectors.
const maxHydratedMatches = 32;

async function hydrateSearch(sorted, hydrationHits, {enclosing, context_lines}, read = capability("read_file")) {
  const hydration = { complete: true, truncated: false, files_read: 0,
    max_files: maxHydratedFiles, max_matches_per_file: maxHydratedMatches,
    max_bytes_per_file: 1024 * 1024 };
  const encoder = new TextEncoder();
  // Reserve slots before dispatch. A failed read never discards a
  // sibling or changes the selected file set.
  const hydrateFile = createSearchHydrator({hydrationHits, enclosing, context_lines, read, encoder});
  const selected = new Set();
  for (const entry of sorted) {
    if (selected.size >= maxHydratedFiles) break;
    if (!entry.binary && entry.path && hydrationHits.get(entry)?.length) selected.add(entry);
  }
  hydration.files_read = selected.size;
  // All started native calls settle before propagating an unexpected
  // processing error. Ordinary per-file read errors remain in the rows.
  // At most eight are in flight; a slot refills as soon as its read ends.
  await __codex_bounded_in_order(sorted, maxHydratedFiles,
    entry => hydrateFile(entry, selected.has(entry)));
  for (const entry of sorted) {
    hydration.complete &&= entry.hydration.complete;
    hydration.truncated ||= entry.hydration.truncated;
  }
  return hydration;
}

function supportsEnclosure(path) {
  const dot = path.lastIndexOf(".");
  return dot >= 0 && StructuralExtensions.includes(path.slice(dot + 1).toLowerCase());
}

// Native results may coalesce neighboring byte selectors. Both consumers
// require the exact binding and complete delivery, not a nearby candidate.
function deliveredEnclosure(source, binding, line) {
  const span = binding?.resolved_selectors?.[0];
  if (span?.kind !== "bytes" || binding.resolved_selectors.length !== 1 ||
      binding.parse_complete !== true || binding.syntax_error ||
      !(binding.start_line <= line && line <= binding.end_line)) return;
  const item = source.results?.find(part => selectorComplete(part) &&
    typeof part.text === "string" && part.canonical_range?.start <= span.start &&
    part.canonical_range.end >= span.end);
  if (item) return {span, item};
}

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
      const structural = enclosing && supportsEnclosure(entry.path);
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
              selectorOmitted(row.status)))) {
          // The incomplete union cannot establish the requested coverage.
          // Retain it on drift or a failed split; don't combine snapshots.
          const revision = liveFileRevision(source);
          if ((!revision && !source.source_sha256) || !source.canonical_uri) {
            reasons.push("source_unavailable");
          } else {
            const split = await read({ path: entry.path, selectors,
              ...(revision && { if_file_revision: revision }) });
            if (!split.canonical_uri ||
                (revision ? !liveFileRevision(split) : !split.source_sha256)) {
              reasons.push("source_unavailable");
            } else if (source.canonical_uri !== split.canonical_uri ||
                (revision ? revision !== split.file_revision || liveFileLength(source) !== liveFileLength(split) :
                  source.source_sha256 !== split.source_sha256 || source.canonical_sha256 !== split.canonical_sha256)) {
              reasons.push("source_changed");
            } else {
              source = entry.source = split;
            }
          }
        }
        // Offsets alone do not establish line identity: an equal-size edit
        // before a hit can move the same bytes onto another line.
        const verified = new Set();
        const byLine = new Map(hits.map(hit => [hit.line, hit]));
        for (const row of source.results ?? []) {
          if (!selectorComplete(row) || row.selector?.kind !== "lines" ||
              typeof row.text !== "string" || !row.canonical_range) continue;
          const {start, end} = row.canonical_range;
          const bytes = encoder.encode(row.text);
          if (bytes.length !== end - start) continue;
          let at = 0;
          let line = row.selector.start;
          while (at < bytes.length) {
            const lf = bytes.indexOf(10, at);
            const next = lf < 0 ? bytes.length : lf + 1;
            const hit = byLine.get(line);
            if (hit) {
              const expected = encoder.encode(hit.text);
              if (start + at === hit.start && next - at === expected.length &&
                  expected.every((byte, i) => byte === bytes[at + i])) {
                verified.add(line);
              } else if (!reasons.includes("source_changed")) reasons.push("source_changed");
            }
            at = next;
            ++line;
          }
        }
        // An explicit enclosing selector is strict, but search hydration
        // can use the requested line context where a complete index has
        // no item. Keep the native receipt (including its errors) intact.
        let selectionComplete = source.complete === true;
        const contextOnly = [];
        if (structural) {
          const spans = new Map();
          const bound = new Set();
          for (const binding of source.selector_bindings ?? []) {
            const hit = selectors[binding.selector_index];
            if (hit?.kind !== "enclosing") continue;
            if (!verified.has(hit.line)) continue;
            const delivered = deliveredEnclosure(source, binding, hit.line);
            if (!delivered) {
              if (!reasons.includes("enclosing_incomplete")) reasons.push("enclosing_incomplete");
              continue;
            }
            const {span: range} = delivered;
            bound.add(hit.line);
            const key = range.start + ":" + range.end;
            if (!spans.has(key)) spans.set(key, { start: range.start, end: range.end, lines: [] });
            spans.get(key).lines.push(hit.line);
          }
          entry.enclosures = [...spans.values()];
          // Explicit selection stays strict. Only a native complete miss
          // with delivered line context may satisfy search hydration.
          const errors = source.selector_errors ?? [];
          const covered = request => request?.kind === "lines" && source.results?.some(row =>
            selectorComplete(row) && typeof row.text === "string" && row.selector?.kind === "lines" &&
            row.selector.start <= request.start && row.selector.end >= Math.min(request.end, source.total_lines));
          for (const error of errors) {
            const hit = selectors[error.selector_index];
            if (hit?.kind === "enclosing" && error.enclosure_status === EnclosureStatus.NotFound &&
                error.parse_complete === true && !error.selector_excerpt &&
                error.selector?.kind === "enclosing" && error.selector.line === hit.line &&
                hit.line <= source.total_lines && covered(selectors[error.selector_index - 1]))
              contextOnly.push(hit.line);
          }
          if (errors.length) {
            selectionComplete = errors.length === contextOnly.length &&
              !source.selector_errors_omitted && !source.selector_bindings_omitted &&
              !source.continuation && source.results?.every(row =>
                selectorComplete(row) && typeof row.text === "string" && !row.continuation) &&
              selectors.every(request => request.kind === "enclosing" || covered(request));
          }
          if (hits.some(hit => !bound.has(hit.line) && !contextOnly.includes(hit.line))) {
            selectionComplete = false;
          }
        }
        if (!selectionComplete) reasons.push("selection_incomplete");
        truncated ||= source.continuation != null || source.results?.some(row =>
          selectorOmitted(row.status) ||
          row.continuation != null) === true;
        entry.matches_verified = verified.size;
        const misses = contextOnly.filter(line => verified.has(line));
        if (misses.length) entry.context_only_lines = misses;
        if (verified.size !== hits.length && !reasons.includes("source_changed"))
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
