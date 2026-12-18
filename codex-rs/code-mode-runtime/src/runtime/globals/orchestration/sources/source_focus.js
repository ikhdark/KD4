function focusSource({integer, group, lines, check, isLineWindow, window, bytes}, requests, context) {
  // Preserve individual answers (even misses), but emit shared lines
  // only once for literal searches and explicit ranges over a snapshot.
  integer(context, 0, 20, "focus context");
  const files = new Map();
  let hitsLeft = 50000, bytesLeft = 8 * 1024 * 1024, index = 0;
  group(requests, 2, (path, query) => {
    const {offsets, info} = lines(path);
    const last = offsets.length - 1;
    if (!files.has(path)) files.set(path, {info, queries:[], literals:[], spans:[]});
    const {queries, literals, spans} = files.get(path);
    if (Array.isArray(query)) {
      const [start, end] = query;
      check(query.length === 2 && isLineWindow("lines", start, end) && start <= last,
        "invalid focus range: " + path);
      spans.push([start, Math.min(last, end)]);
      queries.push({index, start, end:Math.min(last, end),
        ...(end > last && {requested_end:end, selection_complete:false})});
    } else {
      check(typeof query === "string" && query && !/[\r\n]/.test(query),
        "expected a line literal or [start,end]: " + path);
      const hits = [];
      literals.push({query, hits});
      queries.push({index, hits});
    }
    index++;
  });
  return Array.from(files.values(), ({info, queries, literals, spans}) => {
    const {text, offsets} = lines(info.path);
    for (let n = 1; literals.length && n < offsets.length; n++) {
      const line = text.slice(offsets[n - 1], offsets[n]);
      let matched = false;
      for (const {query, hits} of literals) {
        if (!line.includes(query)) continue;
        check(--hitsLeft >= 0, "more than 50000 focus hits; narrow the query");
        hits.push(n);
        matched = true;
      }
      if (matched) spans.push([Math.max(1, n - context), Math.min(offsets.length - 1, n + context)]);
    }
    const windows = [];
    for (const [start, end] of spans.sort((a, b) => a[0] - b[0])) {
      const last = windows.at(-1);
      if (last && start <= last.end + 1) last.end = Math.max(last.end, end);
      else windows.push({start, end});
    }
    for (const range of windows) {
      range.text = window(info.path, range.start, range.end).text;
      bytesLeft -= bytes(range.text);
      check(bytesLeft >= 0, "focus text exceeds 8 MiB");
    }
    return {...info, queries, windows};
  });
}
