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

function installOutputRecovery({fail, integer, capped, bytes, capability, nativeStringify}) {
  Object.defineProperty(globalThis, "recover_output", {
    value: async function recover_output(initial, { max_calls = 64, max_bytes = 8 * 1024 * 1024 } = {}) {
      integer(max_calls, 1, 64, "max_calls");
      max_bytes = capped(max_bytes, 8 * 1024 * 1024);
      integer(max_bytes, 1, 8 * 1024 * 1024, "max_bytes");
      const evidence = { initial, pages: [], selection_complete: false };
      const reject = (message) => fail(`recover_output: ${message}`, evidence);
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
      const consume = (packet, scope) => {
        if (!sameSnapshotPage(packet, id, hash, size) || !retainedPageAuthority(packet, owner, Authenticity.Authenticated) ||
            !Array.isArray(packet.results) || !packet.results.length)
          reject("snapshot identity, authority or retention is incomplete");
        retained += bytes(nativeStringify(packet));
        if (retained > max_bytes) reject("aggregate byte limit reached");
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
        if (!resumableBudgetStop(stop) ||
            !Array.isArray(stop.remaining_selectors) || !stop.remaining_selectors.length ||
            stop.remaining_selectors.length > 64)
          reject("recovery needs a decision");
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
      const first = consume(initial);
      let work = remaining(initial);
      // Independent native owners can overlap. Compare unions only after
      // subtracting delivered bytes; never dispatch a repeated prefix or a gap.
      if (nativeStringify(work) !== nativeStringify(subtract(first.requested, first.delivered)))
        reject("remaining ranges disagree with the original byte selection");
      let recover;
      for (let call = 0; work.length; ++call) {
        // Reserve one maximum native packet before dispatch. A smaller helper
        // bound never increases native recovery's 1 MiB source/serialized caps.
        const request = { artifact_id: id, ...(owner === undefined ? {} : { source_thread_id: owner }),
          selectors: work, max_bytes: 1024 * 1024 };
        if (call >= max_calls || max_bytes - retained < 1024 * 1024) {
          evidence.recovery = { tool: "read_tool_output", arguments: request };
          reject("recovery call or aggregate byte limit reached");
        }
        let page;
        try {
          recover ??= capability("read_tool_output");
          page = await recover(request);
        } catch (cause) {
          evidence.cause = cause;
          reject("native recovery failed; inspect its owner receipt before resuming");
        }
        evidence.pages.push(page); // Keep successful siblings even on the failure path.
        const { delivered } = consume(page, work), next = remaining(page);
        if (!delivered.length || nativeStringify(next) !== nativeStringify(subtract(work, delivered)))
          reject("continuation did not advance exactly within its original selection");
        work = next;
      }
      evidence.selection_complete = true;
      return evidence;
    },
  });
}
