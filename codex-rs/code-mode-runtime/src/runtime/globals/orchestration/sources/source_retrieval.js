// Retrieve exact source literals and keep related evidence separate.
function makeSourceRetrieval(search) {
  const SourceSelection = Object.freeze({
    Mixed: "mixed", Exact: "exact", Incomplete: "incomplete", Relaxed: "relaxed", None: "none",
  });
  const maxPatterns = 32;
  const allowedOptions = new Set(["path", "glob", "hidden", "no_ignore", "max_per_file", "force_fresh"]);

  function patterns(values, label) {
    if (!Array.isArray(values) || values.length > maxPatterns ||
        values.some(value => typeof value !== "string" || !value.length)) {
      throw new TypeError(label + " must contain at most 32 nonempty literal strings");
    }
    return [...new Set(values)].map((pattern, index) => ({ id: label + index, pattern }));
  }

  function hits(result, entries) {
    const byId = new Map(entries.map(entry => [entry.id, entry.pattern]));
    return result.files.flatMap(file => file.lines.flatMap(line =>
      line.pattern_counts.flatMap(({ id, occurrences }) =>
        byId.has(id) ? [{ path: file.path, line: line.line, literal: byId.get(id), occurrences }] : [])));
  }

  // When rg finished the scope with no read error or unrepresentable output,
  // only a per-file line cap can hide an exact hit behind related ones. Files
  // under the cap already hold every exact line; name the capped ones so the
  // exact-only pass reads just those. Any other shape keeps the whole scope.
  function cappedFiles(result) {
    const coverage = result.coverage;
    if (coverage?.result_limit_hit !== true || coverage.read_errors?.present !== false ||
        coverage.reasons?.length !== 1 || coverage.reasons[0] !== "line_limit" ||
        !Number.isSafeInteger(coverage.observed?.files_searched)) return null;
    const paths = result.files.filter(file => file.capped === true).map(file => file.path);
    return paths.length >= 1 && paths.length <= 32 && paths.every(path =>
      typeof path === "string" && path.trim() && path !== "-" && !path.includes("\0"))
      ? paths : null;
  }

  function phrasePatterns(phrase, automatic) {
    // Automatic discovery is for prose, not codes, identifiers or significant
    // whitespace. Explicit relaxation also accepts the original identifier form.
    const terms = phrase.split(automatic ? " " : /[ \t]+/);
    const word = automatic ? /^[A-Za-z][a-z]{2,}$/ : /^[A-Za-z_][A-Za-z_0-9]{2,}$/;
    if (terms.length < 2 || terms.length > 8 || !terms.every(term => word.test(term))) return [];
    const entries = patterns(terms, "related");
    return entries.length >= 2 ? entries : [];
  }

  return async function retrieve_source({ exact, related, relax }, options = {}) {
    if (!options || typeof options !== "object" || Array.isArray(options) ||
        Object.keys(options).some(key => !allowedOptions.has(key))) {
      throw new TypeError("retrieve_source accepts only literal-search scope and per-file limit options");
    }
    const exactPatterns = patterns(exact, "exact");
    let relatedPatterns = patterns(related === undefined ? [] : related, "related");
    if (!exactPatterns.length || (relax !== undefined && typeof relax !== "boolean") ||
        (relax && (exactPatterns.length !== 1 || relatedPatterns.length !== 0))) {
      throw new TypeError("supply at least one exact literal; relaxation requires one exact literal and no related terms");
    }
    const automatic = relax === undefined && related === undefined && exact.length === 1;
    if (relax) relatedPatterns = phrasePatterns(exactPatterns[0].pattern, false);

    // Keep a second search inside the original scope even if the caller mutates
    // its arrays while the exact search is in flight.
    const searchOptions = { ...options, fixed: true, lines: true };
    for (const key of ["path", "glob"]) {
      if (Array.isArray(searchOptions[key])) searchOptions[key] = [...searchOptions[key]];
    }
    const combined = await search([...exactPatterns, ...relatedPatterns], searchOptions);
    const failedScope = combined.coverage?.read_errors?.present === true &&
      combined.coverage?.result_limit_hit === false;
    // Related matches can consume the shared per-file line cap before an exact
    // match. Repeat only the exact patterns instead of certifying a false miss.
    // If traversal finished and only a read error remains, narrowing the
    // literals cannot recover the failed path. Keep the original partial hits.
    // Changing patterns cannot make files eligible for an empty traversal.
    const skipFallback = (combined.coverage?.observed?.files_searched === 0 &&
      combined.coverage.scope_exhausted === true) ||
      (failedScope && (relax || combined.coverage.scope_exhausted === true));
    // A narrower literal containing an exact term cannot displace an
    // exact line under the shared cap. Only skip the fallback for that
    // single limit; never turn the retained prefix into complete evidence.
    const exactOwnsCap = combined.coverage?.reasons?.length === 1 &&
      combined.coverage.reasons[0] === "line_limit" &&
      relatedPatterns.every(related =>
        exactPatterns.some(exact => related.pattern.includes(exact.pattern)));
    const needExact = relatedPatterns.length > 0 && !combined.search_complete &&
      !skipFallback && !exactOwnsCap;
    const capped = needExact ? cappedFiles(combined) : null;
    let narrowed = null;
    if (capped) {
      try {
        const receipt = await search(exactPatterns, { ...searchOptions, path: capped });
        // The count alone does not identify a nonmatching operand: a path can
        // now name a directory with one searched child. Only substitute named
        // file observations from this environment for the capped files.
        const coverage = receipt.coverage;
        const scope = combined.coverage.scope;
        const paths = new Set(capped);
        if (scope?.environment_id && scope.cwd && coverage?.scope?.environment_id === scope.environment_id &&
            coverage.scope.cwd === scope.cwd && coverage.observed?.files_searched === paths.size &&
            (receipt.search_complete || cappedFiles(receipt)) &&
            receipt.files.length === paths.size && receipt.files.every(file => paths.has(file.path))) narrowed = receipt;
      } catch {
        // The whole-scope pass below runs as before and reports what failed.
      }
    }
    const exactFallback = needExact ? narrowed ?? await search(exactPatterns, searchOptions) : null;
    const exactReceipt = exactFallback ?? combined;
    const exactMatches = narrowed
      ? [...hits({ files: combined.files.filter(file => file.capped !== true) }, exactPatterns),
        ...hits(narrowed, exactPatterns)]
        .sort((a, b) => a.path < b.path ? -1 : a.path > b.path ? 1 : 0)
      : hits(exactReceipt, exactPatterns);
    const exactComplete = exactReceipt.search_complete === true;
    let relatedSearch, relatedError;
    // Never spend the exact search's line budget on unsolicited suggestions.
    if (automatic && exactComplete && !exactMatches.length) {
      relatedPatterns = phrasePatterns(exactPatterns[0].pattern, true);
      if (relatedPatterns.length) {
        try {
          relatedSearch = await search(relatedPatterns, searchOptions);
        } catch (cause) {
          // A failed optional lookup must not discard the completed exact receipt.
          relatedError = { message: String(cause), evidence: cause?.evidence, tool_failure: cause?.tool_failure };
        }
      }
    }
    const relatedReceipt = relatedSearch ?? combined;
    const relatedMatches = hits(relatedReceipt, relatedPatterns);
    const selecting = relax || (automatic && relatedPatterns.length > 0);
    const selection = !selecting ? SourceSelection.Mixed : exactMatches.length ? SourceSelection.Exact :
      !exactComplete || relatedError ? SourceSelection.Incomplete : relatedMatches.length ? SourceSelection.Relaxed :
        relatedReceipt.search_complete ? SourceSelection.None : SourceSelection.Incomplete;
    return {
      combined,
      ...(relatedSearch ? { related_search: relatedSearch } : {}),
      ...(relatedError ? { related_error: relatedError } : {}),
      exact_fallback: exactFallback,
      // That receipt then covers the capped files only; exact_matches joins it
      // with the uncapped files' exact lines from the combined receipt.
      ...(narrowed ? { exact_fallback_scope: "capped_files" } : {}),
      exact_matches: exactMatches,
      exact_complete: exactComplete,
      related_matches: !selecting || selection === SourceSelection.Relaxed ? relatedMatches : [],
      selection,
    };
  };
}

Object.defineProperty(globalThis, "retrieve_source", {
  value: makeSourceRetrieval(globalThis.search_files),
});
