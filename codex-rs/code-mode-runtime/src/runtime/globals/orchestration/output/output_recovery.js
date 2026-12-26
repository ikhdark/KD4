// Page identity, authority and cursor coverage are separate facts. The
// requesting workflow still validates the exact selector and progress.
function sameSnapshotPage(page, id, hash, size) {
  return page?.artifact_id === id && page.canonical_sha256 === hash && page.canonical_bytes === size;
}

function retainedPageAuthority(page, owner, authenticity) {
  return page.source_thread_id === owner && page.historical_authenticity === authenticity &&
    page.retained_artifact_complete === true && !page.unavailable_ranges?.length;
}

// Cancelled or still-writing owners can be resumable, but never automatically.
function resumableBudgetStop(stop) {
  return stop?.resumable === true &&
    (stop.reason === ContinuationStopReason.Budget || stop.reason === ContinuationStopReason.PageLimit);
}

// Half-open canonical byte unions. Merge overlaps and adjacency only;
// the caller validates the owner bounds before admitting any range.
function byteScopeUnion(ranges) {
  const result = [];
  for (const {start, end} of [...ranges].sort((a, b) => a.start - b.start || a.end - b.end)) {
    const prior = result.at(-1);
    if (prior && start <= prior.end) prior.end = Math.max(prior.end, end);
    else result.push({kind: "bytes", start, end});
  }
  return result;
}

function retainedReadArguments({artifact_id, source_thread_id}, selectors, max_bytes, cell_recovery) {
  return { artifact_id, ...(source_thread_id === undefined ? {} : { source_thread_id }),
    selectors, max_bytes, ...(cell_recovery && { cell_recovery: true }) };
}

const withheldRetainedRead = locator => `; call not sent. Use tools.read_tool_output(${locator}.recovery.arguments) for this exact pending step. Keep earlier pages and verify the returned identity and coverage`;
function rejectAtRetainedReadLimit(evidence, reject, message, arguments_, locator = "error.evidence") {
  evidence.recovery = { tool: "read_tool_output", arguments: arguments_ };
  reject(message + withheldRetainedRead(locator));
}

const failedRetainedRead = locator => `; see ${locator}.cause for the failure and ${locator}.attempted.arguments for the exact artifact and selectors. Keep earlier pages; do not repeat the call unless the cause permits it`;
function rejectRetainedReadFailure(evidence, reject, message, arguments_, cause, locator = "error.evidence") {
  evidence.cause = cause;
  evidence.attempted = { tool: "read_tool_output", arguments: arguments_ };
  reject(message + failedRetainedRead(locator));
}

// A directory, its byte selections and their native cursors share one owner,
// call count and serialized receipt budget. Never restart at a sibling.
function snapshotRecovery({bytes, capability, nativeStringify}, evidence, reject,
  max_calls = 64, max_bytes = 8 * 1024 * 1024) {
  const { initial, pages } = evidence;
  const id = initial?.artifact_id, hash = initial?.canonical_sha256;
  const size = initial?.canonical_bytes, owner = initial?.source_thread_id;
  if (typeof id !== "string" || !id || typeof hash !== "string" ||
      !/^[a-f0-9]{64}$/.test(hash) || !Number.isSafeInteger(size) || size < 0 ||
      (owner !== undefined && (typeof owner !== "string" || !owner)))
    reject("an original authenticated snapshot recovery receipt is required");
  const inside = (range, scope) => scope.some(r => range.start >= r.start && range.end <= r.end);
  // Native owners echo an oversized end but clamp the resolved selection
  // to EOF. Actual payload ranges and pending cursors must already fit.
  const range = (r, echo = false) => {
    if (!r || !Number.isSafeInteger(r.start) || !Number.isSafeInteger(r.end) ||
        r.start < 0 || r.start > size || r.end < r.start || (!echo && r.end > size))
      reject("a bounded byte selection is required");
    return { start: r.start, end: Math.min(r.end, size) };
  };
  let retained = 0;
  const accept = packet => {
    if (!sameSnapshotPage(packet, id, hash, size) || !retainedPageAuthority(packet, owner, Authenticity.Authenticated) ||
        !Array.isArray(packet.results) || !packet.results.length)
      reject("snapshot identity, authority or retention is incomplete");
    retained += bytes(nativeStringify(packet));
    if (retained > max_bytes) reject("aggregate byte limit reached");
  };
  const consume = (packet, scope) => {
    accept(packet);
    const delivered = [], requested = [];
    for (const part of packet.results) {
      if (part.selector?.kind !== "bytes") reject("only native byte-selection receipts are supported");
      const selected = range(part.selector, true);
      if (scope && !inside(selected, scope)) reject("selector outside the pending ranges");
      if (selected.start !== selected.end) requested.push(selected);
      // Native oversized/omitted owners carry no source; their successful
      // fragments and exact remaining selectors are checked separately.
      if (selectorOmitted(part.status) &&
          part.complete === false && part.text === undefined && part.data_base64 === undefined) continue;
      const r = range(part.canonical_range);
      const hasText = typeof part.text === "string";
      if (hasText === (typeof part.data_base64 === "string"))
        reject("expected exactly one native byte representation");
      let length;
      try {
        length = hasText ? bytes(part.text) :
          Uint8Array.fromBase64(part.data_base64, { lastChunkHandling: "strict" }).length;
      } catch { reject("invalid encoded source bytes"); }
      if (!selectorComplete(part) ||
          length !== r.end - r.start || part.exact_bytes !== length || !inside(r, [selected]))
        reject("incomplete or out-of-scope source bytes");
      if (length) delivered.push(r);
    }
    return { delivered: byteScopeUnion(delivered), requested: byteScopeUnion(requested) };
  };
  const remaining = (packet) => {
    const stop = packet.continuation_stop;
    if (!stop && packet.delivered_selection_complete === true) return [];
    if (packet.delivered_selection_complete !== false || !resumableBudgetStop(stop) ||
        !Array.isArray(stop.remaining_selectors) || !stop.remaining_selectors.length ||
        stop.remaining_selectors.length > 64) {
      const locator = packet === initial ? "error.evidence.initial" : "error.evidence.pages.at(-1)";
      reject(stop ? `automatic byte recovery stopped; use ${locator}.continuation_stop.reason, resumable, message and remaining_selectors. Do not follow a nonresumable cursor` :
        `automatic byte recovery stopped; ${locator} has no continuation_stop authorizing the incomplete selection. Keep delivered pages and report any uncovered ranges`);
    }
    return byteScopeUnion(stop.remaining_selectors.map(selector => {
      if (selector.kind !== "bytes" || selector.start === selector.end)
        reject("only nonempty exact remaining byte selectors are supported");
      return range(selector);
    }));
  };
  const subtract = (scope, delivered) => scope.flatMap(r => {
    const pending = [];
    let offset = r.start;
    for (const part of delivered) {
      if (part.end <= r.start || part.start >= r.end) continue;
      if (part.start > offset) pending.push({ kind: "bytes", start: offset, end: part.start });
      offset = part.end;
    }
    if (offset < r.end) pending.push({ kind: "bytes", start: offset, end: r.end });
    return pending;
  });

  const packetLimit = 1024 * 1024;
  let recover;
  async function next(selectors, limit, cell_recovery) {
    // Reserve a maximum native packet, including metadata and escaped text.
    const request = retainedReadArguments(initial, selectors, limit, cell_recovery);
    if (pages.length >= max_calls || max_bytes - retained < packetLimit)
      rejectAtRetainedReadLimit(evidence, reject, "recovery call or aggregate byte limit reached", request);
    let page;
    try {
      recover ??= capability("read_tool_output");
      page = await recover(request);
    } catch (cause) {
      rejectRetainedReadFailure(evidence, reject, "native recovery failed", request, cause);
    }
    evidence.pages.push(page); // Keep successful siblings even on the failure path.
    return page;
  }

  async function drain(packet, scope, cell_recovery) {
    const first = consume(packet, scope);
    let work = remaining(packet);
    // Independent native owners can overlap. A cell additionally binds the
    // first response to the exact requested gaps, not just its echoed rows.
    if (nativeStringify(work) !== nativeStringify(subtract(scope ?? first.requested, first.delivered)))
      reject("remaining ranges disagree with the original byte selection");
    while (work.length) {
      const page = await next(work, packetLimit, cell_recovery);
      const { delivered } = consume(page, work), pending = remaining(page);
      if (!delivered.length || nativeStringify(pending) !== nativeStringify(subtract(work, delivered)))
        reject("continuation did not advance exactly within its original selection");
      work = pending;
    }
  }
  return { accept, next, drain };
}

function installOutputRecovery(common) {
  const {fail, integer, capped} = common;
  Object.defineProperty(globalThis, "recover_output", {
    value: async function recover_output(initial, { max_calls = 64, max_bytes = 8 * 1024 * 1024 } = {}) {
      integer(max_calls, 1, 64, "max_calls");
      max_bytes = capped(max_bytes, 8 * 1024 * 1024);
      integer(max_bytes, 1, 8 * 1024 * 1024, "max_bytes");
      const evidence = { initial, pages: [], selection_complete: false };
      const reject = (message) => fail(`recover_output: ${message}`, evidence);
      await snapshotRecovery(common, evidence, reject, max_calls, max_bytes).drain(initial);
      evidence.selection_complete = true;
      return evidence;
    },
  });
}
