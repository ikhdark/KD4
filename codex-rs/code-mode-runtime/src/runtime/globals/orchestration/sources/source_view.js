// Display retained snapshots only. Resolve indices against this call's input,
// never a global "last read" or an implicit workspace lookup.
function installSourceView({fail, integer}) {
  Object.defineProperty(globalThis, "show_source", {
    value: function show_source(input, ...requests) {
      integer(requests.length, 1, 64, "source view count");
      const stored = typeof input === "string" ? load(input) : input;
      const rows = Array.isArray(stored) ? stored : [stored];
      const selected = new Map();
      const queries = requests.map(request => {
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
        integer(index, 0, rows.length - 1, "source row index");
        if (!selected.has(index)) {
          const item = rows[index];
          const row = typeof item === "string" ? load(item) : item;
          if (!row?.file_complete || typeof item === "string" && row.path !== item) {
            const path = typeof item === "string" ? item : row?.path;
            const cause = row?.missing || row?.value?.read_mode === "not_found" ? "file not found"
              : row?.status === "rejected" ? "read rejected"
              : !row ? "missing stored row"
              : !row.file_complete ? "incomplete read; use the retained selection or complete the read"
              : "stored path mismatch";
            fail("show_source: " + cause + " at row " + index + (path ? " (" + path + ")" : ""), row);
          }
          selected.set(index, row);
        }
        const row = selected.get(index);
        if (request.length === 1) return [row.path, []];
        if (request.length === 2 && (typeof start === "string" || start instanceof RegExp))
          return [row.path, start];
        const range = [start, end === undefined ? row.value.initial.total_lines : end];
        if (request.length === 4) range.push(filter);
        return [row.path, range];
      });
      const files = source_batch([...selected.values()]).focus(queries);
      const output = [];
      let remaining = 50000;
      for (const {path, source_sha256, commit, requested_path, queries, windows} of files) {
        output.push(path + " @" + source_sha256.slice(0, 12) +
          (commit ? " commit " + commit : "") + (requested_path ? " requested as " + requested_path : ""));
        for (const q of queries) {
          if (q.empty) output.push("query " + q.index + ": empty file");
          if (q.hits?.length === 0) output.push("query " + q.index + ": no matches");
          if (q.selection_complete === false)
            output.push("query " + q.index + ": clipped " + q.requested_end + " to " + q.end);
        }
        for (const span of windows) {
          remaining -= span.end - span.start + 1;
          if (remaining < 0) fail("show_source: more than 50000 lines; narrow the selection");
          let n = span.start;
          output.push(span.text.replace(/\r?\n$/, "").split(/\r?\n/).map(line => n++ + " " + line).join("\n"));
        }
      }
      text(output.join("\n"));
    },
  });
}
