// Select retained output without replaying its producer.
function installOutputSelection(common, restoreLineWindows) {
  const { fail, integer, capped, bytes, capability, nativeIsArray, arrayPush, arrayMap, arrayEvery,
    nativeStringify, isLineWindow } = common;
  // Mirror the command-log owner's union without ever reading through a gap.
  function contiguousCommandWindow(selectors) {
    if (!selectors.length || selectors.length > 64) return null;
    const windowKind = selectors[0]?.kind;
    const spans = [];
    for (const selector of selectors) {
      const { kind, start, end } = selector ?? {};
      if (kind !== windowKind || !(isLineWindow(kind, start, end) ||
          (kind === "bytes" && Number.isSafeInteger(start) && Number.isSafeInteger(end) &&
            start >= 0 && end >= start))) return null;
      arrayPush(spans, { start, end });
    }
    spans.sort((a, b) => a.start - b.start);
    const start = spans[0].start;
    let end = spans[0].end;
    for (let i = 1; i < spans.length; ++i) {
      // Lines have inclusive ends; byte ranges are half-open.
      if (spans[i].start - end > (windowKind === "lines" ? 1 : 0)) return null;
      end = Math.max(end, spans[i].end);
    }
    return { kind: windowKind, start, end };
  }
  const commandRecipeUnavailable = "select_output: no matching recovery recipe for a drained, complete command.";
  const resumeCommandOwner = " Resume the same owner with await await_command(error.evidence); do not relaunch.";
  const selectRetainedCommandRanges = " The handle is error.evidence.output_reference.artifact_id. For ranges verified to be retained, call tools.read_tool_output with that artifact_id and selectors for those ranges only. Check output_reference.capture_complete and missing_bytes; do not treat a partial capture as complete.";
  const commandOutputUnavailable = " No verified retrievable artifact or resumable handle was issued in error.evidence. Keep any delivered output and report the gap; do not relaunch.";
  const unsupportedSelectionStop = "no automatic continuation was dispatched; use error.evidence.initial.continuation_stop.reason, resumable and message. When permitted, pass its remaining_selectors as selectors with initial.artifact_id and source_thread_id to tools.read_tool_output";
  const unsupportedSelectionWithoutProgress = "no automatic continuation was dispatched; the current budget did not deliver a selection or advance a page. Keep the original receipt and do not repeat it at the same budget";
  const unsupportedSelectionRows = "no automatic continuation was dispatched; use error.evidence.initial.results for row status, message, continuation and child_selectors. Keep delivered rows; if a required extent has no valid route, report the gap";
  const incompleteCommandRanges = "incomplete command capture; selection_complete remains false. Exact retained extents already delivered are in error.evidence.delivered_ranges, indexed into initial.results. These are not authenticated historical bytes or evidence of the unavailable output";
  const pendingCommandRanges = "; for the remaining bounded selectors in this capture, use tools.read_tool_output(error.evidence.recovery.arguments). Verify the same owner, artifact, canonical hash and retained size on return; do not relaunch";
  // Byte ranges name their exact retained scope even when an earlier window
  // exhausts the page. Complete the already-selected gaps without asking the
  // model to interpret aggregate omission, re-read a prefix, or fill holes.
  function commandByteScopes(selectors, minimum = 2) {
    if (!arrayEvery(selectors, s => s?.kind === "bytes" &&
        Number.isSafeInteger(s.start) && Number.isSafeInteger(s.end) &&
        s.start >= 0 && s.start <= s.end)) return null;
    const scopes = byteScopeUnion(selectors);
    return scopes.length >= minimum ? scopes : null;
  }
  function commandRangeScopes(selectors) {
    const lineScopes = [], byteScopes = [];
    for (const s of selectors) {
      const { kind, start, end } = s ?? {};
      if (isLineWindow(kind, start, end))
        arrayPush(lineScopes, { start: start - 1, end }); // Inclusive lines -> half-open intervals.
      else if (kind === "bytes" && Number.isSafeInteger(start) &&
               Number.isSafeInteger(end) && start >= 0 && end >= start)
        arrayPush(byteScopes, { start, end });
    }
    return { lines: byteScopeUnion(lineScopes), bytes: byteScopeUnion(byteScopes) };
  }

  // An explicit range can contain valid retained bytes even though the full
  // command capture failed. Keep evidence and a manual route, never success.
  function describeIncompleteCommandRanges(evidence, requested, max_bytes) {
    const { initial } = evidence;
    const { results, canonical_bytes: size, unavailable_ranges: unavailable } = initial;
    if (!requested || initial.historical_authenticity !== Authenticity.Unverified ||
        initial.retained_artifact_complete !== false || initial.retained_bytes !== size ||
        initial.continuation_stop || !nativeIsArray(results) || !results.length || results.length > 64 ||
        (unavailable !== undefined && (!nativeIsArray(unavailable) || !arrayEvery(unavailable, span =>
          Number.isSafeInteger(span?.start) && Number.isSafeInteger(span?.end) &&
          span.start >= size && span.end > span.start))))
      return false;
    const scopes = commandRangeScopes(requested);
    const delivered = [], byteGaps = [], lineGaps = [];
    for (let i = 0; i < results.length; ++i) {
      const row = results[i], selector = row?.selector;
      const { kind, start, end } = selector ?? {};
      const lines = isLineWindow(kind, start, end);
      if (!(lines ? scopes.lines.some(s => s.start <= start - 1 && end <= s.end) :
          kind === "bytes" && Number.isSafeInteger(start) && Number.isSafeInteger(end) &&
          start <= end && end <= size && scopes.bytes.some(s => s.start <= start && end <= s.end)))
        continue;
      const range = row.canonical_range, next = row.continuation;
      const hasText = typeof row.text === "string", hasBase64 = typeof row.data_base64 === "string";
      if (!lines && row.status === SelectorStatus.AggregateOmitted && row.complete === false &&
          !range && row.exact_bytes == null && !hasText && !hasBase64 && start < end &&
          (next == null || (next.kind === "bytes" && next.start === start && next.end === end))) {
        arrayPush(byteGaps, { start, end });
        continue;
      }
      if ((row.status !== SelectorStatus.Ok && row.status !== SelectorStatus.SelectorTooLarge) ||
          !Number.isSafeInteger(range?.start) || !Number.isSafeInteger(range?.end) ||
          range.start < 0 || range.start > range.end || range.end > size || hasText === hasBase64 ||
          row.exact_bytes !== range.end - range.start ||
          (!lines && (range.start !== start || range.end > end)))
        continue;
      let length;
      try {
        length = hasText ? bytes(row.text) :
          Uint8Array.fromBase64(row.data_base64, { lastChunkHandling: "strict" }).length;
      } catch { continue; }
      if (length !== row.exact_bytes) continue;

      if (row.status === SelectorStatus.Ok && row.complete === true && next == null &&
          (lines || range.end === end)) {
        // The original request may end beyond retained EOF; nothing past
        // that boundary is represented by this delivered row.
      } else if (row.complete === false && !lines && row.status === SelectorStatus.Ok &&
                 length > 0 && next?.kind === "bytes" && next.start === range.end &&
                 next.start < end && next.end === end) {
        arrayPush(byteGaps, { start: next.start, end });
      } else if (row.complete === false && lines && row.status === SelectorStatus.SelectorTooLarge &&
                 length === 0 && next?.kind === "bytes" && next.start === range.end &&
                 Number.isSafeInteger(next.end) && next.end > next.start && next.end <= size) {
        arrayPush(byteGaps, { start: next.start, end: next.end });
      } else if (row.complete === false && lines && row.status === SelectorStatus.Ok &&
                 isLineWindow(next?.kind, next?.start, next?.end) && next.end === end &&
                 next.start >= start && (length === 0 || next.start > start)) {
        arrayPush(lineGaps, { kind: "lines", start: next.start, end });
      } else {
        continue;
      }
      if (length > 0)
        arrayPush(delivered, { result_index: i, start: range.start, end: range.end });
    }

    if (!delivered.length && !byteGaps.length && !lineGaps.length) return false;
    evidence.delivered_ranges = delivered;
    const covered = byteScopeUnion(delivered);
    const pending = byteScopeUnion(byteGaps).flatMap(({ start, end }) => {
      const gaps = [];
      for (const span of covered) {
        if (span.end <= start) continue;
        if (span.start >= end) break;
        if (span.start > start) arrayPush(gaps, { kind: "bytes", start, end: span.start });
        start = span.end;
      }
      if (start < end) arrayPush(gaps, { kind: "bytes", start, end });
      return gaps;
    });
    for (const lines of lineGaps) arrayPush(pending, lines);
    if (pending.length) {
      evidence.recovery = { tool: "read_tool_output",
        arguments: retainedReadArguments(initial, pending.slice(0, 64), max_bytes) };
      if (pending.length > 64) evidence.remaining_selectors = pending.slice(64);
    }
    return true;
  }
  const byteWindowsLimit = "command-log byte windows exceed the recovery limits";
  async function recoverCommandByteWindows(evidence, scopes, read, reject,
    maxCalls = 64, maxBytes = 8 * 1024 * 1024, searchContext = false) {
    const { initial, pages } = evidence;
    const { artifact_id, source_thread_id, canonical_sha256, canonical_bytes } = initial;
    const matches = (selector, { start, end }) =>
      selector?.kind === "bytes" && selector.start === start && selector.end === end;
    let retained = 0;
    function consume(packet, expected, partial) {
      if (!sameSnapshotPage(packet, artifact_id, canonical_sha256, canonical_bytes) ||
          !retainedPageAuthority(packet, source_thread_id, Authenticity.Unverified) || packet.continuation_stop ||
          packet.delivered_selection_complete !== !partial || packet.results?.length !== expected.length)
        reject("command-log byte windows changed identity or coverage");
      retained += bytes(nativeStringify(packet));
      if (retained > maxBytes) reject(byteWindowsLimit);
      const pending = [];
      // Empty siblings have canonical coordinates even after budget exhaustion
      // and may sort ahead of an earlier omitted owner without coordinates.
      const ordered = [...packet.results].sort((a, b) => a.selector?.start - b.selector?.start);
      for (let index = 0; index < expected.length; ++index) {
        const window = expected[index], row = ordered[index];
        if (!matches(row?.selector, window)) reject("command-log byte windows changed scope");
        const { start, end } = window;
        if (partial && row.status === SelectorStatus.AggregateOmitted && row.complete === false &&
            row.canonical_range == null && row.exact_bytes == null &&
            row.text == null && row.data_base64 == null && matches(row.continuation, window)) {
          arrayPush(pending, window);
          continue;
        }
        const range = row.canonical_range;
        const next = range?.end;
        if (row.status !== SelectorStatus.Ok || range?.start !== start || !Number.isSafeInteger(next) ||
            next < start || (start < end && next === start) || next > end || row.exact_bytes !== next - start ||
            (typeof row.text === "string") === (typeof row.data_base64 === "string") ||
            row.complete !== (next === end) ||
            (next === end ? row.continuation != null :
              !partial || !matches(row.continuation, { start: next, end })))
          reject("command-log byte windows did not deliver the exact range");
        let length;
        try {
          length = typeof row.text === "string" ? bytes(row.text) :
            Uint8Array.fromBase64(row.data_base64, { lastChunkHandling: "strict" }).length;
        } catch (cause) {
          evidence.cause = cause;
          reject("command-log byte windows contain invalid encoded bytes");
        }
        if (length !== row.exact_bytes) reject("command-log byte windows have a mismatched byte count");
        if (next !== end) arrayPush(pending, { kind: "bytes", start: next, end });
      }
      return pending;
    }

    // A search already delivered coordinates. Its missing_context lists
    // exact gaps, not a prefix receipt or permission to advance the search.
    let pending;
    if (searchContext) {
      if (scopes.some(scope => scope.start === scope.end || scope.end > canonical_bytes))
        reject("search context is outside the retained log");
      retained = bytes(nativeStringify(initial));
      pending = scopes;
    } else {
      // The native owner clamps byte ends to its retained EOF.
      const bounded = scopes.map(scope => ({ ...scope, end: Math.min(scope.end, canonical_bytes) }));
      if (bounded.some(({ start, end }) => start > end)) reject("command-log byte window is outside the retained log");
      pending = consume(initial, bounded, true);
    }
    if (!pending.length) reject("command-log byte windows have no exact remainder");
    const chunkSize = 128 * 1024; // Leave space for UTF-8 escaping and the receipt envelope.
    let remaining = pending.reduce((total, { start, end }) => total + end - start, 0);
    while (pending.length) {
      if (Math.max(Math.ceil(pending.length / 64), Math.ceil(remaining / chunkSize)) > maxCalls - pages.length || remaining > maxBytes - retained) {
        const first = pending.slice(0, 64);
        if (pending.length > first.length) evidence.remaining_selectors = pending.slice(first.length);
        rejectAtRetainedReadLimit(evidence, reject, byteWindowsLimit,
          retainedReadArguments(initial, first, chunkSize));
      }
      const selectors = [];
      let budget = chunkSize;
      while (pending.length && budget > 0 && selectors.length < 64) {
        const window = pending[0], count = Math.min(budget, window.end - window.start);
        const end = window.start + count;
        arrayPush(selectors, { ...window, end });
        if (end === window.end) pending.shift();
        else window.start = end;
        budget -= count;
      }
      const max_bytes = chunkSize - budget;
      const args = retainedReadArguments(initial, selectors, max_bytes);
      let page;
      try {
        page = await read(args);
      } catch (cause) {
        rejectRetainedReadFailure(evidence, reject, "command-log byte continuation failed", args, cause);
      }
      arrayPush(pages, page);
      consume(page, selectors, false);
      remaining -= max_bytes;
    }
    evidence.selection_complete = true;
    return evidence;
  }
  const lineContinuationLimit = "command-log line continuation exceeds the recovery limits";
  // Follow one requested window. A line cursor can switch to exact bytes;
  // direct byte windows use the same decoder, bounds and receipt chain.
  async function recoverCommandWindow(
    evidence, window, pageBytes, read, reject, maxCalls = 64, maxBytes = 8 * 1024 * 1024,
  ) {
    const { initial, pages } = evidence;
    const chunkSize = 128 * 1024; // Room for escaping and native receipt metadata.
    const isSize = (n) => Number.isSafeInteger(n) && n >= 0;
    const chunks = [];
    let utf8 = true;
    let decoder;
    let retained = 0;
    let offset = window.kind === "bytes" ? window.start : undefined;
    let byteEnd = window.kind === "bytes" ? window.end : undefined;
    let selector = window;
    let page = initial;
    const byteLimitReached = (start) => {
      const message = "command-log byte continuation exceeds the recovery limits";
      if (start < byteEnd)
        rejectAtRetainedReadLimit(evidence, reject, message,
          retainedReadArguments(initial, [{ kind: "bytes", start, end: byteEnd }], chunkSize));
      reject(message);
    };

    for (;;) {
      const kind = selector.kind;
      const part = page?.results?.[0], range = part?.canonical_range;
      const hasText = typeof part?.text === "string", hasBase64 = typeof part?.data_base64 === "string";
      if (!sameSnapshotPage(page, initial.artifact_id, initial.canonical_sha256, initial.canonical_bytes) ||
          !retainedPageAuthority(page, initial.source_thread_id, Authenticity.Unverified) ||
          page.continuation_stop || page.results?.length !== 1 ||
          part?.selector?.kind !== kind || part.selector.start !== selector.start || part.selector.end !== selector.end ||
          !isSize(range?.start) || !isSize(range.end) || range.end < range.start ||
          range.end > initial.canonical_bytes || (offset !== undefined && offset !== range.start) ||
          part.exact_bytes !== range.end - range.start)
        reject(`command-log ${kind === "lines" ? "line" : "byte"} continuation changed identity or range`);

      const next = part.continuation;
      const complete = selectorComplete(part) &&
        page.delivered_selection_complete === true && !next;
      // Only the initial direct byte read can be a prefix. Our follow-ups
      // request exact chunks that fit and must deliver the whole chunk.
      const bytePrefix = kind === "bytes" && page === initial && part.status === SelectorStatus.Ok &&
        part.complete === false && page.delivered_selection_complete === false &&
        range.end > range.start && range.end < byteEnd &&
        next?.kind === "bytes" && next.start === range.end && next.end === byteEnd;
      if (kind === "bytes" && !bytePrefix && (!complete || range.end !== selector.end))
        reject("command-log byte continuation did not deliver the exact range");
      if (hasText === hasBase64)
        reject("command-log continuation lacks an exact byte representation");

      let data;
      if (hasBase64) {
        try {
          data = Uint8Array.fromBase64(part.data_base64, { lastChunkHandling: "strict" });
        } catch (cause) {
          evidence.cause = cause;
          reject("command-log continuation has invalid encoded bytes");
        }
      }
      if ((hasText ? bytes(part.text) : data.length) !== part.exact_bytes)
        reject("command-log continuation has a mismatched byte count");

      retained += bytes(nativeStringify(page));
      if (retained > maxBytes) {
        if (kind === "bytes") byteLimitReached(range.end);
        reject(lineContinuationLimit);
      }

      offset = range.end;
      if (kind === "bytes") {
        if (utf8) {
          try {
            decoder ??= new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
            arrayPush(chunks, decoder.decode(data ?? new TextEncoder().encode(part.text),
              { stream: offset !== byteEnd }));
          } catch { utf8 = false; } // Keep exact native pages for a non-UTF-8 log.
        }
        if (offset === byteEnd) break;
      } else {
        if (hasText && utf8) arrayPush(chunks, part.text);
        else utf8 = false;
        if (complete) break;
        if (part.complete !== false || page.delivered_selection_complete !== false)
          reject("command-log line continuation did not return a partial selection");

        if (part.status === SelectorStatus.SelectorTooLarge && part.text === "" && part.exact_bytes === 0 &&
            next?.kind === "bytes" && next.start === offset &&
            isSize(next.end) && next.end > next.start && next.end <= initial.canonical_bytes) {
          byteEnd = next.end;
        } else {
          if (part.status !== SelectorStatus.Ok || part.exact_bytes === 0 ||
              !isLineWindow(next?.kind, next?.start, next?.end) ||
              next.start <= selector.start || next.end !== window.end)
            reject("command-log line continuation did not advance within the requested window");
          selector = { kind: "lines", start: next.start, end: window.end };
        }
      }

      const budget = maxBytes - retained;
      let max_bytes;
      if (byteEnd !== undefined) {
        const end = Math.min(offset + chunkSize, byteEnd);
        max_bytes = end - offset;
        if (Math.ceil((byteEnd - offset) / chunkSize) > maxCalls - pages.length ||
            byteEnd - offset > budget)
          byteLimitReached(offset);
        selector = { kind: "bytes", start: offset, end };
      } else {
        if (pages.length >= maxCalls || budget === 0)
          rejectAtRetainedReadLimit(evidence, reject, lineContinuationLimit,
            retainedReadArguments(initial, [selector], pageBytes ?? chunkSize));
        max_bytes = Math.min(pageBytes ?? budget, budget);
      }
      const args = retainedReadArguments(initial, [selector], max_bytes);
      try {
        page = await read(args);
      } catch (cause) {
        rejectRetainedReadFailure(evidence, reject, `command-log ${selector.kind} continuation failed`, args, cause);
      }
      arrayPush(pages, page);
    }
    if (utf8) evidence.command_log_text = chunks.join("");
    evidence.selection_complete = true;
    return evidence;
  }

  // Coalesce only explicitly authenticated line-window requests while native
  // I/O is in flight. No live-file read, settled error, or result is cached.
  const pendingLineSelections = new Map();
  async function readLineSelection(read, args, expectedSha, expectedBytes) {
    if (args.max_bytes !== undefined && !Number.isSafeInteger(args.max_bytes)) return read(args);
    const { artifact_id, source_thread_id, selectors, max_bytes } = args;
    // Length-prefix identity strings; no caller-controlled JSON hooks in the key.
    let key = artifact_id.length + ":" + artifact_id;
    key += source_thread_id === undefined ? "-" : source_thread_id.length + ":" + source_thread_id;
    key += ":" + expectedSha + ":" + expectedBytes + ":" + max_bytes + ":" + args.cell_recovery;
    for (const { start, end } of selectors) key += ":" + start + "-" + end;
    const existing = pendingLineSelections.get(key);
    if (existing) return existing;
    const pending = read(args);
    pendingLineSelections.set(key, pending);
    try {
      return await pending;
    } finally {
      pendingLineSelections.delete(key);
    }
  }

  // The owner parses UUIDs and echoes their canonical hyphenated spelling.
  const ownerId = owner => typeof owner === "string" ? owner.toLowerCase()
    .replace(/^(?:urn:uuid:|\{)([0-9a-f-]{36})\}?$/, "$1")
    .replace(/^([0-9a-f]{8})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{4})([0-9a-f]{12})$/, "$1-$2-$3-$4-$5") : owner;

  const startDirectory = "cell-recovery:start";
  // Only the cell producer's ordered byte gaps and exact successor are
  // traversable. Copy them before awaiting; never forward directory metadata.
  function cellBatch(details, reject, offset = 0, size = Number.MAX_SAFE_INTEGER, index = 0) {
    const { selectors, max_bytes, continuation } = details ?? {};
    if (details?.cell_recovery !== true || !nativeIsArray(selectors) || !selectors.length ||
        selectors.length > 64 || !Number.isSafeInteger(max_bytes) || max_bytes < 1)
      reject("invalid cell recovery controls");
    const ranges = [];
    for (const selector of selectors) {
      const { kind, start, end } = selector ?? {};
      if (kind !== "bytes" || !Number.isSafeInteger(start) || !Number.isSafeInteger(end) ||
          start < offset || end <= start || end > size)
        reject("invalid or repeated cell byte range");
      arrayPush(ranges, { kind, start, end });
      offset = end;
    }
    let sibling;
    if (continuation != null) {
      const { kind, id, start, end } = continuation;
      if (kind === "section" && id === "cell-recovery:" + index)
        sibling = { kind, id };
      else if (index === 0 && kind === "bytes" && Number.isSafeInteger(start) &&
          Number.isSafeInteger(end) && start >= offset && end > start && end <= size)
        sibling = { kind, start, end };
      else reject("invalid cell continuation");
    }
    return { selectors: ranges, max_bytes, sibling, offset };
  }

  async function recoverCell(evidence, reject, batch, max_calls, max_bytes) {
    const { accept, next, drain } = snapshotRecovery(common, evidence, reject, max_calls, max_bytes);
    const size = evidence.initial.canonical_bytes;
    let page = evidence.initial, offset = 0, index = 0;
    let directory = batch ? null : startDirectory;
    for (;;) {
      if (directory) {
        accept(page);
        const [row] = page.results;
        if (page.continuation_stop || page.delivered_selection_complete !== true ||
            page.results.length !== 1 || !selectorComplete(row) || row.selector?.kind !== "section" ||
            row.selector.id !== directory || row.value?.kind !== "directory" || row.value.section_id !== directory)
          reject("expected the complete cell recovery directory");
        batch = cellBatch(row.value.details, reject, offset, size, index);
        page = await next(batch.selectors, batch.max_bytes, true);
      }
      const { selectors, sibling } = batch;
      if (batch.offset > size || sibling?.end > size) reject("cell recovery exceeds the artifact");
      await drain(page, byteScopeUnion(selectors), true);
      if (!sibling) break;
      offset = batch.offset;
      if (sibling.kind === "bytes") {
        const tail = await next([sibling], batch.max_bytes, true);
        await drain(tail, [sibling], true);
        break;
      }
      directory = sibling.id;
      ++index;
      page = await next([sibling]);
    }
    evidence.selection_complete = true;
    return evidence;
  }

  // A direct selector request still selects only those rows, even a directory.
  // Only a cell notice or its read recipe authorizes directory expansion.
  Object.defineProperty(globalThis, "select_output", {
    value: async function select_output(
      request,
      { expected_sha256, expected_bytes, max_calls, max_bytes, preserve_line_windows = false } = {},
    ) {
      const isHash = (v) => typeof v === "string" && /^[a-f0-9]{64}$/.test(v);
      const isSize = (v) => Number.isSafeInteger(v) && v >= 0;
      // A command may itself report output_truncated. It still needs all
      // the command owner's close, capture and drain checks below.
      const implicit = request?.selectors === undefined;
      const command = implicit && (request?.output_reference != null || request?.terminal != null);
      const notice = implicit && !command && request?.artifact_id !== undefined && request.output_truncated === true;
      const directRecipe = implicit && !command && request?.tool === "read_tool_output" ? request : undefined;
      const boundRecipe = implicit && !command && !notice && request?.canonical_sha256 !== undefined &&
        request.canonical_bytes !== undefined
          ? request.recovery ?? directRecipe : undefined;
      const scopedSelectors = boundRecipe?.arguments?.selectors;
      const scoped = boundRecipe?.tool === "read_tool_output" &&
        nativeIsArray(scopedSelectors) && scopedSelectors.length !== 0 &&
        boundRecipe.arguments.cell_recovery === undefined &&
        !(scopedSelectors.length === 1 && scopedSelectors[0]?.kind === "section" && scopedSelectors[0].id === startDirectory);
      const recipe = notice ? request.recovery : scoped ? boundRecipe : directRecipe;
      let batch, directory = false;
      if (notice || recipe) {
        const args = recipe?.arguments;
        const invalid = message => fail("select_output: " + message, request);
        if (recipe?.tool !== "read_tool_output" || !args?.artifact_id ||
            (request.recovery_tool !== undefined && request.recovery_tool !== recipe.tool) ||
            (request.artifact_id !== undefined && request.artifact_id !== args.artifact_id) ||
            (request.source_thread_id !== undefined && args.source_thread_id !== undefined &&
              ownerId(request.source_thread_id) !== ownerId(args.source_thread_id)) ||
            (args.audit_only !== undefined && args.audit_only !== false))
          invalid("expected a matching recovery recipe");
        if ((request.canonical_sha256 !== undefined && expected_sha256 !== undefined &&
              request.canonical_sha256 !== expected_sha256) ||
            (request.canonical_bytes !== undefined && expected_bytes !== undefined &&
              request.canonical_bytes !== expected_bytes))
          invalid("recovery identity disagrees with its expected snapshot");
        if (expected_sha256 === undefined) expected_sha256 = request.canonical_sha256;
        if (expected_bytes === undefined) expected_bytes = request.canonical_bytes;
        const first = args.selectors?.[0];
        directory = nativeIsArray(args.selectors) && args.selectors.length === 1 &&
          first?.kind === "section" && first.id === startDirectory;
        if (scoped) {
          if (request.continuation != null || !isHash(expected_sha256) || !isSize(expected_bytes))
            invalid("scoped recovery requires an exact artifact identity and selectors");
        } else if (args.cell_recovery === true) {
          batch = cellBatch({ selectors: args.selectors, max_bytes: args.max_bytes,
            cell_recovery: true, continuation: request.continuation }, invalid);
        } else if (request.continuation != null || args.cell_recovery !== undefined ||
            (!directory && (!notice || args.selectors?.length !== 1 ||
              !["bytes", "lines", "json_pointer"].includes(first?.kind)))) {
          invalid("unsupported cell recovery route");
        }
        request = { artifact_id: args.artifact_id, source_thread_id: args.source_thread_id ?? request.source_thread_id,
          selectors: batch?.selectors ?? (directory ? [{kind: "section", id: startDirectory}] : args.selectors),
          max_bytes: batch?.max_bytes ?? args.max_bytes };
      } else if (command || (implicit && request?.artifact_id === undefined)) {
        const receipt = request?.terminal ?? request;
        const ref = receipt?.output_reference;
        const commandRecipe = receipt?.recovery ?? ref?.recovery;
        // Locator-only successes can have no display gaps. In that case
        // the output owner still supplies its bounded tail recipe.
        if (!closedCommand(receipt) || receipt.output_drained !== true ||
            ref?.retrieval_availability !== RetrievalAvailability.Available || ref.capture_complete !== true ||
            ref.missing_bytes !== 0 || !isSize(ref.retained_bytes) || commandRecipe?.tool !== "read_tool_output" ||
            !ref.artifact_id || commandRecipe.arguments?.artifact_id !== ref.artifact_id ||
            (receipt.artifact_id !== undefined && receipt.artifact_id !== ref.artifact_id) ||
            commandRecipe.arguments.source_thread_id !== undefined) {
          const hasHandle = !commandNeedsDecision(receipt) &&
            Number.isSafeInteger(receipt?.session_id) && receipt.session_id >= 0 &&
            receipt.session_capabilities?.polling === true &&
            typeof receipt.session_capabilities.incarnation === "string" &&
            receipt.session_capabilities.incarnation.length > 0;
          const hasRetainedArtifact = typeof ref?.artifact_id === "string" && ref.artifact_id.length > 0 &&
            ref.retrieval_availability === RetrievalAvailability.Available;
          fail(commandRecipeUnavailable + (hasHandle ? resumeCommandOwner :
            hasRetainedArtifact ? selectRetainedCommandRanges : commandOutputUnavailable), receipt);
        }
        if (expected_bytes !== undefined && expected_bytes !== ref.retained_bytes)
          fail("select_output: command length disagrees with expected bytes", receipt);
        expected_bytes = ref.retained_bytes;
        request = commandRecipe.arguments;
      }
      const { artifact_id, source_thread_id: owner, selectors, max_bytes: initial_max_bytes } = request;
      const source_thread_id = ownerId(owner);
      if (typeof artifact_id !== "string" || !artifact_id ||
          (source_thread_id !== undefined && (typeof source_thread_id !== "string" || !source_thread_id)))
        fail("select_output: missing or invalid artifact identity", { pages: [], selection_complete: false });
      if (!nativeIsArray(selectors) || !selectors.length)
        throw new TypeError("select_output: explicit selectors are required");
      if ((expected_sha256 !== undefined && !isHash(expected_sha256)) ||
          (expected_bytes !== undefined && !isSize(expected_bytes)))
        throw new TypeError("select_output: invalid expected artifact identity");
      if (max_calls !== undefined) integer(max_calls, 1, 64, "max_calls");
      max_bytes = capped(max_bytes, 8 * 1024 * 1024);
      if (max_bytes !== undefined) integer(max_bytes, 1, 8 * 1024 * 1024, "max_bytes");

      if (typeof preserve_line_windows !== "boolean")
        throw new TypeError("select_output: preserve_line_windows must be boolean");
      let requested = selectors;
      if (preserve_line_windows) {
        if (!isHash(expected_sha256) || !isSize(expected_bytes))
          throw new TypeError("select_output: line windows require the expected artifact hash and size");
        integer(selectors.length, 1, 64, "line window count");
        // Copy the effective requests across the native await, without retaining
        // caller objects or rewriting the native selector normalization rules.
        requested = [];
        for (const window of selectors) {
          const { kind, start, end } = window ?? {};
          if (!isLineWindow(kind, start, end))
            throw new TypeError("select_output: expected positive inclusive line windows");
          arrayPush(requested, { kind, start, end });
        }
      }

      const window = contiguousCommandWindow(requested);
      const byteScopes = requested.length <= 64 && !window && !preserve_line_windows ? commandByteScopes(requested) : null;
      // Copy only the requested coordinates for retained-prefix diagnostics.
      const rangeRequests = !implicit && !preserve_line_windows && request.cell_recovery !== true &&
        requested.length <= 64 ? arrayMap(requested, selector => ({
          kind: selector?.kind, start: selector?.start, end: selector?.end,
        })) : null;
      const read = capability("read_tool_output");
      const args = { artifact_id, source_thread_id: owner, selectors: requested, max_bytes: initial_max_bytes };
      if (batch || (!implicit && request.cell_recovery === true)) args.cell_recovery = true;
      const initial = preserve_line_windows
        ? await readLineSelection(read, args, expected_sha256, expected_bytes)
        : await read(args);
      const evidence = { initial, pages: [], selection_complete: false };
      const reject = (message) => fail(`select_output: ${message}`, evidence);
      const withinLimit = (result) => {
        // Charge each native receipt once. command_log_text is reconstructed
        // from those same bounded bytes, not another retrieval.
        const limit = max_bytes ?? 8 * 1024 * 1024;
        const size = packet => bytes(nativeStringify(packet, (_key, value) =>
          typeof value === "bigint" ? JSON.rawJSON(value.toString()) : value));
        if (result.pages.reduce((total, packet) => total + size(packet), size(result.initial)) > limit) {
          fail("select_output: aggregate selection byte budget exceeded",
            { ...result, selection_complete: false });
        }
        return result;
      };
      if (initial?.artifact_id !== artifact_id || initial.source_thread_id !== source_thread_id ||
          !isHash(initial.canonical_sha256) || !isSize(initial.canonical_bytes) ||
          (expected_sha256 !== undefined && initial.canonical_sha256 !== expected_sha256) ||
          (expected_bytes !== undefined && initial.canonical_bytes !== expected_bytes))
        reject("native selection has missing or mismatched identity");

      if (initial.retained_artifact_complete !== true || initial.unavailable_ranges?.length ||
          !nativeIsArray(initial.results) || !initial.results.length) {
        if (describeIncompleteCommandRanges(evidence, rangeRequests, initial_max_bytes))
          reject(incompleteCommandRanges + (evidence.recovery ? pendingCommandRanges : ""));
        reject("selection evidence or retained capture is incomplete");
      }

      const invalid = initial.results.find(result =>
        result.status === SelectorStatus.Invalid && typeof result.message === "string" && result.message);
      if (invalid) reject(`native selector rejected: ${invalid.message.replace(/[\r\n]+/g, " ").slice(0, 300)}`);

      const authenticity = initial.historical_authenticity;
      if (recipe && !scoped && authenticity !== Authenticity.Authenticated)
        reject("cell recovery requires an authenticated snapshot");
      if (batch || directory)
        return recoverCell(evidence, reject, batch, max_calls, max_bytes);
      const stop = initial.continuation_stop;
      if (!stop && initial.delivered_selection_complete === true &&
          (authenticity === Authenticity.Authenticated || authenticity === Authenticity.Unverified) &&
          arrayEvery(initial.results, (result) => selectorComplete(result))) {
        // Keep the native authenticity label: a complete command-log selection
        // bound to the requested artifact is not an authenticated snapshot.
        if (preserve_line_windows) {
          if (authenticity !== Authenticity.Authenticated) reject("line windows require an authenticated snapshot");
          evidence.line_windows = restoreLineWindows(requested, initial.results, reject);
        } else if (authenticity === Authenticity.Unverified && initial.results.length === 1) {
          // A single UTF-8 window has the same text contract with or without
          // continuation pages. Never join disjoint ranges or decode binary as text.
          const part = initial.results[0];
          const wholeTail = requested.length === 1 && requested[0]?.kind === "tail" &&
            part.selector?.kind === "tail" && part.canonical_range?.start === 0 &&
            part.canonical_range.end === initial.canonical_bytes && part.exact_bytes === initial.canonical_bytes;
          if ((wholeTail || (window && part.selector?.kind === window.kind)) && typeof part.text === "string")
            evidence.command_log_text = part.text;
        }
        evidence.selection_complete = true;
        return withinLimit(evidence);
      }
      if (preserve_line_windows) reject("line windows need a complete native selection");

      if (!stop && authenticity === Authenticity.Unverified && initial.delivered_selection_complete === false &&
          initial.results.length === 1) {
        const part = initial.results[0];
        const value = part.value;
        if (requested.length === 1 && part.selector?.kind === "search" && part.status === SelectorStatus.Ok &&
            part.complete === false && nativeIsArray(value?.missing_context)) {
          const gaps = commandByteScopes(value.missing_context, 1);
          if (!gaps || value.coverage_complete !== true || value.page_shortened || part.selector.enclosing)
            reject("incomplete search; missing hydration extents are in error.evidence.initial.results[0].value.missing_context; results[0].continuation is the separate match cursor, not a hydration recipe");
          return withinLimit(await recoverCommandByteWindows(evidence, gaps, read, reject, max_calls, max_bytes, true));
        }
        // Only follow native cursors within the window already requested.
        const follow = part.continuation;
        if (window?.kind === "lines" && (follow?.kind === "lines" || follow?.kind === "bytes"))
          return withinLimit(await recoverCommandWindow(evidence, window, initial_max_bytes, read, reject, max_calls, max_bytes));
        if (window?.kind === "bytes" && follow?.kind === "bytes") {
          // Native byte selectors clamp an oversized end to the retained EOF.
          const clamped = { ...window, end: Math.min(window.end, initial.canonical_bytes) };
          return withinLimit(await recoverCommandWindow(evidence, clamped, initial_max_bytes, read, reject, max_calls, max_bytes));
        }
      }
      if (!stop && authenticity === Authenticity.Unverified && initial.delivered_selection_complete === false && byteScopes)
        return withinLimit(await recoverCommandByteWindows(evidence, byteScopes, read, reject, max_calls, max_bytes));
      if (initial.delivered_selection_complete !== false || authenticity !== Authenticity.Authenticated ||
          !resumableBudgetStop(stop) ||
          !nativeIsArray(stop.remaining_selectors) || !stop.remaining_selectors.length ||
          stop.remaining_selectors.length > 64)
        reject(stop ? unsupportedSelectionStop : unsupportedSelectionRows);

      if (!arrayEvery(initial.results, (result) => result.selector?.kind === "bytes") ||
          !arrayEvery(stop.remaining_selectors, (selector) => selector.kind === "bytes")) {
        const progressed = initial.results.some(result => selectorComplete(result) ||
          result.exact_bytes > 0 || result.value?.matches_returned > 0 || result.value?.rows_scanned > 0);
        if (!progressed) reject(unsupportedSelectionWithoutProgress);
        // The native owner supplies the exact remaining selection. Surface
        // it without widening or automatically advancing semantic selectors.
        rejectAtRetainedReadLimit(evidence, reject, "no automatic continuation for this selector mix",
          retainedReadArguments(initial, stop.remaining_selectors, initial_max_bytes));
      }

      return withinLimit(await globalThis.recover_output(initial, { max_calls, max_bytes }));
    },
  });
}
