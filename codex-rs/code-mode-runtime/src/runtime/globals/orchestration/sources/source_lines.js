const nextLf = Function.prototype.call.bind(String.prototype.indexOf);
const pushLineOffset = Function.prototype.call.bind(Array.prototype.push);

// Keep LF boundaries in UTF-16 slice units. A final unterminated line adds
// an endpoint but does not count against the caller's LF limit.
function sourceLineOffsets(text, maxLf = Infinity) {
  const offsets = [0];
  for (let lf = nextLf(text, "\n", 0); lf !== -1; lf = nextLf(text, "\n", lf + 1)) {
    if (offsets.length > maxLf) return null;
    pushLineOffset(offsets, lf + 1);
  }
  if (offsets[offsets.length - 1] !== text.length) pushLineOffset(offsets, text.length);
  return offsets;
}

function installSourceLines({fail, capability, isLineWindow, arrayPush, arrayMap}) {
  const sliceText = Function.prototype.call.bind(String.prototype.slice);
  // Index the exact delivered text without normalizing CRLF, Unicode, empty
  // lines or a final line without LF. A clipped or missing line is not a span.
  function exactLineSpan(row, totalLines) {
    const { kind, start, end: requestedEnd } = row?.selector ?? {};
    if (!isLineWindow(kind, start, requestedEnd)) return null;
    const end = totalLines === undefined ? requestedEnd : Math.min(requestedEnd, totalLines);
    const text = row?.text;
    if (!isLineWindow(kind, start, end) || typeof text !== "string") return null;
    const offsets = sourceLineOffsets(text);
    return offsets.length - 1 === end - start + 1 ? { start, end, text, offsets } : null;
  }

  Object.defineProperty(globalThis, "bindSourceLines", {
    value: function bindSourceLines(read, index = 0) {
      const row = read?.results?.[index];
      const revision = liveFileRevision(read);
      if (read?.complete !== true || row?.complete !== true || row.status !== SelectorStatus.Ok ||
          typeof read.path !== "string" || !read.path ||
          typeof read.environment_id !== "string" || !read.environment_id ||
          (!revision && (typeof read.source_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(read.source_sha256))))
        return null;
      const span = exactLineSpan(row);
      if (!span) return null;
      const { start, end, text, offsets } = span;
      const source = { path: read.path, environment_id: read.environment_id,
        ...(revision ? { file_revision: revision } : { sha256: read.source_sha256 }) };
      if (read.retained_artifact_complete === true && typeof read.artifact_id === "string" &&
          read.artifact_id && typeof read.canonical_sha256 === "string" &&
          /^[a-f0-9]{64}$/.test(read.canonical_sha256) &&
          Number.isSafeInteger(read.canonical_bytes) && read.canonical_bytes >= 0) {
        Object.assign(source, { artifact_id: read.artifact_id,
          canonical_sha256: read.canonical_sha256, canonical_bytes: read.canonical_bytes });
      }
      const rows = [];
      for (let i = 0; i < end - start + 1; i++)
        arrayPush(rows, [start + i, sliceText(text, offsets[i], offsets[i + 1])]);
      return { source, rows };
    },
  });

  // The compact text-only action is for an explicit local range. Callers can
  // prebind an alias; it never replaces read_file or returns incomplete text.
  Object.defineProperty(globalThis, "read_source_lines", {
    value: async function read_source_lines(path, start, end) {
      if (typeof path !== "string" || !path || !isLineWindow("lines", start, end))
        throw new TypeError("expected a file path and positive inclusive line bounds");
      const read = await capability("read_file")({ path, selectors: [{ kind: "lines", start, end }] });
      const row = read?.results?.[0];
      if (read?.complete !== true || read.results?.length !== 1 ||
          row?.complete !== true || row.status !== SelectorStatus.Ok ||
          row.selector?.start !== start || row.selector?.end !== end || !exactLineSpan(row))
        fail(fileReadFailure(read, "exact line selection unavailable"), read);
      return row.text;
    },
  });

  function restoreLineWindows(requested, results, reject, totalLines) {
    const spans = arrayMap(results, (row) => {
      const span = exactLineSpan(row, totalLines);
      if (!span) reject("native line span cannot be sliced exactly");
      return span;
    });
    const cached = new Map();
    return arrayMap(requested, ({ start, end: requestedEnd }) => {
      const end = totalLines === undefined ? requestedEnd : Math.min(requestedEnd, totalLines);
      if (start > end) reject(`line window starts at ${start}, past EOF (${totalLines} lines)`);
      const key = start + ":" + end;
      let text = cached.get(key);
      if (text === undefined) {
        const span = spans.find((row) => row.start <= start && row.end >= end);
        if (!span) reject("native selection omitted a requested line window");
        text = sliceText(span.text, span.offsets[start - span.start], span.offsets[end - span.start + 1]);
        cached.set(key, text);
      }
      return { start, end, text, ...(end !== requestedEnd && { requested_end: requestedEnd }) };
    });
  }
  return {exactLineSpan, restoreLineWindows};
}

function installEditEvidence({fail, capability, isLineWindow}, restoreLineWindows) {
  // Project one caller-selected edit window; the native reader owns the full
  // snapshot. A saved locator selects only the old snapshot, never a live path.
  Object.defineProperty(globalThis, "read_edit_evidence", {
    value: async function read_edit_evidence(pathOrSnapshot, start, end) {
      if (!isLineWindow("lines", start, end))
        throw new TypeError("read_edit_evidence requires positive inclusive line bounds");
      const selectors = [{ kind: "lines", start, end }];
      if (pathOrSnapshot && typeof pathOrSnapshot === "object") {
        const { artifact_id, sha256, bytes } = pathOrSnapshot;
        if (typeof artifact_id !== "string" || !artifact_id ||
            typeof sha256 !== "string" || !/^[a-f0-9]{64}$/.test(sha256) ||
            !Number.isSafeInteger(bytes) || bytes < 1)
          throw new TypeError("read_edit_evidence requires a complete snapshot locator");
        const selected = await globalThis.select_output({ artifact_id, selectors }, {
          expected_sha256: sha256, expected_bytes: bytes, preserve_line_windows: true,
        });
        return { artifact_id, sha256, bytes, ...selected.line_windows[0] };
      }
      if (typeof pathOrSnapshot !== "string" || !pathOrSnapshot.trim() ||
          /^context:/.test(pathOrSnapshot))
        throw new TypeError("read_edit_evidence requires a source path or snapshot locator");
      const receipt = await capability("read_file")({ path: pathOrSnapshot, selectors });
      const reject = message => fail("read_edit_evidence: " + message, receipt);
      const artifact_id = receipt?.artifact_id;
      const sha256 = receipt?.canonical_sha256 ?? receipt?.source_sha256;
      const bytes = receipt?.canonical_bytes;
      const row = receipt?.results?.[0];
      if (receipt?.complete !== true || receipt.retained_artifact_complete !== true ||
          typeof artifact_id !== "string" || !artifact_id ||
          typeof sha256 !== "string" || !/^[a-f0-9]{64}$/.test(sha256) ||
          !Number.isSafeInteger(bytes) || bytes < 1 ||
          receipt.results?.length !== 1 || row == null || !selectorComplete(row) ||
          row.selector?.kind !== "lines" || row.selector.start !== start || row.selector.end !== end)
        reject(fileReadFailure(receipt, "complete selection and retained source snapshot required"));
      return { artifact_id, sha256, bytes, ...restoreLineWindows(selectors, [row], reject)[0] };
    },
  });
}
