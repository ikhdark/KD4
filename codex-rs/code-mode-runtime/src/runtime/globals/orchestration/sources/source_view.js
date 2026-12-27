// Display retained snapshots only. Resolve indices against this call's input,
// never a global "last read" or an implicit workspace lookup.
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
  source_batch([wrapped]).focus([[path, []]]);
  return wrapped;
}

function installSourceView({fail, integer, isLineWindow, bytes}) {
  Object.defineProperty(globalThis, "show_source", {
    value: function show_source(input, ...requests) {
      integer(requests.length, 0, readFilePathLimit, "source view count");
      const stored = typeof input === "string" ? load(input) : input;
      const rows = Array.isArray(stored?.rows) ? stored.rows : Array.isArray(stored) ? stored : [stored];
      if (stored == null || !rows.length) {
        text("show_source" + (typeof input === "string" ? " " + JSON.stringify(input) : "") +
          " not shown: no stored or passed row; check the store key or input batch");
        return;
      }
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
          const matches = row => (typeof row === "string" ? row : row?.path) === file;
          index = rows.findIndex(matches);
          if (index < 0 || rows.findLastIndex(matches) !== index)
            fail("show_source: missing or ambiguous path: " + file);
        }
        if (!Number.isInteger(index)) fail("show_source: expected a zero-based row index or exact path", request);
        if (index < 0 || index >= rows.length) {
          skipped.push("query " + number + " not shown: row index " + index + " is outside the batch of " + rows.length +
            (rows.length === 1 ? " row; use 0" : " rows; use 0 through " + (rows.length - 1)));
          return;
        }
        if (!selected.has(index)) {
          const item = rows[index];
          let row = typeof item === "string" ? load(item) : item, issue;
          try { row = receiptRow(row); } catch (error) { issue = error.message; }
          const path = typeof item === "string" ? item : row?.path;
          const name = "row " + index + (path ? " (" + path + ")" : "");
          // Never interpret a miss in retained windows as a whole-file miss.
          if (row?.status === BatchStatus.Fulfilled && !row.file_complete && row.value?.line_windows?.length) {
            if (typeof item === "string" && row.path !== item)
              fail("show_source: " + name + ": stored path mismatch", row);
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
          else if (typeof item === "string" && row.path !== item)
            fail("show_source: " + name + ": stored path mismatch", row);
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
      const files = queries.length ? source_batch([...selected.values()]).focus(queries) : [];
      let remaining = 50000, bytesLeft = 8 * 1024 * 1024;
      if (ranges.size) {
        const partial = Array.from(ranges.values(), item => item.row);
        const byPath = new Map(Array.from(ranges.values(), item => [item.row.path, item.views]));
        for (const file of source_batch(partial).numbered()) {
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
          if (q.hits?.length === 0) output.push(label + ": no matches");
          if (q.single_escapes)
            output.push(label + ": also matched with \\\\ read as \\; a RegExp literal takes one backslash");
          if (q.selection_complete === false)
            output.push(label + ": clipped " + q.requested_end + " to " + q.end);
        }
        for (const span of windows) {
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
    },
  });
}
