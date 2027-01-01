// Project acquired source batches and guarded postimages, never disk receipts.
function renderRangeUpdates(updates, lines, check) {
  const files = new Map();
  let remaining = 8 * 1024 * 1024;
  // Native edits borrow each replaced line's ending, repeating the last
  // donor when a range grows. Insertions borrow the following line at a gap.
  const ending = (text, end) => text[end - 1] === "\n"
    ? (text[end - 2] === "\r" ? "\r\n" : "\n") : "";
  const append = (file, part, pending = "") => {
    if (file.pending) {
      file.parts.push(file.pending);
      remaining -= file.pending.length;
    }
    remaining -= part.length;
    check(remaining >= 0, previewLimitMessage);
    file.parts.push(part);
    file.pending = pending;
  };
  const keep = (file, end) => {
    if (end <= file.cursor) return;
    const {original, offsets, cursor, bom} = file;
    const kept = original.slice(cursor ? offsets[cursor] : bom.length, offsets[end]);
    append(file, kept, kept.endsWith("\n") ? "" : file.fallback);
  };
  for (const [path, hash, start, end, replacement] of updates) {
    const {text, offsets} = lines(path);
    check(end < offsets.length, "range outside source: " + path);
    let file = files.get(path);
    if (!file) {
      check(!/\r(?!\n)/.test(text), "preview needs LF or CRLF line endings: " + path);
      const fallback = ending(text, offsets.at(-2)) || ending(text, offsets[1]) || "\n";
      const bom = text.startsWith("\uFEFF") ? "\uFEFF" : "";
      file = {path, hash, fallback, original:text, offsets, bom, parts:[bom], cursor:0, pending:""};
      files.set(path, file);
      remaining -= bom.length;
    }
    keep(file, start === "after" ? end : start - 1);
    for (const [index, line] of replacement.entries()) {
      check(!line.startsWith("\uFEFF") && line.isWellFormed(), "ambiguous signature or malformed line: " + path);
      const donor = start === "after" ? Math.min(end + 1, offsets.length - 1) : Math.min(start + index, end);
      append(file, line, ending(text, offsets[donor]) || file.fallback);
    }
    file.cursor = end;
  }
  return Array.from(files.values(), file => {
    const {path, hash, original, offsets, parts} = file;
    keep(file, offsets.length - 1);
    if (file.pending && (!original || original.endsWith("\n"))) append(file, "");
    const text = parts.join("");
    check(text !== original, "unchanged postimage: " + path);
    return {path, source_sha256:hash, text};
  });
}

// Navigation within acquired evidence only; never use this name as a write target.
function snapshotRelativePath(row) {
  const initial = row.value?.initial;
  const alias = initial?.cwd_relative_path;
  if (row.file_complete && row.value?.file_complete && row.path === initial?.path &&
      !initial.git_source && !initial.module_resolution && initial.snapshot_original_utf8 === true &&
      typeof alias === "string" && alias && !alias.includes(":") &&
      alias.split("/").every(part => part && part !== "." && part !== "..")) return alias;
}

const sourceLineLimit = 250000;
const SOURCE_LINE_INDEX_OVER_BUDGET =
  "source exceeds the 250000-line index limit; changing a window cannot shrink this index. Use exact line reads for windows or full_read_text for the original snapshot: ";
// Private to the helpers that show or check source.
let sourceBatch;
function installSourceBatch({fail, integer, bytes, isLineWindow}, exactLineSpan) {
  const SourceState = Object.freeze({
    Rejected: BatchStatus.Rejected, Clipped: "clipped", Full: "full", Partial: "partial",
  });
  // An index over existing receipts, never a replacement for their authority.
  // No cell-global cache: a new batch cannot inherit another read's coverage.
  sourceBatch = function sourceBatch(rows) {
      const check = (ok, message, evidence = rows) => {
        if (!ok) fail("source rows: " + message, evidence);
      };
      check(Array.isArray(rows) && rows.length <= readFilePathLimit,
        "expected up to " + readFilePathLimit + " read_files rows");
      const entries = new Map();
      const relative = new Map();
      for (const row of rows) {
        const path = row?.path;
        check(typeof path === "string" && path.trim() &&
          (row.status === BatchStatus.Fulfilled || row.status === BatchStatus.Rejected),
          "expected unmodified read_files rows with path and status");
        check(!entries.has(path), "more than one row for " + path + "; pass one row per path");
        const value = row.value;
        const initial = value?.initial;
        if (row.status === BatchStatus.Rejected) {
          entries.set(path, { row, info: { path, state: SourceState.Rejected,
            reason: String(row.reason?.message ?? row.reason) } });
          continue;
        }
        check(initial, "expected a read_files row with value.initial for " + path +
          "; for a direct read_file receipt use its results instead");
        const { path: resolved, source_sha256, git_source } = initial;
        const live = liveFileRevision(initial) !== undefined;
        check(typeof resolved === "string" && resolved &&
          (live || (typeof source_sha256 === "string" && /^[a-f0-9]{64}$/.test(source_sha256))),
          "missing source identity: " + path);
        const state = value.selection_complete === false ? SourceState.Clipped :
          !live && row.file_complete && value.file_complete ? SourceState.Full : SourceState.Partial;
        const info = { path, state, resolved, ...readIdentity(initial),
          ...(initial.module_resolution && { requested_path: initial.requested_path,
            resolved_path: resolved, module_resolution: initial.module_resolution }),
          ...(git_source && { commit: git_source.commit_oid }) };
        entries.set(path, { row, info });
        const alias = state === SourceState.Full && snapshotRelativePath(row);
        if (alias) relative.set(alias, relative.has(alias) ? null : path);
      }
      const available = path => {
        const entry = entries.get(path);
        if (entry?.info.state === SourceState.Rejected)
          fail("source rows: unavailable path: " + path + ": " + entry.info.reason.slice(0, 400), rows);
        check(entry, "unavailable path: " + path);
        return entry;
      };
      const file = path => {
        const entry = available(path);
        const { row, info } = entry;
        const initial = row.value.initial;
        check(info.file_revision === undefined, "operation requires a snapshot, not live ranges: " + path);
        check(initial.source_sha256 === info.source_sha256 && initial.path === info.resolved &&
          row.path === path, "receipt changed: " + path);
        if (entry.text === undefined) entry.text = full_read_text(row);
        return entry;
      };
      const lines = path => {
        const entry = file(path);
        if (!entry.offsets) {
          const { text } = entry;
          const end = entry.row.value.initial.total_lines;
          check(end <= sourceLineLimit, SOURCE_LINE_INDEX_OVER_BUDGET + path);
          const span = exactLineSpan({ text, selector: { kind: "lines", start: 1, end } });
          check(span || (end === 0 && text === ""), "inconsistent line count: " + path);
          entry.offsets = span?.offsets ?? [0];
        }
        return entry;
      };
      const group = (requests, width, project) => {
        check(Array.isArray(requests) && requests.length > 0 && requests.length <= readFilePathLimit,
          "expected 1–" + readFilePathLimit + " requests" + (Array.isArray(requests) ? "; got " + requests.length : ""));
        return Array.from(requests, tuple => {
          check(Array.isArray(tuple) && tuple.length === width, "invalid request tuple");
          return project(...tuple);
        });
      };
      // Resolve an alias for display only. Keep the published path on every result.
      const displayGroup = (requests, width, project) => group(requests, width, (path, ...args) => {
        if (typeof path === "string" && !entries.has(path)) {
          const key = relative.get(path.replaceAll("\\", "/"));
          check(key !== null, "ambiguous cwd-relative path: " + path);
          if (key !== undefined) path = key;
        }
        return project(path, ...args);
      });
      const window = (path, start, end) => {
        const { text, offsets, info } = lines(path);
        check(isLineWindow("lines", start, end) && end < offsets.length, "range outside source: " + path);
        return { path, source_sha256: info.source_sha256, start, end,
          text: text.slice(offsets[start - 1], offsets[end]) };
      };
      return {
        rows,
        // The lines that a read with line_ranges selected.
        numbered() {
          let remaining = 50000;
          const selected = new Map();
          for (const path of entries.keys()) {
            const { row, info } = available(path);
            const initial = row.value?.initial;
            check(initial?.path === info.resolved &&
              liveFileRevision(initial) === info.file_revision && initial.source_sha256 === info.source_sha256,
              "receipt changed: " + path);
            check(Array.isArray(row.value?.line_windows), "expected line_ranges results: " + path);
            selected.set(path, row.value.line_windows);
          }
          return Array.from(selected, ([path, windows]) => {
            return { ...entries.get(path).info, windows: windows.map(({ text, ...range }) => {
              remaining -= range.end - range.start + 1;
              check(remaining >= 0, "numbered output exceeds 50000 lines");
              const span = exactLineSpan({ text, selector: { kind: "lines", ...range } });
              check(span, "inconsistent window: " + path);
              return { ...range, lines: numberedSourceLines(span) };
            }) };
          });
        },
        focus(requests, context = 0) {
          return focusSource({integer, group:displayGroup, lines, check, isLineWindow, window, bytes}, requests, context);
        },
        locate(requests) {
          return displayGroup(requests, 2, (path, offset) => {
            const { text, offsets, info } = lines(path);
            check(Number.isSafeInteger(offset) && offset >= 0 && offset < text.length,
              "expected an in-source UTF-16 offset: " + path);
            let lo = 0, hi = offsets.length - 1;
            while (hi - lo > 1) {
              const mid = Math.floor((hi + lo) / 2);
              if (offsets[mid] <= offset) lo = mid;
              else hi = mid;
            }
            return { path, source_sha256: info.source_sha256, offset, line: lo + 1, column: offset - offsets[lo] + 1 };
          });
        },
      };
    };
}
