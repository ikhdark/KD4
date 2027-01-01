// Search result parsing and coverage over exact native streams or guarded match records.
// `clip` says where the text lies if the producer sent only the part around the first match:
// its byte offset in the line, and the bytes of the whole line.
function searchWindow(text, submatches, bytes, clip) {
  const [base, total] = clip ?? [0, 0];
  let start = 0;
  let end = Math.min(text.length, text.length > 240 ? 239 : 240);
  if ((text.length > 240 || clip) && Array.isArray(submatches)) {
    const hit = submatches.find((match) =>
      Number.isSafeInteger(match.start) && match.start >= 0);
    if (hit) {
      // rg offsets count UTF-8 bytes, not JavaScript code units.
      let offset = base, at = 0;
      while (at < text.length && offset < hit.start) {
        const cp = text.codePointAt(at);
        offset += cp < 128 ? 1 : cp < 2048 ? 2 : cp < 65536 ? 3 : 4;
        at += cp > 65535 ? 2 : 1;
      }
      if (offset === hit.start) {
        start = Math.max(0, at - 80);
        if (start && /[\uDC00-\uDFFF]/.test(text[start])) --start;
        // Move only as far as needed to keep the whole first
        // match, without counting UTF-8 byte offsets as JS indices.
        const match = hit.match?.text;
        if (typeof match === "string" && match.length <= 238 &&
            at + match.length > start + 238 && text.startsWith(match, at)) {
          start = at + match.length - 238;
          if (/[\uDC00-\uDFFF]/.test(text[start])) ++start;
        }
        end = Math.min(text.length, start + 238);
      }
    }
  }
  if (end < text.length && /[\uDC00-\uDFFF]/.test(text[end])) --end;
  const line_byte_start = base + bytes(text.slice(0, start));
  const line_byte_end = base + bytes(text.slice(0, end));
  const omitted_prefix = line_byte_start > 0;
  const omitted_suffix = end < text.length || line_byte_end < total;
  return {
    text: (omitted_prefix ? "…" : "") + text.slice(start, end) + (omitted_suffix ? "…" : ""),
    ...(omitted_prefix || omitted_suffix
      ? { truncated: true, line_byte_start, line_byte_end, omitted_prefix, omitted_suffix } : {}),
  };
}

function searchRow(line, { text, ...truncation }, counts, patterns) {
  return {
    line,
    text,
    pattern_counts: counts.flatMap((count, index) => count ? [{ id: patterns[index].id, occurrences: count }] : []),
    ...truncation,
  };
}

function searchPreview(line, text, submatches, counts, patterns, bytes) {
  return searchRow(line, searchWindow(text, submatches, bytes), counts, patterns);
}

function searchDelivery(files, hydration, excerptsOmitted, projected) {
  const previewTruncated = files.some(entry => entry.lines?.some(line => line.truncated));
  return { complete: !previewTruncated && !excerptsOmitted && (!hydration || hydration.complete),
    truncated: previewTruncated || excerptsOmitted > 0 || hydration?.truncated === true,
    exact_capture_complete: !projected, ...(projected && { match_records_complete: true }),
    preview_truncated: previewTruncated,
    ...(excerptsOmitted > 0 && { excerpts_omitted: excerptsOmitted }),
    hydration_truncated: hydration?.truncated === true };
}

// The scan keeps one compact tuple per line: its preview, or for hydration the exact
// text that the source is checked against. Expand only the rows being delivered.
async function materializeSearchPage(result, files, options, bytes) {
  const patterns = result.pattern_counts;
  const literal = Array.isArray(result.pattern);
  const classify = createLiteralClassifier(patterns, literal, options.ignore_case);
  const hydrationHits = new Map();
  for (const entry of files) {
    const hits = [];
    hydrationHits.set(entry, hits);
    entry.lines = entry.lines.map(row => {
      if (typeof row[1] === "object") {
        if (options.hydrate && row[3] && hits.length < maxHydratedMatches) hits.push(row[3]);
        return searchRow(row[0], row[1], row[2], patterns);
      }
      const [line, start, text, occurrences, first] = row;
      if (options.hydrate && hits.length < maxHydratedMatches) hits.push({ line, start, text });
      const counts = literal ? classify(text.replace(/\n$/, "")) : [occurrences];
      return searchPreview(line, text.replace(/\r?\n$/, ""), first ? [first] : [], counts, patterns, bytes);
    });
  }
  const hydration = options.hydrate ? await hydrateSearch(files, hydrationHits, options) : undefined;
  return { delivery: searchDelivery(files, hydration, 0, true),
    ...(hydration && { hydration, truncated: hydration.truncated }) };
}

function installSearchFiles({fail, integer, capped, bytes, capability}) {
  Object.defineProperty(globalThis, "search_files", {
    value: installSearchRequests(async function search_files(
      pattern,
      {
        path = ".",
        glob: globs,
        ignore_case = false,
        fixed = Array.isArray(pattern),
        hidden,
        no_ignore = false,
        lines = false,
        max_per_file = boundedLinesPerFile,
        hydrate = false,
        enclosing = false,
        context_lines = 3,
        count_only = false,
        match_context = 0,
      } = {},
      everyMatch = false,
    ) {
      // The native search operation uses fixed ripgrep argv, never a shell.
      // Structured results stay in the cell until printed.
      const multi = Array.isArray(pattern);
      const semantics = __codex_search_semantics(pattern, { fixed, ignore_case });
      const patterns = (multi ? pattern : [pattern]).map((value, index) => {
        const item = typeof value === "string" ? { id: String(index), pattern: value } : value;
        if (!item || typeof item.id !== "string" || !item.id ||
          typeof item.pattern !== "string" || !item.pattern ||
          (multi && bytes(item.pattern) > 1024))
          throw new TypeError("patterns require a nonempty id and 1–1024 UTF-8 bytes, without newlines or lone surrogates");
        if (item.pattern.includes("\0") || !item.pattern.isWellFormed())
          throw new TypeError("patterns cannot contain NUL or lone surrogates; argv must preserve the supplied text");
        if (fixed && item.pattern.includes("\n"))
          throw new TypeError("fixed-string search requires single-line text; use an array for separate literal patterns");
        return { id: item.id, pattern: item.pattern };
      });
      if ((!multi && typeof pattern !== "string") || patterns.length < 1 ||
        patterns.length > 64 || new Set(patterns.map(p => p.id)).size !== patterns.length)
        throw new TypeError("search_files requires a string or 1–64 literal patterns with unique ids");
      if (count_only && (lines || hydrate || enclosing)) {
        const conflict = `count_only cannot include lines or hydration; use result:"${SearchResult.Count}" without line options for totals or result:"${SearchResult.Lines}" for previews`;
        throw new TypeError(conflict);
      }
      if (match_context && (count_only || hydrate || enclosing))
        throw new TypeError("match_context cannot be combined with count_only or hydration");
      const paths = typeof path === "string" ? [path] : path;
      if (
        !Array.isArray(paths) ||
        paths.length < 1 ||
        paths.length > 32 ||
        paths.some((p) => typeof p !== "string" || !p.trim())
      ) {
        throw new TypeError(
          "path must be a nonempty string or 1–32 nonempty strings",
        );
      }
      context_lines = capped(context_lines, 20);
      hydrate ||= enclosing;
      lines ||= hydrate || match_context > 0;
      const excerpts = match_context ? createMatchExcerpts(match_context) : undefined;
      // rg's own totals cover one pattern in one path. Overlapping paths and
      // pattern unions need the matching lines to count each only once.
      const jsonSearch = lines || multi || (count_only && new Set(paths).size > 1);
      const literal = fixed && multi;
      const classify = createLiteralClassifier(patterns, literal, ignore_case);
      const read = hydrate ? capability("read_file") : undefined;
      const inspect = __codex_native_search();
      // Record the request as intent, not a reconstruction of the native launcher's argv.
      // Only the producer needs the literal union. Keep the complete
      // ordered ID list for classification, including deliberate aliases.
      const intent = {
        operation: "search", arguments: {
          paths: [...new Set(paths)], patterns: [...new Set(patterns.map(item => item.pattern))], globs,
          fixed, ignore_case, ascii_case: literal && ignore_case, hidden, no_ignore,
          json: jsonSearch, ...(!jsonSearch ? { count_stats: true } : {}),
          ...(everyMatch ? { project_matches: true } : {}),
          // A list of literals is counted in the whole line, and hydration checks it.
          ...(everyMatch && !hydrate && !literal ? { preview_matches: true } : {}),
          // One lookahead distinguishes an exact limit from omitted matches; it is
          // never included in counts, previews or hydration selections.
          ...(lines && !everyMatch ? { max_count: max_per_file + 1 } : {}),
        },
      };
      const scopeOptions = { path: paths, glob: globs, hidden, no_ignore,
        ...(lines && !everyMatch && { line_limit: max_per_file }) };
      const evidence = { intent, semantics,
        coverage: { complete: false, scope: __codex_search_scope(scopeOptions) } };
      try {
        evidence.result = await inspect(intent);
      } catch (cause) {
        throw __codex_search_failure(cause, "search_files", scopeOptions, evidence);
      }
      const result = evidence.result;
      if (result?.session_id != null)
        fail("native search did not return a fresh search receipt", evidence);
      // 1 is ripgrep's no-match status; 2 reports errors, possibly beside partial results.
      const code = result?.exit_code;
      const scope = __codex_search_scope(scopeOptions, result);
      if (code !== 0 && code !== 1 && code !== 2) {
        fail(
          typeof result === "string"
            ? `rg did not run: ${result}`
            : `rg failed (exit_code=${code ?? "unknown"})`,
          evidence,
        );
      }
      // Projected records are not raw stdout. Require the producer's
      // completion receipt for the representation that was requested.
      const commandOutput = everyMatch ? result.match_records : result.stdout;
      if ((everyMatch ? result.match_records_complete : result.streams_complete) !== true ||
        typeof commandOutput !== "string" ||
        (result.stderr != null && typeof result.stderr !== "string")) {
        evidence.coverage = { complete: false, lower_bound: true,
          scope, scope_exhausted: null,
          result_limit_hit: null, read_errors: { present: code === 2 ? true : null },
          reasons: ["exact_capture_incomplete"] };
        evidence.delivery = { complete: false, truncated: true, exact_capture_complete: false };
        fail(
          `search output did not provide exact capture. ${searchCaptureRecovery}`,
          evidence,
        );
      }
      const errors = (result.stderr ?? "")
        .split("\n")
        .map((line) => line.trimEnd())
        .filter(Boolean);
      // Keep producer diagnostics separate from representation/hydration errors.
      // rg does not provide a structured unreadable-file count; do not invent it.
      const readErrors = { present: code === 2 || errors.length > 0,
        diagnostics: errors.slice(0, 20), omitted_diagnostics: Math.max(0, errors.length - 20) };
      const files = new Map();
      const occurrences = new Map();
      const hydrationHits = new Map();
      const normalizePath = (file) => file.replace(/^(\.\/)+/, "");
      const keyFor = __codex_search_path_key(scope);
      let unparsed = false;
      let binary = false;
      let summary;
      let rawMatchingLines = 0, rawMatchingFiles = 0;
      let filesSearched = null;
      if (!jsonSearch) {
        // Keep the compact NUL-delimited count stream. Only a terminal
        // --stats block, not exit 1 alone, establishes traversal on a miss.
        const stats = /\r?\n(\d+) matches\r?\n(\d+) matched lines\r?\n(\d+) files contained matches\r?\n(\d+) files searched\r?\n\d+ bytes printed\r?\n\d+ bytes searched\r?\n\d+\.\d+ seconds spent searching\r?\n\d+\.\d+ seconds total\r?\n$/.exec(result.stdout);
        if (stats) summary = { matches: Number(stats[1]), matched_lines: Number(stats[2]),
          searches_with_match: Number(stats[3]), searches: Number(stats[4]) };
        let offset = 0;
        while (offset < (stats?.index ?? result.stdout.length)) {
          const nul = result.stdout.indexOf("\0", offset);
          const end = result.stdout.indexOf("\n", nul + 1);
          if (nul <= offset || end < 0) {
            unparsed = true;
            break;
          }
          const file = normalizePath(result.stdout.slice(offset, nul));
          const count = result.stdout.slice(nul + 1, end).replace(/\r$/, "");
          if (!/^\d+$/.test(count)) {
            unparsed = true;
            break;
          }
          const observed = Number(count);
          if (!Number.isSafeInteger(observed) || observed <= 0) {
            unparsed = true;
            break;
          }
          ++rawMatchingFiles;
          rawMatchingLines += observed;
          const key = keyFor(file);
          const previous = files.get(key);
          if (previous && previous.count !== observed) unparsed = true;
          files.set(key, {
            path: previous && previous.path < file ? previous.path : file,
            count: Math.max(previous?.count ?? 0, observed),
          });
          offset = end + 1;
        }
      } else {
        let openPath, openPathData;
        if (result.regex_rejected !== true && !commandOutput.endsWith("\n")) unparsed = true;
        const recordAt = (offset) => {
          const end = commandOutput.indexOf("\n", offset);
          return end < 0 ? commandOutput.slice(offset) : commandOutput.slice(offset, end);
        };
        const identity = data => JSON.stringify([
          data.absolute_offset ?? null, data.lines.text.replace(/\r?\n$/, ""), data.submatches ?? null,
        ]);
        for (let offset = 0; offset < commandOutput.length;) {
          const recordOffset = offset;
          const record = recordAt(offset);
          offset += record.length + 1;
          if (!record.trim()) continue;
          let event;
          try {
            event = JSON.parse(record);
          } catch {
            unparsed = true;
            continue;
          }
          // The producer elides the repeated path only inside a checked
          // begin/end group. Keep unsupported events on the ordinary path.
          const projected = everyMatch && Array.isArray(event) ? event : null;
          if (projected) {
            const [line_number, absolute_offset, text, count, first, clip] = projected;
            if ((clip ? projected.length !== 6 || clip.length !== 2 || !clip.every(Number.isSafeInteger) : projected.length !== 5) ||
                !Number.isSafeInteger(absolute_offset) ||
                absolute_offset < 0 || !Number.isSafeInteger(count) || count < 0) {
              unparsed = true;
              continue;
            }
            event = { type: "match", data: { path: openPathData, line_number,
              absolute_offset, lines: { text }, submatches: first ? [first] : [] } };
          }
          if (
            !["begin", "match", "context", "end", "summary"].includes(
              event?.type,
            )
          ) {
            unparsed = true;
            continue;
          }
          const data = event.data;
          if (summary !== undefined) unparsed = true; // duplicate or non-final summary
          if (event.type === "summary") {
            if (openPath !== undefined) unparsed = true;
            summary = data?.stats ?? null;
            continue;
          }
          // The fixed JSON mode emits a begin/end group per matching
          // input. Validate framing before merging overlapping paths.
          const eventPath = data?.path?.text ?? data?.path?.bytes;
          if (typeof eventPath !== "string") unparsed = true;
          if (event.type === "begin") {
            if (openPath !== undefined) unparsed = true;
            openPath = eventPath;
            openPathData = data?.path;
            continue;
          }
          if (openPath !== eventPath) unparsed = true;
          if (event.type === "end") {
            ++rawMatchingFiles;
            openPath = undefined;
            openPathData = undefined;
          }
          if (event.type === "match") ++rawMatchingLines;
          if (
            event.type !== "match" &&
            !(event.type === "end" && data?.binary_offset != null)
          )
            continue;
          // Byte-encoded paths cannot be losslessly represented by the string path
          // API. Retain their encoding as partial evidence rather than invent a path.
          const file =
            typeof data?.path?.text === "string"
              ? normalizePath(data.path.text)
              : null;
          if (file === null && typeof data?.path?.bytes !== "string") {
            unparsed = true;
            continue;
          }
          const key =
            file === null ? `bytes:${data.path.bytes}` : `text:${keyFor(file)}`;
          const entry = files.get(key) ?? {
            ...(file === null
              ? { path_bytes: data.path.bytes }
              : { path: file }),
            count: 0,
            ...(lines ? { lines: [] } : {}),
            pattern_counts: patterns.map(({ id }) => ({ id, occurrences: 0, matching_lines: 0 })),
          };
          if (file === null) unparsed = true;
          else if (file < entry.path) entry.path = file;
          if (event.type === "end") {
            binary = entry.binary = true;
          } else if (
            Number.isSafeInteger(data?.line_number) && data.line_number > 0 &&
            typeof data.lines?.text === "string"
          ) {
            const text = data.lines.text.replace(/\r?\n$/, "");
            const seen = occurrences.get(key) ?? new Map();
            occurrences.set(key, seen);
            const previous = seen.get(data.line_number);
            if (previous !== undefined) {
              // Keep only offsets into the immutable capture; compare full
              // normalized identities only for actual overlapping observations.
              const prior = recordAt(previous);
              if (prior !== record && (projected || prior.startsWith("[") || identity(JSON.parse(prior).data) !== identity(data))) unparsed = true;
              continue;
            }
            seen.set(data.line_number, recordOffset);
            if (lines && !everyMatch && entry.count >= max_per_file) {
              entry.capped = true;
              files.set(key, entry);
              continue;
            }
            const excerptMatches = literal ? excerpts?.capture() : undefined;
            const counts = literal
              ? classify(data.lines.text.replace(/\n$/, ""), excerptMatches?.record)
              : [projected ? projected[3] : data.submatches?.length];
            if (counts.some(count => !Number.isSafeInteger(count) || count < 0)) {
              unparsed = true;
              continue;
            }
            counts.forEach((count, index) => {
              entry.pattern_counts[index].occurrences += count;
              entry.pattern_counts[index].matching_lines += Number(count > 0);
            });
            if (everyMatch) {
              const shown = hydrate ? undefined : searchWindow(text, data.submatches, bytes, projected?.[5]);
              // An uncut line can be checked against its source without another scan.
              entry.lines.push(!hydrate
                ? [data.line_number, shown, counts, shown.truncated ? undefined
                  : { line: data.line_number, start: data.absolute_offset, text: data.lines.text }]
                : projected ?? [data.line_number, data.absolute_offset, data.lines.text,
                  data.submatches?.length, data.submatches?.[0] ?? null]);
              ++entry.count;
              files.set(key, entry);
              continue;
            }
            if (hydrate) {
              const hits = hydrationHits.get(entry) ?? [];
              hydrationHits.set(entry, hits);
              // Context plus enclosing uses at most the owner's 64 selectors.
              if (hits.length < maxHydratedMatches)
                hits.push({ line: data.line_number, start: data.absolute_offset,
                  text: data.lines.text });
            }
            const windows = excerpts?.rows(data.line_number, text, data.submatches, excerptMatches?.offsets);
            if (windows) {
              entry.lines.push(...windows);
            } else if (lines) {
              entry.lines.push(searchPreview(data.line_number, text, data.submatches, counts, patterns, bytes));
            }
            entry.count++;
          } else {
            unparsed = true;
            if (typeof data.lines?.bytes === "string")
              entry.binary = binary = true;
          }
          files.set(key, entry);
        }
      }
      // Compare producer totals before deduplication, per-file limits or
      // literal classification. A hit may be usable even on a partial scan.
      if (Number.isSafeInteger(summary?.searches) && summary.searches >= 0)
        filesSearched = summary.searches;
      const validSummary = filesSearched !== null && summary.matched_lines === rawMatchingLines &&
        summary.searches_with_match === rawMatchingFiles && filesSearched >= rawMatchingFiles &&
        rawMatchingFiles >= files.size && (rawMatchingLines > 0) === (rawMatchingFiles > 0);
      if ((code === 0 && !rawMatchingLines) || (code === 1 && rawMatchingLines)) unparsed = true;
      if (unparsed)
        errors.push(
          "Some positive or unsupported rg output could not be represented; this is not a complete match set.",
        );
      const sorted = [...files.values()].sort((a, b) => {
        const left = a.path ?? a.path_bytes,
          right = b.path ?? b.path_bytes;
        return left < right ? -1 : left > right ? 1 : 0;
      });
      const limitHit = sorted.some(entry => entry.capped === true);
      // Exhaustion describes traversal, not successful reads or full delivery.
      const scopeExhausted = validSummary && !limitHit && !unparsed && !binary;
      const searchComplete = scopeExhausted && filesSearched > 0 && !readErrors.present;
      const counted = jsonSearch || count_only;
      const totals = {
        matching_lines: sorted.reduce((sum, entry) => sum + entry.count, 0),
        matching_files: sorted.filter(entry => entry.count > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      };
      const pattern_counts = !counted ? undefined : patterns.map((item, index) => jsonSearch ? {
        ...item,
        occurrences: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].occurrences, 0),
        matching_lines: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].matching_lines, 0),
        matching_files: sorted.filter(entry => entry.pattern_counts[index].matching_lines > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      } : { ...item, occurrences: summary?.matches ?? totals.matching_lines, ...totals });
      const counts = counted ? {
        occurrences: pattern_counts.reduce((sum, item) => sum + item.occurrences, 0),
        ...totals,
      } : undefined;
      const hydration = hydrate && !everyMatch
        ? await hydrateSearch(sorted, hydrationHits, { enclosing, context_lines }, read) : undefined;
      const delivery = searchDelivery(sorted, hydration, excerpts?.summary.omitted ?? 0, everyMatch);
      return {
        pattern,
        ...(result.regex_rejected === true ? {regex_rejected:true, exit_code:code, stderr:result.stderr} : {}),
        ...(count_only ? {} : { files: sorted }),
        file_count: sorted.length,
        match_count: sorted.reduce((sum, entry) => sum + entry.count, 0),
        search_complete: searchComplete,
        coverage: { complete: searchComplete, lower_bound: !searchComplete,
          scope,
          observed: { files_searched: filesSearched, matching_files: sorted.length,
            file_paths: "matching_files_only; nonmatching_and_inaccessible_paths_not_enumerated",
            complete: searchComplete },
          scope_exhausted: scopeExhausted, result_limit_hit: limitHit, read_errors: readErrors,
          reasons: [ ...(readErrors.present ? ["search_error"] : []), ...(limitHit ? ["line_limit"] : []),
            ...(!validSummary ? [summary === undefined ? "missing_summary" : "invalid_summary"] : []),
            ...(filesSearched === 0 ? ["no_files_searched"] : []),
            ...(unparsed ? ["unrepresentable_output"] : []), ...(binary ? ["binary"] : []) ] },
        semantics: { ...semantics, ...(counts ? {
            cross_pattern_overlaps: "independent",
            occurrences: "sum_per_pattern", matching_lines: "union", matching_files: "union" } : {}) },
        ...(counts ? { counts, pattern_counts } : {}),
        ...(excerpts ? { match_excerpts: excerpts.summary } : {}),
        delivery,
        complete: searchComplete && (!hydration || hydration.complete),
        ...(hydration ? { hydration,
          truncated: limitHit || hydration.truncated } : {}),
        ...(errors.length ? { errors: errors.slice(0, 20) } : {}),
        // The host's advisory for this search, such as existing paths near a
        // guessed one that rg could not open. Dropping it cost another search.
        ...(typeof result.repair === "string" && result.repair
          ? { hint: result.repair }
          : {}),
      };
    }, {integer, capped, bytes}),
  });
}
