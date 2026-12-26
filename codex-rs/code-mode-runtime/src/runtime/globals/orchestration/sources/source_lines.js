// Share exact line boundaries and numbered projections across native and batch reads.
const nextLf = Function.prototype.call.bind(String.prototype.indexOf);
const pushSourceEntry = Function.prototype.call.bind(Array.prototype.push);
const sliceSourceText = Function.prototype.call.bind(String.prototype.slice);

// Keep LF boundaries in UTF-16 slice units. A final unterminated line adds
// an endpoint but does not count against the caller's LF limit.
function sourceLineOffsets(text, maxLf = Infinity) {
  const offsets = [0];
  for (let lf = nextLf(text, "\n", 0); lf !== -1; lf = nextLf(text, "\n", lf + 1)) {
    if (offsets.length > maxLf) return null;
    pushSourceEntry(offsets, lf + 1);
  }
  if (offsets[offsets.length - 1] !== text.length) pushSourceEntry(offsets, text.length);
  return offsets;
}

function numberedSourceLines({ start, text, offsets }) {
  const rows = [];
  for (let i = 0; i < offsets.length - 1; ++i)
    pushSourceEntry(rows, [start + i, sliceSourceText(text, offsets[i], offsets[i + 1])]);
  return rows;
}

const maxSourceBatchBytes = 8 * 1024 * 1024;
const maxLiveLineRecoveryPages = 64;

function exactSourceLineSpan(text, start, end) {
  const offsets = sourceLineOffsets(text);
  return offsets.length - 1 === end - start + 1 ? { start, end, text, offsets } : null;
}

// The live line scan has already located the exact byte extents. Use its
// revision and only the gaps between delivered bodies; never repeat the
// scan, alter a native receipt, or issue a snapshot/whole-file proof.
async function completeLiveLines(evidence, requested, { path, dispatch, reserve, admitPage, fail, locator = "error.evidence" }) {
  const {initial, pages} = evidence;
  const reject = message => fail("incomplete live line selection: " + message, evidence);
  const revision = liveFileRevision(initial);
  const recovery = initial.range_recovery;
  const args = recovery?.arguments;
  const same = (a, b) => a?.kind === b.kind && a.start === b.start && a.end === b.end;
  if (!revision || initial.complete !== false || initial.delivered_selection_complete !== false ||
      initial.retained_artifact_complete !== false || !initial.environment_id || !initial.canonical_uri ||
      !Number.isSafeInteger(initial.file_bytes) || !Number.isSafeInteger(initial.total_lines) ||
      recovery?.tool !== "read_file" || args?.path !== initial.path || args.if_file_revision !== revision ||
      !Array.isArray(args.selectors) || !Array.isArray(initial.results) ||
      initial.results.length !== requested.length)
    reject(fileReadFailure(initial, "missing revision or exact byte cursor"));

  const encoder = new TextEncoder();
  const decoder = new TextDecoder("utf-8", {fatal:true, ignoreBOM:true});
  let count = 0;
  const spans = initial.results.map((row, i) => {
    const selector = requested[i], next = row.continuation, range = row.canonical_range;
    if (row.selector_index !== i || !same(row.selector, selector) ||
        selector.start > initial.total_lines || row.complete !== (next == null))
      reject("missing or inconsistent native line selection");
    if (next != null && (next.kind !== "bytes" || !same(args.selectors[count++], next)))
      reject("unbound byte continuation");
    const omitted = selectorOmitted(row.status);
    const start = omitted ? next?.start : range?.start;
    const end = next?.end ?? range?.end;
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) ||
        start < 0 || end <= start || end > initial.file_bytes)
      reject("invalid requested extent");
    if (omitted) {
      if (!next || row.text !== undefined || row.data_base64 !== undefined ||
          (range && (range.start !== start || range.end !== end)))
        reject("invalid omitted line range");
      return {selector, start, end};
    }
    if (row.status !== SelectorStatus.Ok || typeof row.text !== "string" ||
        row.data_base64 !== undefined || !row.text.isWellFormed())
      reject("invalid line prefix");
    const prefix = encoder.encode(row.text);
    if (prefix.length !== row.exact_bytes || start + prefix.length !== range.end ||
        (next && (next.start !== range.end || next.start >= end)))
      reject("line prefix does not meet its continuation");
    return {selector, start, end, prefix};
  });
  if (!count || count !== args.selectors.length) reject("incomplete continuation manifest");
  // Charge the requested windows, including duplicates, before allocating or
  // awaiting any follow-up. Overlap and adjacency share one byte acquisition.
  reserve(spans.reduce((n, span) => n + span.end - span.start, 0));
  for (const scope of byteScopeUnion(spans)) {
    const members = spans.filter(s => scope.start <= s.start && s.end <= scope.end);
    const data = new Uint8Array(scope.end - scope.start);
    let offset = scope.start;
    const fill = async end => {
      while (offset < end) {
        const selector = {kind:"bytes", start:offset, end};
        const request = { tool: "read_file", arguments: {
          path, if_file_revision: revision, selectors: [selector],
        } };
        if (!admitPage()) {
          evidence.recovery = request;
          reject(`live line recovery call limit reached; call not sent. Use tools.read_file(${locator}.recovery.arguments) for these bytes only, and keep the same file revision`);
        }
        let page;
        try {
          page = await dispatch(request.arguments);
        } catch (cause) {
          evidence.cause = cause;
          evidence.attempted = request;
          reject(`byte continuation failed; see ${locator}.cause and ${locator}.attempted.arguments for the failed revision-bound read. Do not continue without that revision`);
        }
        pages.push(page);
        const row = page?.results?.[0], range = row?.canonical_range;
        if (page?.tool_failure || liveFileRevision(page) !== revision ||
            page.path !== initial.path || page.canonical_uri !== initial.canonical_uri ||
            page.environment_id !== initial.environment_id || page.file_bytes !== initial.file_bytes ||
            page.retained_artifact_complete !== false || page.results?.length !== 1 ||
            row?.selector_index !== 0 || !same(row.selector, selector) ||
            row.status !== SelectorStatus.Ok || range?.start !== offset ||
            !Number.isSafeInteger(range.end) || range.end <= offset || range.end > end)
          reject(fileReadFailure(page, "changed identity or noncontiguous range"));
        const done = range.end === end;
        if (row.complete !== done || page.complete !== done || page.delivered_selection_complete !== done ||
            (done ? row.continuation != null :
              !same(row.continuation, {kind:"bytes", start:range.end, end})))
          reject("invalid continuation progress");
        if (typeof row.text !== "string" || !row.text.isWellFormed() || row.data_base64 !== undefined)
          reject("byte continuation is not displayable UTF-8");
        const body = encoder.encode(row.text);
        if (row.exact_bytes !== body.length || body.length !== range.end - offset)
          reject("inconsistent continuation byte count");
        data.set(body, offset - scope.start);
        offset = range.end;
      }
    };
    for (const span of members.filter(s => s.prefix).sort((a, b) => a.start - b.start)) {
      await fill(span.start);
      data.set(span.prefix, span.start - scope.start);
      offset = Math.max(offset, span.start + span.prefix.length);
    }
    await fill(scope.end);
    for (const span of members) {
      try {
        span.text = decoder.decode(data.subarray(span.start - scope.start, span.end - scope.start));
      } catch {
        reject("invalid UTF-8 line boundary");
      }
    }
  }
  return spans.map(({selector: {start, end: requestedEnd}, text}) => {
    const end = Math.min(requestedEnd, initial.total_lines);
    if (!exactSourceLineSpan(text, start, end))
      fail("incomplete file selection: native line span cannot be sliced exactly", evidence);
    return {start, end, text, ...(end !== requestedEnd && {requested_end: requestedEnd})};
  });
}

function installSourceLines({fail, isLineWindow, arrayMap}) {
  // Index the exact delivered text without normalizing CRLF, Unicode, empty
  // lines or a final line without LF. A clipped or missing line is not a span.
  function exactLineSpan(row, totalLines) {
    const { kind, start, end: requestedEnd } = row?.selector ?? {};
    if (!isLineWindow(kind, start, requestedEnd)) return null;
    const end = totalLines === undefined ? requestedEnd : Math.min(requestedEnd, totalLines);
    const text = row?.text;
    if (!isLineWindow(kind, start, end) || typeof text !== "string") return null;
    return exactSourceLineSpan(text, start, end);
  }

  Object.defineProperty(globalThis, "bindSourceLines", {
    value: function bindSourceLines(read, index = 0) {
      const row = read?.results?.[index];
      const revision = liveFileRevision(read);
      // The selected row owns its coverage. An oversized sibling does not
      // invalidate the exact lines and source identity already delivered.
      if (!row || !selectorComplete(row) ||
          typeof read.path !== "string" || !read.path ||
          typeof read.environment_id !== "string" || !read.environment_id ||
          (!revision && (typeof read.source_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(read.source_sha256))))
        return null;
      const span = exactLineSpan(row);
      if (!span) return null;
      const source = { path: read.path, environment_id: read.environment_id,
        ...(revision ? { file_revision: revision } : { sha256: read.source_sha256 }) };
      if (read.retained_artifact_complete === true && typeof read.artifact_id === "string" &&
          read.artifact_id && typeof read.canonical_sha256 === "string" &&
          /^[a-f0-9]{64}$/.test(read.canonical_sha256) &&
          Number.isSafeInteger(read.canonical_bytes) && read.canonical_bytes >= 0) {
        Object.assign(source, { artifact_id: read.artifact_id,
          canonical_sha256: read.canonical_sha256, canonical_bytes: read.canonical_bytes });
      }
      return { source, rows: numberedSourceLines(span) };
    },
  });

  // The compact text-only action is for an explicit local range. Callers can
  // prebind an alias; it never replaces read_file or returns incomplete text.
  Object.defineProperty(globalThis, "read_source_lines", {
    value: async function read_source_lines(path, start, end) {
      if (typeof path !== "string" || !path || !isLineWindow("lines", start, end))
        throw new TypeError("expected a file path and positive inclusive line bounds");
      const [row] = await globalThis.read_files([path], {line_ranges:{[path]:[[start, end]]}});
      if (row.status === BatchStatus.Rejected)
        fail("exact line selection unavailable: " + readRowIssue(row), row.reason?.evidence ?? row);
      if (row.value.selection_complete !== true)
        fail("exact line selection unavailable: clipped at EOF", row.value);
      return row.value.line_windows[0].text;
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
        text = sliceSourceText(span.text, span.offsets[start - span.start], span.offsets[end - span.start + 1]);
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
      return { artifact_id, sha256, bytes, ...restoreLineWindows(selectors, [row], reject, receipt.total_lines)[0] };
    },
  });
}
