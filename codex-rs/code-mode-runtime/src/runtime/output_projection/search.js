  function registerSourceRows(value, root, results) {
    const trustedFrame = attributionRealmIntact();
    const rows = (values, path) => {
      set(values, {recipeRoot: root, path, fragment: 'rows', root: value, trustedFrame});
      values.forEach((row, i) => {
        if (row === null || typeof row !== 'object') return;
        const rowPath = [...path, i];
        set(row, {recipeRoot: root, path: rowPath, fragment: 'row', root: value, trustedFrame});
        registerStructuredViews(value, row);
        if (row.selector?.kind === 'search' && isArray(row.value?.hydrated_ranges))
          rows(row.value.hydrated_ranges, [...rowPath, 'value', 'hydrated_ranges']);
      });
    };
    rows(results, ['results']);
  }
  // Search transformations consume structured rows, never final [source ...]
  // frames. Leave unchanged children at their original identities so the
  // normal display traversal can still attribute and frame their bodies.
  function registerSearchDisplay(value, original, context) {
    const routine = routineSearch(original);
    if ((!routine && !isArray(original?.files)) || !inert(value, new Set()) || !same(value, original)) return;
    const paged = hasOwn(original, 'pagination');
    const multipattern = isArray(original.pattern);
    const files = value.files?.map(file => {
      if (file === null || typeof file !== 'object' || isArray(file)) return file;
      const display = {...file};
      let changed = routine && !multipattern && dropSinglePatternCounts(display);
      if (paged && isSafeInteger(context) && context >= 0 &&
          file.hydration?.complete === true && file.source?.complete === true &&
          file.source.delivered_selection_complete === true) {
        const source = projectPageSource(file, context);
        if (source !== undefined) { display.source = source; changed = true; }
      }
      if (multipattern && isArray(file.pattern_counts)) {
        display.pattern_counts = file.pattern_counts.map(item => {
          if (!item || typeof item !== 'object' || !hasOwn(item, 'pattern')) return item;
          const {pattern, ...count} = item;
          changed = true;
          return count;
        });
      }
      if (original.complete === true) {
        const ranges = projectSearchLineRanges(display);
        changed ||= ranges;
        if (!paged) {
          if (multipattern && projectSparseFileCounts(display, original.pattern_counts))
            changed = true;
          if (file.source) {
            if (projectVerifiedPreviews(display, file)) changed = true;
          } else if (projectUniformSearchPreviews(display, ranges) ||
                     (multipattern && projectMixedSearchCounts(display))) {
            changed = true;
          }
        }
      }
      if (routine && foldPlainLines(display)) changed = true;
      return changed ? display : file;
    });
    const paths = files && original.complete === true && !paged && !hasOwn(value, 'file_paths')
      ? projectSearchPaths(files) : undefined;
    if (routine || paths || files.some((file, index) => file !== value.files[index])) {
      const projected = paths ? {file_paths: paths.file_paths, ...value, files: paths.files}
        : files ? {...value, files} : {...value};
      if (routine) compactRoutineSearch(projected, original, multipattern);
      set(value, {original, projected, searchContext: context});
    }
  }
  // A search that ran cleanly repeats its scope, policies and limits on every
  // print. Reaching the per-file line limit is routine too. Any read error,
  // other gap or paged result prints in full, and scripts keep every field.
  function routineSearch(original) {
    const coverage = original?.coverage;
    return coverage?.read_errors?.present === false && isArray(coverage.reasons) &&
      coverage.reasons.length === (coverage.result_limit_hit === true ? 1 : 0) &&
      coverage.observed?.files_searched > 0 &&
      !['pagination', 'errors', 'regex_rejected'].some(key => hasOwn(original, key));
  }
  function compactRoutineSearch(projected, original, multipattern) {
    for (const key of ['pattern', 'search_complete', 'coverage', 'semantics'])
      delete projected[key];
    if (original.delivery?.complete === true) delete projected.delivery;
    if (!multipattern) delete projected.pattern_counts;
    else if (isArray(projected.pattern_counts))
      projected.pattern_counts = projected.pattern_counts.map(({complete, lower_bound, ...row}) => row);
    // Only a count_only search is about these totals.
    if (isArray(original.files)) delete projected.counts;
    const {observed, result_limit_hit, scope} = original.coverage;
    if (original.match_count === 0) projected.files_searched = observed.files_searched;
    if (result_limit_hit === true) projected.line_limit_per_file = scope?.limits?.max_matches_per_file;
  }
  // With one pattern every row and file can only name that pattern.
  function dropSinglePatternCounts(file) {
    const counted = hasOwn(file, 'pattern_counts');
    delete file.pattern_counts;
    if (!isArray(file.lines) || !file.lines.some(row => row && hasOwn(row, 'pattern_counts'))) return counted;
    file.lines = file.lines.map(({pattern_counts, ...row}) => row);
    return true;
  }
  // "12: text" rows. A clipped or annotated row keeps its named fields.
  function foldPlainLines(file) {
    const ranges = hasOwn(file, 'line_ranges');
    if (!isArray(file.lines) || !file.lines.length || hasOwn(file, 'line_texts') ||
        !file.lines.every(row => row && typeof row.text === 'string' &&
          keys(row).length === (ranges ? 1 : 2) && (ranges || isSafeInteger(row.line)))) return false;
    if (ranges) {
      file.line_texts = file.lines.map(row => row.text);
      delete file.lines;
    } else file.lines = file.lines.map(({line, text}) => line + ': ' + text);
    return true;
  }
  function projectSearchPaths(files) {
    // Factor only literal directory prefixes; keep mixed Windows separators
    // and case. Never change a native source locator or a paginated path.
    if (files.length < 4 || !files.every(file => typeof file?.path === 'string' &&
        !hasOwn(file, 'path_suffix') && !hasOwn(file, 'source') && !hasOwn(file, 'hydration'))) return;
    let prefix = files[0].path;
    for (const file of files) {
      let end = 0;
      while (end < prefix.length && prefix[end] === file.path[end]) ++end;
      if (!end) return;
      prefix = prefix.slice(0, end);
    }
    prefix = prefix.slice(0, Math.max(prefix.lastIndexOf('/'), prefix.lastIndexOf('\\')) + 1);
    if (!prefix || files.some(file => file.path.length === prefix.length)) return;
    const file_paths = {prefix, rule: 'path = prefix + path_suffix (literal)'};
    // JSON escapes each prefix identically. Compare just the added header,
    // renamed keys and removed prefixes, without serializing hit bodies.
    const removed = (displaySize(prefix, true) - 2) * files.length;
    if (removed <= displaySize({file_paths}, true) - 1 + '_suffix'.length * files.length) return;
    return {file_paths, files: files.map(({path, ...row}) =>
      ({path_suffix: path.slice(prefix.length), ...row}))};
  }
  function projectSparseFileCounts(file, totals) {
    // Unlisted IDs have explicit zero pairs, not unknown counts. Preserve
    // the order of the root ID list and decline extended or partial rows.
    const counts = file.pattern_counts;
    if (!isArray(counts) || !isArray(totals) || counts.length !== totals.length ||
        counts.length < 4 || !counts.every((item, index) => typeof item?.id === 'string' &&
          item.id === totals[index]?.id && keys(item).length === 3 &&
          isSafeInteger(item.occurrences) && isSafeInteger(item.matching_lines))) return false;
    const nonzero = counts.filter(item => item.occurrences !== 0 || item.matching_lines !== 0);
    if (counts.length - nonzero.length < 2) return false;
    const compact = {order: 'root.pattern_counts', nonzero,
      unlisted_ids: {occurrences: 0, matching_lines: 0}};
    if (displaySize(compact, true) >= displaySize(counts, true)) return false;
    file.pattern_counts = compact;
    return true;
  }
  function projectPageSource(file, context) {
    if (!isArray(file.lines) || !file.lines.length) return undefined;
    const hits = file.lines.map(row => row?.line);
    if (!hits.every(line => isSafeInteger(line) && line > 0)) return undefined;
    const source = file.source;
    const entry = get(source);
    const native = entry && entry.sourceFragments && same(source, entry.original);
    const baseline = native ? entry.original : source;
    const display = native ? sourceDisplay(entry.projected, baseline) : source;
    const rows = display.results;
    // Do not trim errors, mixed selectors, or references to other bodies.
    if (!isArray(rows) || !isArray(baseline.results) || rows.length !== baseline.results.length ||
        !rows.every(row => row && typeof row.text === 'string' && !hasOwn(row, 'shared') &&
          (!hasOwn(row, 'status') || row.status === SelectorStatus.Ok) &&
          (!hasOwn(row, 'complete') || row.complete === true) &&
          row.selector?.kind === 'lines' && isSafeInteger(row.selector.start) &&
          isSafeInteger(row.selector.end))) return undefined;
    const selectors = rows.map(row => row.selector);
    if (hits.some(hit => !selectors.some(({start, end}) => start <= hit && hit <= end)))
      return undefined;
    const retained = [];
    for (const [index, {start, end}] of selectors.entries()) {
      if (hits.some(hit => start - hit <= context && hit - end <= context))
        retained.push(index);
    }
    if (retained.length === rows.length) return undefined;
    const trimmed = {...display, results: retained.map(index => rows[index]),
      display_omitted_search_context_rows: rows.length - retained.length};
    if (native) {
      // This private view has no extraction identity. Pair each retained row
      // with its own native coordinates; never reinterpret renumbered rows.
      const frameOriginal = {...baseline, results: retained.map(index => baseline.results[index])};
      set(trimmed, {original: trimmed, projected: trimmed, sourceFragments: true, frameOriginal});
    }
    return trimmed;
  }
  function projectSearchLineRanges(file) {
    if (hasOwn(file, 'line_ranges') || !isArray(file.lines) || file.lines.length < 16) return false;
    const ranges = [];
    for (const row of file.lines) {
      const line = row?.line;
      if (!isSafeInteger(line) || line <= 0) return false;
      const last = ranges[ranges.length - 1];
      if (last) {
        if (line <= last[1]) return false;
        if (line === last[1] + 1) { last[1] = line; continue; }
      }
      ranges.push([line, line]);
      if (ranges.length > Math.floor(file.lines.length / 4)) return false;
    }
    file.lines = file.lines.map(({line, ...row}) => row);
    file.line_ranges = ranges;
    return true;
  }
  function projectUniformSearchPreviews(file, ranges) {
    if (!isArray(file.lines) || file.lines.length < 4 ||
        ['source', 'hydration', 'line_texts', 'line_pattern_counts'].some(key => hasOwn(file, key)))
      return false;
    const counts = file.lines[0]?.pattern_counts;
    if (!isArray(counts) || !counts.length || !file.lines.every(row =>
        keys(row).length === (ranges ? 2 : 3) && (ranges || isSafeInteger(row.line)) &&
        typeof row.text === 'string' && same(row.pattern_counts, counts))) return false;
    const lines = file.lines;
    delete file.lines;
    // Show the shared counts before the rows that rely on them, even
    // when a large result has to be delivered in several pieces.
    file.line_pattern_counts = counts;
    if (ranges) file.line_texts = lines.map(row => row.text);
    else file.lines = lines.map(({line, text}) => ({line, text}));
    return true;
  }
  function projectMixedSearchCounts(file) {
    if (!isArray(file.lines) || file.lines.length < 8 || hasOwn(file, 'line_count_sets') ||
        hasOwn(file, 'hydration')) return false;
    // Intern ordered pairs, not just IDs. Bound the dictionary, and compare
    // only the fields that change; previews can be much larger than counts.
    const index = new Map(), sets = [], indices = [];
    let saved = 0;
    for (const hit of file.lines) {
      const counts = hit.pattern_counts;
      if (hasOwn(hit, 'count_set_index') || !isArray(counts) ||
          !counts.every(p => typeof p?.id === 'string' &&
            isSafeInteger(p.occurrences) && keys(p).length === 2)) return false;
      const key = stringify(counts);
      if (!index.has(key)) {
        if (sets.length === 64) return false;
        index.set(key, sets.length);
        sets.push(counts);
      }
      const id = index.get(key);
      indices.push(id);
      saved += 'pattern_counts'.length + utf8Length(key) - 'count_set_index'.length - NativeString(id).length;
    }
    if (sets.length < 2 || saved <= displaySize({line_count_sets: sets}, true) - 1) return false;
    const lines = file.lines;
    delete file.lines;
    file.line_count_sets = sets;
    file.lines = lines.map(({pattern_counts, ...row}, i) => ({...row, count_set_index: indices[i]}));
    return true;
  }
  function projectVerifiedPreviews(display, file) {
    // Share only exact previews at verified line coordinates. Keep the
    // original source object so framing and extraction retain its identity.
    const source = file.source;
    if (!isArray(file.lines) || !file.lines.length || file.lines.length > 32 ||
        file.matches_verified !== file.lines.length || file.hydration?.complete !== true ||
        source.complete !== true || source.delivered_selection_complete !== true ||
        !isArray(source.results) || hasOwn(file, 'line_text_from')) return false;
    const byLine = new Map();
    for (const row of source.results) {
      if (row.selector?.kind !== 'lines' || !selectorComplete(row) ||
          typeof row.text !== 'string' || hasOwn(row, 'shared')) return false;
      const lines = row.text.split(/\r?\n/);
      for (let i = 0; i < lines.length && row.selector.start + i <= row.selector.end; i++)
        byLine.set(row.selector.start + i, lines[i]);
    }
    if (!file.lines.every(hit => !hit.truncated && typeof hit.text === 'string' &&
        byLine.get(hit.line) === hit.text)) return false;
    const shared = {line_text_from: 'source.results at each hit line',
      lines: display.lines.map(({text, ...hit}) => hit)};
    if (displaySize(shared, true) >= displaySize({lines: display.lines}, true)) return false;
    display.line_text_from = shared.line_text_from;
    display.lines = shared.lines;
    return true;
  }
  // This shape is a real read-file search selector, not the script-visible
  // search_files helper's reassembled object. Keep the original match count
  // even when the native display recipe packs the hit coordinates.
  function wholeNativeSearch(entry, value, rendered) {
    if (entry?.extractionSource !== true || entry.namespace !== null ||
        entry.toolName !== 'read_file' || !same(value, entry.original)) return undefined;
    const {path, results} = entry.original;
    if (typeof path !== 'string' || !path.length || path.length > 1024 ||
        utf8Length(path) > 1024 || !isArray(results) || results.length !== 1) return undefined;
    const row = results[0], search = row?.value;
    if (row?.selector?.kind !== 'search' || row.selector.start_byte > 0 ||
        !selectorComplete(row) || !search ||
        search.coverage_complete !== true || search.search_exhausted !== true ||
        search.remaining_match_count !== 0 || !isArray(search.matches) ||
        search.total_matches !== search.matches_returned ||
        search.matches.length !== search.matches_returned || !search.matches.length) return undefined;
    return {start: 0, end: utf8Length(rendered), path, hits: search.matches.length};
  }
