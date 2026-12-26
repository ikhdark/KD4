function focusRangeError(index, path) {
  return "query " + index + " for " + path +
    ": expected [start,end,filter?] with positive ordered line numbers; use a literal or RegExp alone to search";
}

function startsPastEof(start, last) {
  return "starts at " + start + " past EOF (" + last + " lines); verify the selected file and range";
}

function isFocusFilter(query) {
  return query instanceof RegExp || typeof query === "string" && query && !/[\r\n]/.test(query);
}

const SOURCE_FOCUS_OVER_BUDGET =
  "more than 50000 focus hits; split the original queries or line ranges without changing filters, and preserve context at range boundaries";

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
    const answer = {index: index++};
    queries.push(answer);
    let start = 1, end = last;
    if (Array.isArray(query)) {
      // An omitted range selects the entire snapshot, even when it has
      // no first line. Explicit starts past EOF must still fail.
      if (query.length === 0 && !last) {
        answer.empty = true;
        return;
      }
      if (query.length) {
        [start, end] = query;
        check((query.length === 2 || query.length === 3) && isLineWindow("lines", start, end),
          focusRangeError(answer.index, path));
        check(start <= last, "query " + answer.index + " for " + path + " " + startsPastEof(start, last));
      }
      if (end > last) {
        answer.requested_end = end;
        answer.selection_complete = false;
        end = last;
      }
      answer.start = start;
      answer.end = end;
      if (query.length !== 3) {
        spans.push([start, end]);
        return;
      }
      query = query[2];
    }
    const pattern = linePattern(query);
    check(isFocusFilter(query),
      "expected a line literal, RegExp or [start,end,filter?]: " + path);
    answer.hits = [];
    literals.push({query, pattern, answer, hits: answer.hits, start, end});
  });
  return Array.from(files.values(), ({info, queries, literals, spans}) => {
    const {text, offsets} = lines(info.path);
    const first = Math.min(...literals.map(item => item.start));
    const last = Math.max(...literals.map(item => item.end));
    for (let n = first; n <= last; n++) {
      const line = text.slice(offsets[n - 1], offsets[n]);
      let left = Infinity, right = 0;
      for (const {query, pattern, hits, start, end} of literals) {
        if (n < start || n > end) continue;
        if (pattern) {
          if (!pattern.test(line.replace(/\r?\n$/, ""))) continue;
        } else if (!line.includes(query)) continue;
        check(--hitsLeft >= 0, SOURCE_FOCUS_OVER_BUDGET);
        hits.push(n);
        left = Math.min(left, start);
        right = Math.max(right, end);
      }
      if (right) spans.push([Math.max(left, n - context), Math.min(right, n + context)]);
    }
    for (const {pattern, answer} of literals)
      if (pattern?.widened) answer.single_escapes = true;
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
