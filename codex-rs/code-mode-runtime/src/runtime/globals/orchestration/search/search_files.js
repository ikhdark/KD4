function installSearchFiles({fail, integer, capped, bytes, capability}) {
  Object.defineProperty(globalThis, "search_files", {
    value: __codex_paginate_search(async function search_files(
      pattern,
      {
        path = ".",
        glob = [],
        ignore_case = false,
        fixed = Array.isArray(pattern),
        hidden = false,
        no_ignore = false,
        lines = false,
        max_per_file = 10,
        force_fresh = false,
        hydrate = false,
        enclosing = false,
        context_lines = 3,
        max_hydrated_files = 8,
        preferred_paths = [],
        count_only = false,
        overlapping = false,
        match_context = 0,
      } = {},
      paged = false,
    ) {
      // The native search operation uses fixed ripgrep argv, never a shell.
      // Structured results stay in the cell until printed.
      const multi = Array.isArray(pattern);
      const semantics = __codex_search_semantics(pattern, { fixed, ignore_case, overlapping });
      const patterns = (multi ? pattern : [pattern]).map((value, index) => {
        const item = typeof value === "string" ? { id: String(index), pattern: value } : value;
        if (!item || typeof item.id !== "string" || !item.id ||
          typeof item.pattern !== "string" || !item.pattern ||
          ((multi || overlapping) && bytes(item.pattern) > 1024))
          throw new TypeError("patterns require a nonempty id and 1–1024 UTF-8 bytes, without newlines or lone surrogates");
        if (item.pattern.includes("\0") ||
          /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(item.pattern))
          throw new TypeError("patterns cannot contain NUL or lone surrogates; argv must preserve the supplied text");
        if (fixed && item.pattern.includes("\n"))
          throw new TypeError("fixed-string search requires single-line text; use an array for separate literal patterns");
        return { id: item.id, pattern: item.pattern };
      });
      if ((!multi && typeof pattern !== "string") || patterns.length < 1 ||
        patterns.length > 64 || new Set(patterns.map(p => p.id)).size !== patterns.length)
        throw new TypeError("search_files requires a string or 1–64 literal patterns with unique ids");
      if (count_only && (lines || hydrate || enclosing))
        throw new TypeError("count_only cannot include lines or hydration");
      integer(match_context, 0, 1000, "match_context");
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
      const globs = typeof glob === "string" ? [glob] : glob;
      if (
        !Array.isArray(globs) ||
        globs.length > 64 ||
        globs.some((g) => typeof g !== "string" || !g)
      ) {
        throw new TypeError(
          "glob must be a nonempty string or at most 64 nonempty strings",
        );
      }
      for (const [name, value] of Object.entries({
        hidden,
        no_ignore,
        lines,
        force_fresh,
        hydrate,
        enclosing,
        count_only,
      })) {
        if (typeof value !== "boolean")
          throw new TypeError(`${name} must be boolean`);
      }
      integer(max_per_file, 1, 1000, "max_per_file");
      context_lines = capped(context_lines, 20);
      integer(context_lines, 0, 20, "context_lines");
      integer(max_hydrated_files, 1, 32, "max_hydrated_files");
      if (!Array.isArray(preferred_paths) || preferred_paths.length > 32 ||
          preferred_paths.some(path => typeof path !== "string" || !path.trim()))
        throw new TypeError("preferred_paths must be an array of at most 32 nonempty search-result paths");
      hydrate ||= enclosing;
      lines ||= hydrate || match_context > 0;
      const excerpts = match_context ? createMatchExcerpts(match_context) : undefined;
      const jsonSearch = lines || multi || count_only || overlapping;
      const literal = fixed && (multi || overlapping);
      const classify = createLiteralClassifier(patterns, literal, ignore_case, overlapping);
      // Extend the existing authorized snapshot/structure owner, not rg's
      // previews: one bounded read per file, normalized/deduplicated selectors,
      // whole-source hashes and immutable recovery for oversized selections.
      const read = hydrate ? capability("read_file") : undefined;
      const inspect = __codex_native_search();
      // Fixed flags keep the record format independent of user configuration:
      // Search NUL-containing files as text: otherwise rg can silently stop at
      // a NUL without a per-file JSON event, even for a negative result.
      const args = [
        "--no-config",
        "--text",
        "--color",
        "never",
        "--null",
        "--path-separator",
        "/",
        "--with-filename",
      ];
      args.push(ignore_case ? "--ignore-case" : "--case-sensitive");
      if (literal && ignore_case) args.push("--no-unicode");
      if (fixed) args.push("--fixed-strings");
      if (hidden) args.push("--hidden");
      if (no_ignore) args.push("--no-ignore");
      for (const g of globs) args.push("--glob", g);
      // One lookahead distinguishes an exact limit from omitted matches; it is
      // never included in legacy counts, previews or hydration selections.
      args.push(...(jsonSearch
        ? ["--json", ...(lines && !paged ? ["--max-count", String(max_per_file + 1)] : [])]
        : ["--count", "--stats"]));
      // Only the producer needs the literal union. Keep the complete
      // ordered ID list for classification, including deliberate aliases.
      const probes = [...new Set(patterns.map(item => item.pattern))];
      for (const probe of probes) args.push("--regexp", probe);
      args.push("--", ...new Set(paths));
      const scopeOptions = { path: paths, glob: globs, hidden, no_ignore, lines, max_per_file,
        ...(paged ? { page_size: null } : {}) };
      const evidence = { program: "rg", args, semantics,
        coverage: { complete: false, scope: __codex_search_scope(scopeOptions) } };
      try {
        evidence.result = await inspect({
          operation: "search", arguments: {
            paths: [...new Set(paths)], patterns: probes, globs,
            fixed, ignore_case, ascii_case: literal && ignore_case, hidden, no_ignore,
            json: jsonSearch, ...(!jsonSearch ? { count_stats: true } : {}),
            ...(lines && !paged && jsonSearch ? { max_count: max_per_file + 1 } : {}),
          },
        });
      } catch (cause) {
        evidence.cause = cause;
        const refusal = cause?.tool_failure;
        if (refusal?.dispatch_state === ToolDispatchState.NotAdmitted) {
          // A dispatch refusal says nothing about rg. Keep the native status
          // accessible to paged and direct callers as well as the scope evidence.
          throw Object.assign(new Error(`search_files not dispatched: ${refusal.message}`, { cause }),
            { tool_failure: refusal, evidence });
        }
        const capture = refusal?.details;
        if (capture?.search_backend === "native_file_search" &&
            capture.capture_failure === "exact_capture_overflow") {
          evidence.result = capture;
          evidence.coverage = { ...capture.coverage,
            scope: __codex_search_scope(scopeOptions, capture) };
          evidence.delivery = capture.delivery;
          evidence.recovery = capture.captures;
          fail("search output exceeded exact capture; recover retained prefixes, then narrow paths or globs", evidence);
        }
        fail(
          `search_files could not run rg (ripgrep): ${cause?.message ?? cause}`,
          evidence,
        );
      }
      const result = evidence.result;
      if (result?.execution_suppressed === true || result?.session_id != null)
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
      // Running observations are display packets. Only the terminal carries
      // exact cumulative streams; intermediate packets need not be complete.
      if (result.streams_complete !== true ||
        typeof result.stdout !== "string" ||
        (result.stderr != null && typeof result.stderr !== "string")) {
        evidence.coverage = { complete: false, lower_bound: true,
          scope, scope_exhausted: null,
          result_limit_hit: null, read_errors: { present: code === 2 ? true : null },
          reasons: ["exact_capture_incomplete"] };
        evidence.delivery = { complete: false, truncated: true, exact_capture_complete: false };
        fail(
          "search output exceeded exact capture; narrow path or glob, or omit lines",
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
        const stats = /\r?\n\d+ matches\r?\n(\d+) matched lines\r?\n(\d+) files contained matches\r?\n(\d+) files searched\r?\n\d+ bytes printed\r?\n\d+ bytes searched\r?\n\d+\.\d+ seconds spent searching\r?\n\d+\.\d+ seconds total\r?\n$/.exec(result.stdout);
        if (stats) summary = { matched_lines: Number(stats[1]),
          searches_with_match: Number(stats[2]), searches: Number(stats[3]) };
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
        const commandOutput = result.stdout;
        let openPath;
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
            continue;
          }
          if (openPath !== eventPath) unparsed = true;
          if (event.type === "end") {
            ++rawMatchingFiles;
            openPath = undefined;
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
              if (prior !== record && identity(JSON.parse(prior).data) !== identity(data)) unparsed = true;
              continue;
            }
            seen.set(data.line_number, recordOffset);
            if (lines && !paged && entry.count >= max_per_file) {
              entry.capped = true;
              files.set(key, entry);
              continue;
            }
            const counts = literal ? classify(data.lines.text.replace(/\n$/, "")) : [data.submatches?.length];
            if (counts.some(count => !Number.isSafeInteger(count) || count < 0)) {
              unparsed = true;
              continue;
            }
            counts.forEach((count, index) => {
              entry.pattern_counts[index].occurrences += count;
              entry.pattern_counts[index].matching_lines += Number(count > 0);
            });
            if (hydrate) {
              const hits = hydrationHits.get(entry) ?? [];
              hydrationHits.set(entry, hits);
              // Context plus enclosing uses at most the owner's 64 selectors.
              if (hits.length < 32)
                hits.push({ line: data.line_number, start: data.absolute_offset,
                  text: data.lines.text });
            }
            const windows = excerpts?.rows(data.line_number, text, data.submatches);
            if (windows) {
              entry.lines.push(...windows);
            } else if (lines) {
              let start = 0;
              let end = Math.min(text.length, text.length > 240 ? 239 : 240);
              if (text.length > 240 && Array.isArray(data.submatches)) {
                const hit = data.submatches.find((match) =>
                  Number.isSafeInteger(match.start) && match.start >= 0);
                if (hit) {
                  // rg offsets count UTF-8 bytes, not JavaScript code units.
                  let offset = 0, at = 0;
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
              const truncated = start > 0 || end < text.length;
              const preview = (start ? "…" : "") + text.slice(start, end) +
                (end < text.length ? "…" : "");
              if (paged || entry.count < max_per_file) {
                entry.lines.push({
                  line: data.line_number,
                  text: preview,
                  pattern_counts: counts.flatMap((count, index) => count ? [{ id: patterns[index].id, occurrences: count }] : []),
                  ...(truncated ? { truncated: true,
                    line_byte_start: bytes(text.slice(0, start)),
                    line_byte_end: bytes(text.slice(0, end)),
                    omitted_prefix: start > 0, omitted_suffix: end < text.length } : {}),
                });
              }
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
      const counts = jsonSearch ? {
        occurrences: sorted.reduce((sum, entry) => sum + entry.pattern_counts.reduce((n, p) => n + p.occurrences, 0), 0),
        matching_lines: sorted.reduce((sum, entry) => sum + entry.count, 0),
        matching_files: sorted.filter(entry => entry.count > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      } : undefined;
      const pattern_counts = jsonSearch ? patterns.map((item, index) => ({
        ...item,
        occurrences: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].occurrences, 0),
        matching_lines: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].matching_lines, 0),
        matching_files: sorted.filter(entry => entry.pattern_counts[index].matching_lines > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      })) : undefined;
      let hydration;
      if (hydrate) {
        hydration = { complete: true, truncated: false, files_read: 0,
          max_files: max_hydrated_files, max_matches_per_file: 32,
          max_bytes_per_file: 1024 * 1024 };
        const encoder = new TextEncoder();
        // Reserve priority-ordered slots before dispatch. A failed read
        // never discards a sibling or changes the selected file set.
        const rank = new Map();
        const priorityKey = path => keyFor(path).replaceAll("\\", "/");
        for (const path of preferred_paths) {
          const key = priorityKey(path);
          if (!rank.has(key)) rank.set(key, rank.size);
        }
        const priority = entry => entry.path === undefined ? rank.size : rank.get(priorityKey(entry.path)) ?? rank.size;
        const order = rank.size ? [...sorted].sort((left, right) =>
          priority(left) - priority(right)) : sorted;
        const hydrateFile = createSearchHydrator({hydrationHits, enclosing, context_lines, read, encoder});
        const selected = new Set();
        for (const entry of order) {
          if (selected.size >= max_hydrated_files) break;
          if (!entry.binary && entry.path && hydrationHits.get(entry)?.length) selected.add(entry);
        }
        hydration.files_read = selected.size;
        // All started native calls settle before propagating an unexpected
        // processing error. Ordinary per-file read errors remain in the rows.
        // At most eight are in flight; a slot refills as soon as its read ends.
        await __codex_bounded_in_order(order, 8,
          entry => hydrateFile(entry, selected.has(entry)));
        for (const entry of order) {
          hydration.complete &&= entry.hydration.complete;
          hydration.truncated ||= entry.hydration.truncated;
        }
      }
      const previewTruncated = sorted.some(entry => entry.lines?.some(line => line.truncated));
      const delivery = { complete: !previewTruncated && (!hydration || hydration.complete),
        truncated: previewTruncated || hydration?.truncated === true,
        exact_capture_complete: true, preview_truncated: previewTruncated,
        hydration_truncated: hydration?.truncated === true };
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
            overlapping, cross_pattern_overlaps: "independent",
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
    }),
  });
}
