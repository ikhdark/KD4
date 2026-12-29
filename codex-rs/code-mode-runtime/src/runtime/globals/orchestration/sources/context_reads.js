// Read exact selections of one file and complete cut live line selections at the same file revision.
Object.defineProperty(globalThis, "read_context", {
  value: async function read_context(path, options = {}) {
    const fail = (message, evidence) => {
      throw Object.assign(new Error(`read_context: ${message}`), {evidence});
    };
    if (typeof path !== "string" || !path || /^context:/.test(path))
      throw new TypeError("read_context requires a filesystem path");
    if (!options || typeof options !== "object" || Reflect.ownKeys(options).some(key => key !== "selectors") ||
        !Array.isArray(options.selectors) || !options.selectors.length)
      throw new TypeError("read_context takes (path, {selectors}) with native read_file selectors");
    const selectors = JSON.parse(reparsedJson(options.selectors));
    const read = capability("read_file");
    const initial = await read({path, intent: exactReadIntent, selectors});
    // Native line selectors clip to EOF even on a complete delivery. Coverage
    // is relative to the original coordinates, not the body.
    const clips = Number.isSafeInteger(initial?.total_lines)
      ? selectors.filter(selector => selector?.kind === "lines" &&
          selector.start <= initial.total_lines && selector.end > initial.total_lines)
        .map(({start, end}) => ({start, end: initial.total_lines, requested_end: end}))
      : [];
    const evidence = {query: {path, selectors}, initial, pages: [],
      selection_complete: initial?.complete === true && Array.isArray(initial.results) && initial.results.length > 0 &&
        initial.results.every(row => selectorComplete(row)) && !clips.length,
      ...(clips.length && {clipped_lines: clips})};
    // A live byte cursor is neither a retained artifact nor a source hash.
    // Continue only a resolved line selection, not a mixed read.
    if (!evidence.selection_complete && liveFileRevision(initial) && initial.range_recovery &&
        selectors.every(selector => selector?.kind === "lines" &&
          Number.isSafeInteger(selector.start) && selector.start > 0 &&
          Number.isSafeInteger(selector.end) && selector.end >= selector.start)) {
      let remaining = maxLiveLineRecoveryPages;
      evidence.line_windows = await completeLiveLines(evidence, selectors, {
        path, fail, dispatch: read,
        reserve: size => {
          if (size > maxSourceBatchBytes)
            fail(fileReadFailure(initial, "live line windows exceed the recovery budget"), evidence);
        },
        admitPage: () => remaining > 0 && --remaining >= 0,
      });
      evidence.selection_complete = evidence.line_windows.every(window => window.requested_end === undefined);
    }
    return evidence;
  },
});
