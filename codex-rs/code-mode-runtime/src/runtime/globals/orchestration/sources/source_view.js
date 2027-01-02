// Shows lines of files that the script passes as rows, names by a store key, or names by a path
// that is read here. Indices count within this call's input.
const SOURCE_DISPLAY_PATH_LIMIT =
  `show_source: expected up to ${readFilePathLimit} paths; use explicit row indices or split the original batch`;
const SOURCE_DISPLAY_OVER_BUDGET =
  "show_source: more than 50000 lines; display the original selection in bounded batches";

function numberedSourceText(body, n) {
  return body.replace(/\r?\n$/, "").split(/\r?\n/).map(line => n++ + " " + line).join("\n");
}

// A native read_file receipt lacks only the batch row around it. Wrap it for
// this display and let the strict batch check its identity and exact text.
function receiptRow(row) {
  const receipt = row?.value ?? row;
  if (!Array.isArray(receipt?.results) || receipt.file_complete !== true) return row;
  const path = row.path ?? receipt.path;
  const wrapped = {path, status: BatchStatus.Fulfilled, file_complete: true,
    value: {initial: receipt, pages: [], file_complete: true}};
  sourceBatch([wrapped]).focus([[path, []]]);
  return wrapped;
}

// A few hits come with their surroundings, many hits as bare lines.
const contextForHits = hits => hits <= 8 ? 3 : hits <= 20 ? 1 : 0;
// Shorter spans cost no more than the remark that they are already printed.
const repeatedSpanLines = 6;

// The row that a request names: exactly, in another spelling, by its absolute path or by a tail that
// only one row has.
function namedRow(rows, name) {
  const spelling = path => spelledPath(path).toLowerCase();
  const names = row => typeof row === "string" ? [row]
    : [row?.path, row?.requested_path, row?.value?.initial?.path, row?.value?.initial?.cwd_relative_path]
      .filter(path => typeof path === "string");
  const wanted = spelling(name);
  for (const matches of [path => path === name, path => spelling(path) === wanted,
    path => spelling(path).endsWith("/" + wanted) || wanted.endsWith("/" + spelling(path))]) {
    const found = rows.flatMap((row, index) => names(row).some(matches) ? [index] : []);
    if (found.length) return found;
  }
  return [];
}

function installSourceView({fail, integer, isLineWindow, bytes}) {
  const printed = new Map();
  const spansOf = (path, hash) => {
    const key = JSON.stringify([path, hash]);
    if (!printed.has(key)) printed.set(key, []);
    return printed.get(key);
  };
  const isPattern = value => value instanceof RegExp || typeof value === "string";
  // A pattern alone asks every file. With one file a request need not name it: [start, end, filter?].
  const withFile = (request, count) => {
    if (!Array.isArray(request))
      return isPattern(request) ? Array.from({length: count}, (_, index) => [index, request]) : [request];
    return [count === 1 && Number.isInteger(request[0]) && request[0] !== 0 && request.length <= 3 ? [0, ...request] : request];
  };
  // [path, start, end] or [path, pattern] in place of the input is the first request.
  const isRequest = input => Array.isArray(input) && typeof input[0] === "string" && input.length > 1 &&
    input.slice(1).some(part => typeof part === "number" || part instanceof RegExp);
  Object.defineProperty(globalThis, "show_source", {
    value: function show_source(input, ...requests) {
      if (isRequest(input)) {
        requests = [input, ...requests];
        input = [...new Set(requests.flatMap(request => Array.isArray(request) && typeof request[0] === "string" ? [request[0]] : []))];
      }
      const stored = typeof input === "string" ? load(input) ?? [input] : input;
      const passed = Array.isArray(stored?.rows) ? stored.rows : Array.isArray(stored) ? stored : [stored];
      if (stored == null || !passed.length) {
        text("show_source not shown: no row, store key or path was passed");
        return;
      }
      requests = requests.flatMap(request => withFile(request, passed.length));
      integer(requests.length, 0, readFilePathLimit, "source view count");
      const rows = passed.map(item => typeof item === "string" ? load(item) ?? item : item);
      // Paths without a row at hand, whether they are passed as input or only named by a request.
      for (const request of requests)
        if (Array.isArray(request) && typeof request[0] === "string" && !namedRow(rows, request[0]).length)
          rows.push(request[0]);
      const missing = [...new Set(rows.filter(row => typeof row === "string"))];
      if (!missing.length) return showRows(rows, requests);
      return read_files(missing).then(read => {
        const byPath = new Map(missing.map((path, index) => [path, read[index]]));
        showRows(rows.map(row => byPath.get(row) ?? row), requests);
      });
    },
  });
  function showRows(rows, requests) {
      if (!requests.length) {
        // Omitted queries select only the input's retained rows, using the
        // same full/partial display, identity checks, and limits as [index].
        if (rows.length > readFilePathLimit) fail(SOURCE_DISPLAY_PATH_LIMIT);
        requests = Array.from(rows, (_, index) => [index]);
      }
      // One unavailable row must not hide the other requested views: name it,
      // skip its requests and keep the caller's numbers for the rest.
      const selected = new Map(), unavailable = new Map(), skipped = [], numbers = [];
      const ranges = new Map();
      const queries = requests.map((request, number) => {
        // An omitted optional member often arrives as a trailing undefined.
        if (Array.isArray(request)) request = request.slice(0, request.findLastIndex(v => v !== undefined) + 1);
        if (!Array.isArray(request) || request.length < 1 || request.length > 4)
          fail("show_source: expected [file,start,end,filter?] or [file,query]", request);
        const [file, start = 1, end, filter] = request;
        let index = file;
        if (typeof file === "string") {
          const found = namedRow(rows, file);
          if (found.length !== 1) {
            skipped.push("query " + number + " not shown: " + file + (found.length ? " names " + found.length + " files: " +
              found.slice(0, 8).map(at => rows[at].path).join(", ") : " is not in this batch"));
            return;
          }
          index = found[0];
        }
        if (!Number.isInteger(index)) fail("show_source: expected a zero-based row index or exact path", request);
        if (index < 0 || index >= rows.length) {
          skipped.push("query " + number + " not shown: row index " + index + " is outside the batch of " + rows.length +
            (rows.length === 1 ? " row; use 0" : " rows; use 0 through " + (rows.length - 1)));
          return;
        }
        if (!selected.has(index)) {
          let row = rows[index], issue;
          try { row = receiptRow(row); } catch (error) { issue = error.message; }
          const path = row?.path;
          const name = "row " + index + (path ? " (" + path + ")" : "");
          // Never interpret a miss in retained windows as a whole-file miss.
          if (row?.status === BatchStatus.Fulfilled && !row.file_complete && row.value?.line_windows?.length) {
            if (request.length > 1 && (!Number.isInteger(end) || !isLineWindow("lines", start, end))) {
              skipped.push("query " + number + " for " + name + " needs a bounded range or a complete read");
              return;
            }
            if (request.length === 4 && !isFocusFilter(filter))
              fail("show_source: query " + number + " for " + name + ": expected a line literal or RegExp", rows);
            if (!ranges.has(index)) ranges.set(index, {row, views: []});
            ranges.get(index).views.push({number, start, end, filter});
            return;
          }
          if (!row?.file_complete || !row.value?.initial)
            unavailable.set(index, {name, cause: issue ?? readRowIssue(row)});
          else selected.set(index, row);
        }
        const row = selected.get(index);
        if (!row) return;
        const search = request.length === 2 && (typeof start === "string" || start instanceof RegExp);
        let query = search ? start : [];
        if (request.length > 1 && !search) {
          const last = row.value.initial.total_lines;
          // Validate before filtering so errors also use the caller's query number.
          if (!isLineWindow("lines", start, end === undefined ? start : end))
            fail("show_source: " + focusRangeError(number, row.path), rows);
          if (request.length === 4 && !isFocusFilter(filter))
            fail("show_source: query " + number + " for " + row.path + ": expected a line literal or RegExp", rows);
          if (start > last) {
            skipped.push("query " + number + " for " + row.path + " not shown: " + startsPastEof(start, last));
            return;
          }
          query = [start, end === undefined ? last : end];
          if (request.length === 4) query.push(filter);
        }
        numbers.push(number);
        return [row.path, query];
      }).filter(Boolean);
      const output = Array.from(unavailable.values(), ({name, cause}) => name + " not shown: " + cause);
      output.push(...skipped);
      // Display only: no later code can depend on a view, so a miss is text.
      if (selected.size + ranges.size > readFilePathLimit) fail(SOURCE_DISPLAY_PATH_LIMIT);
      const batch = queries.length ? sourceBatch([...selected.values()]) : undefined;
      let files = batch ? batch.focus(queries) : [];
      const hits = files.reduce((sum, file) => sum + file.queries.reduce((n, q) => n + (q.hits?.length ?? 0), 0), 0);
      if (hits && contextForHits(hits)) files = batch.focus(queries, contextForHits(hits));
      // Where a pattern that missed in its own file does occur, or what comes closest to it.
      const afterMiss = (path, index) => {
        const query = queries[index][1], filter = Array.isArray(query) ? query[2] : query;
        const others = [];
        for (const row of rows) {
          if (others.length === 8 || !row?.file_complete || row.path === path) continue;
          let body;
          try { body = full_read_text(row); } catch { continue; }
          const pattern = linePattern(filter);
          const at = body.split(/\r?\n/).findIndex(line => pattern ? pattern.test(line) : line.includes(filter));
          if (at >= 0) others.push(row.path + ":" + (at + 1));
        }
        if (others.length) return "; found in " + others.join(", ");
        const own = rows.find(row => row?.path === path);
        return typeof filter === "string" && own ? nearestLines(full_read_text(own), filter).replace("nothing was applied. ", "") : "";
      };
      let remaining = 50000, bytesLeft = 8 * 1024 * 1024;
      if (ranges.size) {
        const partial = Array.from(ranges.values(), item => item.row);
        const byPath = new Map(Array.from(ranges.values(), item => [item.row.path, item.views]));
        for (const file of sourceBatch(partial).numbered()) {
          const identity = file.source_sha256 ? "@" + file.source_sha256.slice(0, 12) : "revision " + file.file_revision;
          output.push(file.path + " " + identity + " (selected lines only)" +
            (file.commit ? " commit " + file.commit : "") + (file.requested_path ? " requested as " + file.requested_path : ""));
          const retained = new Map();
          for (const span of file.windows) {
            if (span.requested_end !== undefined)
              output.push("clipped " + span.requested_end + " to " + span.end);
            for (const [line, body] of span.lines) retained.set(line, body);
          }
          const display = new Set();
          for (const {number, start, end, filter} of byPath.get(file.path)) {
            const pattern = linePattern(filter);
            let seen = 0, matched = 0;
            for (const [line, body] of retained) {
              if (end !== undefined && (line < start || line > end)) continue;
              seen++;
              if (filter !== undefined && !(pattern ? pattern.test(body.replace(/\r?\n$/, "")) : body.includes(filter))) continue;
              display.add(line);
              matched++;
            }
            if (end !== undefined && seen !== end - start + 1)
              output.push("query " + number + ": incomplete range " + start + "–" + end + "; retained " + seen + " lines");
            else if (!matched) output.push("query " + number + ": no matches");
            if (pattern?.widened) output.push("query " + number + ": also matched with doubled escapes reduced");
          }
          for (const line of display) {
            const body = retained.get(line);
            bytesLeft -= bytes(body);
            if (bytesLeft < 0) fail("show_source: selected text exceeds 8 MiB");
            if (--remaining < 0) fail(SOURCE_DISPLAY_OVER_BUDGET);
            output.push(line + " " + body.replace(/\r?\n$/, ""));
          }
        }
      }
      for (const {path, source_sha256, commit, requested_path, queries, windows} of files) {
        output.push(path + " @" + source_sha256.slice(0, 12) +
          (commit ? " commit " + commit : "") + (requested_path ? " requested as " + requested_path : ""));
        for (const q of queries) {
          const label = "query " + numbers[q.index];
          if (q.empty) output.push(label + ": empty file");
          if (q.hits?.length === 0) output.push(label + ": no matches" + afterMiss(path, q.index));
          if (q.single_escapes)
            output.push(label + ": also matched with \\\\ read as \\; a RegExp literal takes one backslash");
          if (q.selection_complete === false)
            output.push(label + ": clipped " + q.requested_end + " to " + q.end);
        }
        const spans = spansOf(path, source_sha256);
        for (const span of windows) {
          const again = span.end - span.start + 1 >= repeatedSpanLines &&
            spans.some(([start, end]) => start <= span.start && end >= span.end);
          if (again) {
            output.push("lines " + span.start + "–" + span.end + " are already printed above in this cell");
            continue;
          }
          spans.push([span.start, span.end]);
          if (ranges.size && (bytesLeft -= bytes(span.text)) < 0)
            fail("show_source: selected text exceeds 8 MiB");
          remaining -= span.end - span.start + 1;
          if (remaining < 0) fail(SOURCE_DISPLAY_OVER_BUDGET);
          output.push(numberedSourceText(span.text, span.start));
        }
      }
      text(output.join("\n"));
      for (const row of selected.values()) {
        const file = files.find(f => f.path === row.path && f.source_sha256 === row.value.initial.source_sha256);
        if (file) registerCommandEvidence.rememberWindows?.(row, file.windows);
      }
  }
}
