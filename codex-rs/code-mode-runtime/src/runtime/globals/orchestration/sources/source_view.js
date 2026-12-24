// Display retained snapshots only. Resolve indices against this call's input,
// never a global "last read" or an implicit workspace lookup.
function numberedSourceText(body, n) {
  return body.replace(/\r?\n$/, "").split(/\r?\n/).map(line => n++ + " " + line).join("\n");
}

function installSourceView({fail, integer, isLineWindow}) {
  Object.defineProperty(globalThis, "show_source", {
    value: function show_source(input, ...requests) {
      integer(requests.length, 1, 64, "source view count");
      const stored = typeof input === "string" ? load(input) : input;
      const rows = Array.isArray(stored) ? stored : [stored];
      if (!rows.length) throw new TypeError("show_source: no rows; check the input batch before indexing");
      // One unavailable row must not hide the other requested views: name it,
      // skip its requests and keep the caller's numbers for the rest.
      const selected = new Map(), unavailable = new Map(), skipped = [], numbers = [];
      const queries = requests.map((request, number) => {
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
        integer(index, 0, rows.length - 1, rows.length === 1
          ? "source row index (use 0 for one row, or pass the batch for a batch index)"
          : "source row index");
        if (!selected.has(index)) {
          const item = rows[index];
          const row = typeof item === "string" ? load(item) : item;
          const path = typeof item === "string" ? item : row?.path;
          const name = "row " + index + (path ? " (" + path + ")" : "");
          if (!row?.file_complete || !row.value?.initial)
            unavailable.set(index, {name, cause: readRowIssue(row), row});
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
            skipped.push("query " + number + " for " + row.path + " not shown: starts at " + start +
              " past EOF (" + last + " lines); verify the selected file and range");
            return;
          }
          query = [start, end === undefined ? last : end];
          if (request.length === 4) query.push(filter);
        }
        numbers.push(number);
        return [row.path, query];
      }).filter(Boolean);
      if (!selected.size) {
        const [{name, cause, row}] = unavailable.values();
        fail("show_source: " + name + ": " + cause, row);
      }
      const output = Array.from(unavailable.values(), ({name, cause}) => name + " not shown: " + cause);
      output.push(...skipped);
      if (!queries.length) fail("show_source: " + output.join("\n"));
      const files = source_batch([...selected.values()]).focus(queries);
      let remaining = 50000;
      for (const {path, source_sha256, commit, requested_path, queries, windows} of files) {
        output.push(path + " @" + source_sha256.slice(0, 12) +
          (commit ? " commit " + commit : "") + (requested_path ? " requested as " + requested_path : ""));
        for (const q of queries) {
          const label = "query " + numbers[q.index];
          if (q.empty) output.push(label + ": empty file");
          if (q.hits?.length === 0) output.push(label + ": no matches");
          if (q.selection_complete === false)
            output.push(label + ": clipped " + q.requested_end + " to " + q.end);
        }
        for (const span of windows) {
          remaining -= span.end - span.start + 1;
          if (remaining < 0) fail("show_source: more than 50000 lines; narrow the selection");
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
