// Mechanical continuations only. These helpers use normal nested-tool dispatch;
// they do not grant permissions, retry effects, or establish semantic completion.
(() => {
  const fail = (message, evidence) => {
    const error = new Error(message);
    error.evidence = evidence;
    throw error;
  };
  const integer = (n, low, high, name) => {
    if (!Number.isInteger(n) || n < low || n > high)
      throw new TypeError(`invalid ${name}: expected an integer from ${low} through ${high}`);
  };
  // A ceiling above the hard limit can only mean "as much as allowed", so use
  // the limit. Every other value is left for integer() to judge.
  const capped = (n, high) => Number.isSafeInteger(n) && n > high ? high : n;
  const nonAscii = RegExp.prototype.exec.bind(/[^\x00-\x7f]/);
  const charCodeAt = Function.prototype.call.bind(String.prototype.charCodeAt);
  const bytes = (text) => {
    // Most source is ASCII; validate that in native regex code rather than
    // visiting every byte in JavaScript. Non-ASCII retains exact UTF-8 accounting.
    if (nonAscii(text) === null) return text.length;
    // UTF-16 indexing avoids allocating an iterator result / substring for
    // every source character. Lone surrogates still charge three UTF-8 bytes.
    let size = text.length;
    for (let i = 0; i < text.length; ++i) {
      const cp = charCodeAt(text, i);
      if (cp < 0x80) continue;
      if (cp < 0x800) {
        ++size;
        continue;
      }
      size += 2;
      if (cp >= 0xd800 && cp <= 0xdbff && i + 1 < text.length) {
        const next = charCodeAt(text, i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) ++i;
      }
    }
    return size;
  };
  const capability = (name) => {
    // Use the admitted public catalog, just as direct dispatch does.
    const tool = globalThis.resolve_tool(name);
    if (typeof tool !== "function")
      throw new TypeError(`required tool unavailable: ${name}`);
    return tool;
  };
  const processInteraction = () => {
    const manage = capability("manage_process");
    return (arguments_, options) => manage({ operation: "interact", arguments: arguments_ }, options);
  };


  // Snapshot caller-owned receipts and give observers separate progress
  // views. Account for immutable, privately owned packets only once.
  const nativeIsProxy = globalThis.__codex_is_proxy;
  const ownNames = Object.getOwnPropertyNames;
  const ownDescriptor = Object.getOwnPropertyDescriptor;
  const getPrototype = Object.getPrototypeOf;
  const nativeIsArray = Array.isArray;
  const nativeString = String;
  const createObject = Object.create;
  const NativeMap = Map;
  const NativeSet = Set;
  const setHas = Function.prototype.call.bind(Set.prototype.has);
  const setAdd = Function.prototype.call.bind(Set.prototype.add);
  const setDelete = Function.prototype.call.bind(Set.prototype.delete);
  const arrayPush = Function.prototype.call.bind(Array.prototype.push);
  const arrayMap = Function.prototype.call.bind(Array.prototype.map);
  const arrayEvery = Function.prototype.call.bind(Array.prototype.every);
  const objectPrototype = Object.prototype;
  const defineProperty = Object.defineProperty;
  const arrayPrototype = Array.prototype;
  const nativeJSON = JSON;
  const nativeStringify = JSON.stringify;
  const bigintPrototype = BigInt.prototype;
  const bigintToString = ownDescriptor(bigintPrototype, "toString").value;
  const withoutToJSON = (value) => {
    for (let depth = 0; value !== null && depth < 128; ++depth) {
      if (nativeIsProxy(value) || ownDescriptor(value, "toJSON") !== undefined)
        return false;
      value = getPrototype(value);
    }
    return value === null;
  };
  const stableCommandJSON = () =>
    ownDescriptor(globalThis, "JSON")?.value === nativeJSON &&
    ownDescriptor(nativeJSON, "stringify")?.value === nativeStringify &&
    ownDescriptor(bigintPrototype, "toString")?.value === bigintToString &&
    withoutToJSON(bigintPrototype) && withoutToJSON(objectPrototype) &&
    withoutToJSON(arrayPrototype);
  function copyCommandPacket(packet) {
    const seen = new NativeMap(), active = new NativeSet();
    let remainingProperties = 65_536;
    function visit(value, depth = 0) {
      if (value === null || typeof value !== "object") {
        if (typeof value === "function" || typeof value === "symbol")
          throw new TypeError("command receipt must contain plain data");
        return value;
      }
      if (nativeIsProxy(value) || depth >= 128 || setHas(active, value))
        throw new TypeError("command receipt must contain acyclic plain data");
      if (seen.has(value)) return seen.get(value);
      if (seen.size >= 4096 || !withoutToJSON(value))
        throw new TypeError("command receipt exceeds plain-data limits");
      const prototype = getPrototype(value), array = nativeIsArray(value);
      if (prototype !== null && prototype !== (array ? arrayPrototype : objectPrototype))
        throw new TypeError("command receipt has a custom prototype");
      const copy = array ? [] : createObject(prototype);
      seen.set(value, copy);
      setAdd(active, value);
      const names = ownNames(value);
      remainingProperties -= names.length;
      if (remainingProperties < 0) throw new TypeError("command receipt exceeds plain-data limits");
      if (array) {
        const length = ownDescriptor(value, "length").value;
        if (length >= names.length) throw new TypeError("command receipt array must be dense");
        for (let i = 0; i < length; ++i)
          if (!ownDescriptor(value, nativeString(i)))
            throw new TypeError("command receipt array must be dense");
      }
      for (const name of names) {
        const field = ownDescriptor(value, name);
        if (!field || !("value" in field))
          throw new TypeError("command receipt must contain data properties");
        defineProperty(copy, name, { ...field, value: visit(field.value, depth + 1) });
      }
      setDelete(active, value);
      return copy;
    }
    const copy = visit(packet);
    // A printed copy should read like the receipt it was taken from. This
    // carries display only; a copy never gains extraction provenance.
    registerCommandEvidence.copyDisplay(copy, packet);
    return copy;
  }

  // The same path goes to native read and into the patch's unquoted, trimmed
  // header. Reject ambiguous and non-local spellings, but leave resolution
  // and access checks to the native tools.
  function isGuardedLinePath(path) {
    if (typeof path !== "string" || !path || path !== path.trim() ||
        /[\p{Cc}\p{Cs}\p{Zl}\p{Zp}<>"|?*]/u.test(path))
      return false;
    const local = /^[a-z]:[/\\]/i.test(path) ? path.slice(3) :
      path.startsWith("/") ? path.slice(1) : path;
    if (/^[/\\]|:/.test(local)) return false;
    const parts = local.split(/[/\\]/);
    const leaf = parts.at(-1);
    if (!leaf || leaf === "." || leaf === "..") return false;
    const device = /^(?:con|prn|aux|nul|conin\$|conout\$|com[1-9¹²³]|lpt[1-9¹²³]) *(?:\.|$)/i;
    return parts.every(part => part === "." || part === ".." ||
      (!/[. ]$/.test(part) && !device.test(part)));
  }

  // Exact single-file line replacement: one complete native read as the source
  // guard, one hash-guarded patch, one readback. No retry and no fallback edit form.
  Object.defineProperty(globalThis, "guarded_line", {
    value: async function guarded_line(path, before, after, { expected_source_sha256 } = {}) {
      if (![before, after].every(s => typeof s === "string" && s && !/[\r\n\0]/.test(s)) ||
          before === after || !isGuardedLinePath(path))
        throw new Error("expected one local file path and distinct exact lines");
      if (expected_source_sha256 !== undefined && (typeof expected_source_sha256 !== "string" ||
          !/^[0-9a-f]{64}$/.test(expected_source_sha256))) throw new TypeError("expected a full source SHA-256");
      const get = async () => {
        // Preview delivery is not a failed read. Finish the same bounded
        // snapshot in this cell before checking uniqueness or exact readback.
        const [row] = await globalThis.read_files([path], { full: true });
        const content = globalThis.full_read_text(row);
        const source = row.value.initial;
        if (!/^[0-9a-f]{64}$/.test(source.source_sha256))
          fail("complete native source required", row);
        return [source, content];
      };
      const [source, old] = await get();
      const hash = source.source_sha256;
      if (expected_source_sha256 !== undefined && expected_source_sha256 !== hash)
        fail("source differs from expected identity; no edit attempted", { path: source.path, source_sha256: hash });
      const lines = old.split(/(\r\n|\n)/);
      const indices = value => lines.flatMap((line, i) => i % 2 === 0 && line === value ? [i] : []);
      const hit = indices(before), present = indices(after);
      if (hit.length > 1 || (hit.length && present.length) || present.length > 1)
        return { status: "AMBIGUOUS" };
      if (!hit.length && present.length === 1)
        return { status: "UNCHANGED", content: old, path: source.path, environment_id: source.environment_id,
          source_sha256: hash };
      if (hit.length !== 1) throw new Error("old line missing");
      lines[hit[0]] = after;
      const n = (hit[0] / 2) + 1;
      const patch = "*** Begin Patch\n*** Update File: " + path + "\n@@ codex-range " + n + ":" + n +
        " sha256:" + hash + "\n+" + after + "\n*** End Patch";
      const p = await capability("apply_patch")(patch);
      if (p.success !== true || p.outcome !== "committed")
        fail("edit refused; do not retry", p);
      let readback;
      try { readback = await get(); }
      catch (cause) {
        fail("edit committed; readback unavailable; do not retry", { patch: p, cause: cause.evidence ?? cause.message });
      }
      const [result, content] = readback;
      if (content !== lines.join("") || result.path !== source.path || result.environment_id !== source.environment_id)
        fail("edit committed; exact readback differs; do not retry", { patch: p, readback: result });
      return { status: "VERIFIED", content, path: result.path, environment_id: result.environment_id,
        before_sha256: hash, source_sha256: result.source_sha256 };
    },
  });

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
      const normalized = (ranges) => {
        const result = [];
        for (const r of [...ranges].sort((a, b) => a.start - b.start)) {
          const prior = result.at(-1);
          if (prior && r.start < prior.end) reject("overlapping byte selections");
          if (prior && r.start === prior.end) prior.end = r.end;
          else result.push({ start: r.start, end: r.end });
        }
        return result;
      };
      const range = (r) => {
        if (!r || !Number.isSafeInteger(r.start) || !Number.isSafeInteger(r.end) ||
            r.start < 0 || r.end <= r.start || r.end > size)
          reject("a nonempty bounded byte selection is required");
        return { start: r.start, end: r.end };
      };
      let retained = 0;
      const consume = (packet, scope) => {
        if (packet?.artifact_id !== id || packet.canonical_sha256 !== hash ||
            packet.canonical_bytes !== size || packet.source_thread_id !== owner ||
            packet.historical_authenticity !== "authenticated" ||
            packet.retained_artifact_complete !== true || packet.unavailable_ranges?.length ||
            !Array.isArray(packet.results) || !packet.results.length)
          reject("snapshot identity, authority or retention is incomplete");
        retained += bytes(nativeStringify(packet));
        if (retained > max_bytes) reject("aggregate byte limit reached");
        const delivered = [];
        for (const part of packet.results) {
          if (part.selector?.kind !== "bytes") reject("only native byte-selection receipts are supported");
          const selected = range(part.selector);
          // Native oversized/omitted owners carry no source; their successful
          // fragments and exact remaining selectors are checked separately.
          if (["selector_too_large", "aggregate_omitted"].includes(part.status) &&
              part.complete === false && part.text === undefined) continue;
          const r = range(part.canonical_range);
          if (part.status !== "ok" || part.complete !== true || typeof part.text !== "string" ||
              bytes(part.text) !== r.end - r.start || !inside(r, [selected]) ||
              (scope && !inside(r, scope)))
            reject("incomplete or out-of-scope source bytes");
          delivered.push(r);
        }
        return normalized(delivered);
      };
      const remaining = (packet) => {
        const stop = packet.continuation_stop;
        if (!stop && packet.delivered_selection_complete === true) return [];
        // Cancelled and still-writing receipts can be resumable too. They
        // require their owner/user decision, never an automatic retry here.
        if (stop?.resumable !== true || !["budget", "page_limit"].includes(stop.reason) ||
            !Array.isArray(stop.remaining_selectors) || !stop.remaining_selectors.length ||
            stop.remaining_selectors.length > 64)
          reject("recovery needs a decision");
        return stop.remaining_selectors.map(selector => {
          if (selector.kind !== "bytes") reject("only exact remaining byte selectors are supported");
          return { kind: "bytes", ...range(selector) };
        });
      };
      const subtract = (scope, delivered) => scope.flatMap(r => {
        const pending = [];
        let offset = r.start;
        for (const part of delivered) {
          if (part.end <= r.start || part.start >= r.end) continue;
          if (part.start > offset) pending.push({ start: offset, end: part.start });
          offset = part.end;
        }
        if (offset < r.end) pending.push({ start: offset, end: r.end });
        return pending;
      });
      const first = consume(initial);
      let work = remaining(initial), scope = normalized(work);
      normalized([...first, ...scope]); // Previously acquired bytes cannot be requested again.
      let recover;
      for (let call = 0; work.length; ++call) {
        // Reserve one maximum native packet before dispatch. A smaller helper
        // bound never increases native recovery's 1 MiB source/serialized caps.
        if (call >= max_calls || max_bytes - retained < 1024 * 1024) {
          evidence.recovery = { tool: "read_tool_output", arguments: {
            artifact_id: id, ...(owner === undefined ? {} : { source_thread_id: owner }),
            selectors: work, max_bytes: 1024 * 1024,
          } };
          reject("recovery call or aggregate byte limit reached");
        }
        let page;
        try {
          recover ??= capability("read_tool_output");
          page = await recover({ artifact_id: id,
            ...(owner === undefined ? {} : { source_thread_id: owner }),
            selectors: work, max_bytes: 1024 * 1024 });
        } catch (cause) {
          evidence.cause = cause;
          reject("native recovery failed; inspect its owner receipt before resuming");
        }
        evidence.pages.push(page); // Keep successful siblings even on the failure path.
        const delivered = consume(page, scope), next = remaining(page);
        const rest = normalized(next), expected = subtract(scope, delivered);
        if (!delivered.length || nativeStringify(rest) !== nativeStringify(expected))
          reject("continuation did not advance exactly within its original selection");
        work = next;
        scope = rest;
      }
      evidence.selection_complete = true;
      return evidence;
    },
  });

  const isLineWindow = (kind, start, end) => kind === "lines" &&
    Number.isSafeInteger(start) && Number.isSafeInteger(end) && start > 0 && end >= start;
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

  // Byte ranges name their exact retained scope even when an earlier window
  // exhausts the page. Complete the already-selected gaps without asking the
  // model to interpret aggregate omission, re-read a prefix, or fill holes.
  function commandByteScopes(selectors) {
    if (selectors.length > 64 || !arrayEvery(selectors, s => s?.kind === "bytes" &&
        Number.isSafeInteger(s.start) && Number.isSafeInteger(s.end) &&
        s.start >= 0 && s.start < s.end)) return null;
    const scopes = [];
    for (const { start, end } of arrayMap(selectors, ({ start, end }) => ({ start, end }))
        .sort((a, b) => a.start - b.start || a.end - b.end)) {
      const last = scopes.at(-1);
      if (last && start <= last.end) last.end = Math.max(last.end, end);
      else arrayPush(scopes, { kind: "bytes", start, end });
    }
    return scopes.length > 1 ? scopes : null;
  }

  async function recoverCommandByteWindows(evidence, scopes, read, reject,
    maxCalls = 64, maxBytes = 8 * 1024 * 1024) {
    const { initial, pages } = evidence;
    const { artifact_id, source_thread_id, canonical_sha256, canonical_bytes } = initial;
    const matches = (selector, { start, end }) =>
      selector?.kind === "bytes" && selector.start === start && selector.end === end;
    let retained = 0;
    function consume(packet, expected, partial) {
      if (packet?.artifact_id !== artifact_id || packet.source_thread_id !== source_thread_id ||
          packet.canonical_sha256 !== canonical_sha256 || packet.canonical_bytes !== canonical_bytes ||
          packet.historical_authenticity !== "unverified" || packet.retained_artifact_complete !== true ||
          packet.unavailable_ranges?.length || packet.continuation_stop ||
          packet.delivered_selection_complete !== !partial || packet.results?.length !== expected.length)
        reject("command-log byte windows changed identity or coverage");
      retained += bytes(nativeStringify(packet));
      if (retained > maxBytes) reject("command-log byte windows exceed the recovery limits");
      const pending = [];
      for (let index = 0; index < expected.length; ++index) {
        const window = expected[index], row = packet.results[index];
        if (!matches(row?.selector, window)) reject("command-log byte windows changed scope");
        const { start, end } = window;
        if (partial && row.status === "aggregate_omitted" && row.complete === false &&
            row.canonical_range == null && row.exact_bytes == null &&
            row.text == null && row.data_base64 == null && matches(row.continuation, window)) {
          arrayPush(pending, window);
          continue;
        }
        const range = row.canonical_range;
        const next = range?.end;
        if (row.status !== "ok" || range?.start !== start || !Number.isSafeInteger(next) ||
            next <= start || next > end || row.exact_bytes !== next - start ||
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

    // The native owner clamps byte ends to its retained EOF.
    const bounded = scopes.map(scope => ({ ...scope, end: Math.min(scope.end, canonical_bytes) }));
    if (bounded.some(({ start, end }) => start >= end)) reject("command-log byte window is outside the retained log");
    const pending = consume(initial, bounded, true);
    if (!pending.length) reject("command-log byte windows have no exact remainder");
    const chunkSize = 128 * 1024; // Leave space for UTF-8 escaping and the receipt envelope.
    let remaining = pending.reduce((total, { start, end }) => total + end - start, 0);
    while (pending.length) {
      if (Math.ceil(remaining / chunkSize) > maxCalls - pages.length || remaining > maxBytes - retained)
        reject("command-log byte windows exceed the recovery limits");
      const selectors = [];
      let budget = chunkSize;
      while (pending.length && budget > 0) {
        const window = pending[0], count = Math.min(budget, window.end - window.start);
        const end = window.start + count;
        arrayPush(selectors, { ...window, end });
        if (end === window.end) pending.shift();
        else window.start = end;
        budget -= count;
      }
      const max_bytes = chunkSize - budget;
      let page;
      try {
        page = await read({ artifact_id, source_thread_id, selectors, max_bytes });
      } catch (cause) {
        evidence.cause = cause;
        reject("command-log byte continuation failed; inspect its owner receipt");
      }
      arrayPush(pages, page);
      consume(page, selectors, false);
      remaining -= max_bytes;
    }
    evidence.selection_complete = true;
    return evidence;
  }

  const nextLf = Function.prototype.call.bind(String.prototype.indexOf);
  const sliceText = Function.prototype.call.bind(String.prototype.slice);
  // Index the exact delivered text without normalizing CRLF, Unicode, empty
  // lines or a final line without LF. A clipped or missing line is not a span.
  function exactLineSpan(row, totalLines) {
    const { kind, start, end: requestedEnd } = row?.selector ?? {};
    if (!isLineWindow(kind, start, requestedEnd)) return null;
    const end = totalLines === undefined ? requestedEnd : Math.min(requestedEnd, totalLines);
    const text = row?.text;
    if (!isLineWindow(kind, start, end) || typeof text !== "string") return null;
    const offsets = [0];
    for (let lf = nextLf(text, "\n", 0); lf !== -1; lf = nextLf(text, "\n", lf + 1))
      arrayPush(offsets, lf + 1);
    if (offsets[offsets.length - 1] !== text.length) arrayPush(offsets, text.length);
    return offsets.length - 1 === end - start + 1 ? { start, end, text, offsets } : null;
  }

  Object.defineProperty(globalThis, "bindSourceLines", {
    value: function bindSourceLines(read, index = 0) {
      const row = read?.results?.[index];
      if (read?.complete !== true || row?.complete !== true || row.status !== "ok" ||
          typeof read.path !== "string" || !read.path ||
          typeof read.environment_id !== "string" || !read.environment_id ||
          typeof read.source_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(read.source_sha256))
        return null;
      const span = exactLineSpan(row);
      if (!span) return null;
      const { start, end, text, offsets } = span;
      const source = { path: read.path, environment_id: read.environment_id, sha256: read.source_sha256 };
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
          row?.complete !== true || row.status !== "ok" ||
          row.selector?.start !== start || row.selector?.end !== end || !exactLineSpan(row))
        fail("exact line selection unavailable", read);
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
      if (start < byteEnd) evidence.recovery = { tool: "read_tool_output", arguments: {
        artifact_id: initial.artifact_id,
        ...(initial.source_thread_id === undefined ? {} : { source_thread_id: initial.source_thread_id }),
        selectors: [{ kind: "bytes", start, end: byteEnd }], max_bytes: chunkSize,
      } };
      reject("command-log byte continuation exceeds the recovery limits");
    };

    for (;;) {
      const kind = selector.kind;
      const part = page?.results?.[0], range = part?.canonical_range;
      const hasText = typeof part?.text === "string", hasBase64 = typeof part?.data_base64 === "string";
      if (page?.artifact_id !== initial.artifact_id || page.source_thread_id !== initial.source_thread_id ||
          page.canonical_sha256 !== initial.canonical_sha256 || page.canonical_bytes !== initial.canonical_bytes ||
          page.historical_authenticity !== "unverified" || page.retained_artifact_complete !== true ||
          page.unavailable_ranges?.length || page.continuation_stop || page.results?.length !== 1 ||
          part?.selector?.kind !== kind || part.selector.start !== selector.start || part.selector.end !== selector.end ||
          !isSize(range?.start) || !isSize(range.end) || range.end < range.start ||
          range.end > initial.canonical_bytes || (offset !== undefined && offset !== range.start) ||
          part.exact_bytes !== range.end - range.start)
        reject(`command-log ${kind === "lines" ? "line" : "byte"} continuation changed identity or range`);

      const next = part.continuation;
      const complete = part.status === "ok" && part.complete === true &&
        page.delivered_selection_complete === true && !next;
      // Only the initial direct byte read can be a prefix. Our follow-ups
      // request exact chunks that fit and must deliver the whole chunk.
      const bytePrefix = kind === "bytes" && page === initial && part.status === "ok" &&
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
        reject("command-log line continuation exceeds the recovery limits");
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

        if (part.status === "selector_too_large" && part.text === "" && part.exact_bytes === 0 &&
            next?.kind === "bytes" && next.start === offset &&
            isSize(next.end) && next.end > next.start && next.end <= initial.canonical_bytes) {
          byteEnd = next.end;
        } else {
          if (part.status !== "ok" || part.exact_bytes === 0 ||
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
          reject("command-log line continuation exceeds the recovery limits");
        max_bytes = Math.min(pageBytes ?? budget, budget);
      }
      try {
        page = await read({
          artifact_id: initial.artifact_id, source_thread_id: initial.source_thread_id,
          selectors: [selector], max_bytes,
        });
      } catch (cause) {
        evidence.cause = cause;
        reject(`command-log ${selector.kind === "lines" ? "line" : "byte"} continuation failed; inspect its owner receipt`);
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
    key += ":" + expectedSha + ":" + expectedBytes + ":" + max_bytes;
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

  // Route one explicit native selection before yielding to the caller. Keep
  // raw read_tool_output and the checkpoint-based helper unchanged.
  Object.defineProperty(globalThis, "select_output", {
    value: async function select_output(
      { artifact_id, source_thread_id, selectors, max_bytes: initial_max_bytes },
      { expected_sha256, expected_bytes, max_calls, max_bytes, preserve_line_windows = false } = {},
    ) {
      const isHash = (v) => typeof v === "string" && /^[a-f0-9]{64}$/.test(v);
      const isSize = (v) => Number.isSafeInteger(v) && v >= 0;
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
      const byteScopes = !window && !preserve_line_windows ? commandByteScopes(requested) : null;
      const read = capability("read_tool_output");
      const args = { artifact_id, source_thread_id, selectors: requested, max_bytes: initial_max_bytes };
      const initial = preserve_line_windows
        ? await readLineSelection(read, args, expected_sha256, expected_bytes)
        : await read(args);
      const evidence = { initial, pages: [], selection_complete: false };
      const reject = (message) => fail(`select_output: ${message}`, evidence);
      const withinLimit = (result) => {
        if (max_bytes !== undefined && bytes(nativeStringify(result, (_key, value) =>
          typeof value === "bigint" ? JSON.rawJSON(value.toString()) : value)) > max_bytes) {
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
          !nativeIsArray(initial.results) || !initial.results.length)
        reject("selection evidence or retained capture is incomplete");

      const invalid = initial.results.find(result =>
        result.status === "invalid" && typeof result.message === "string" && result.message);
      if (invalid) reject(`native selector rejected: ${invalid.message.replace(/[\r\n]+/g, " ").slice(0, 300)}`);

      const authenticity = initial.historical_authenticity;
      const stop = initial.continuation_stop;
      if (!stop && initial.delivered_selection_complete === true &&
          (authenticity === "authenticated" || authenticity === "unverified") &&
          arrayEvery(initial.results, (result) => result.status === "ok" && result.complete === true)) {
        // Keep the native authenticity label: a complete command-log selection
        // bound to the requested artifact is not an authenticated snapshot.
        if (preserve_line_windows) {
          if (authenticity !== "authenticated") reject("line windows require an authenticated snapshot");
          evidence.line_windows = restoreLineWindows(requested, initial.results, reject);
        }
        evidence.selection_complete = true;
        return withinLimit(evidence);
      }
      if (preserve_line_windows) reject("line windows need a complete native selection");

      if (!stop && authenticity === "unverified" && initial.delivered_selection_complete === false &&
          initial.results.length === 1) {
        // Only follow native cursors within the window already requested.
        const follow = initial.results[0].continuation;
        if (window?.kind === "lines" && (follow?.kind === "lines" || follow?.kind === "bytes"))
          return withinLimit(await recoverCommandWindow(evidence, window, initial_max_bytes, read, reject, max_calls, max_bytes));
        if (window?.kind === "bytes" && follow?.kind === "bytes") {
          // Native byte selectors clamp an oversized end to the retained EOF.
          const clamped = { ...window, end: Math.min(window.end, initial.canonical_bytes) };
          return withinLimit(await recoverCommandWindow(evidence, clamped, initial_max_bytes, read, reject, max_calls, max_bytes));
        }
      }
      if (!stop && authenticity === "unverified" && initial.delivered_selection_complete === false && byteScopes)
        return withinLimit(await recoverCommandByteWindows(evidence, byteScopes, read, reject, max_calls, max_bytes));
      if (initial.delivered_selection_complete !== false || authenticity !== "authenticated" ||
          stop?.resumable !== true || !["budget", "page_limit"].includes(stop.reason) ||
          !nativeIsArray(stop.remaining_selectors) || !stop.remaining_selectors.length ||
          !arrayEvery(initial.results, (result) => result.selector?.kind === "bytes") ||
          !arrayEvery(stop.remaining_selectors, (selector) => selector.kind === "bytes"))
        reject("selection needs its owner; no automatic continuation was dispatched");

      return withinLimit(await globalThis.recover_output(initial, { max_calls, max_bytes }));
    },
  });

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
          /^(?:context|skill):/.test(pathOrSnapshot))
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
          receipt.results?.length !== 1 || row?.status !== "ok" || row.complete !== true ||
          row.selector?.kind !== "lines" || row.selector.start !== start || row.selector.end !== end)
        reject("complete selection and retained source snapshot required");
      return { artifact_id, sha256, bytes, ...restoreLineWindows(selectors, [row], reject)[0] };
    },
  });

  // Select and filter at the native producer, then follow only its advancing
  // row cursor on the same snapshot. Parser failures remain distinct from no
  // matching rows. The result keeps the underlying receipts for recovery.
  const walkStructured = async (path, selector, { max_pages = 32 } = {}, consume) => {
      if (typeof path !== "string" || !path || selector?.kind !== "structured")
        throw new TypeError("expected a file path and a structured selector");
      integer(max_pages, 1, 64, "max_pages");
      const initial = await capability("read_file")({
        path, selectors: [{ malformed_rows: "report", ...selector }],
      });
      const { artifact_id, canonical_sha256, canonical_bytes } = initial;
      const evidence = { initial, pages: [], rows: [], errors: [], rows_scanned: 0,
        malformed_rows: 0, rows_exhausted: false, diagnosis_complete: false };
      const reject = message => fail("read_structured_rows: " + message, evidence);
      let page = initial;
      let pageCount = 1;
      let start;
      let request;
      for (;;) {
        const part = page.results?.[0];
        const { selector: echoed, value, continuation } = part ?? {};
        if (page.complete !== true || page.results?.length !== 1 || part?.status !== "ok" ||
            part.complete !== true || echoed?.kind !== "structured" ||
            !Number.isSafeInteger(echoed.start_row) || echoed.start_row < 1 ||
            (start !== undefined && start !== echoed.start_row) ||
            value?.coverage_complete !== true || !nativeIsArray(value.rows) ||
            !nativeIsArray(value.errors) || typeof value.rows_exhausted !== "boolean" ||
            !Number.isSafeInteger(value.rows_scanned) || value.rows_scanned < 0 ||
            !Number.isSafeInteger(value.malformed_rows) || value.malformed_rows < value.errors.length ||
            value.rows.length + value.malformed_rows > value.rows_scanned ||
            !Number.isSafeInteger(evidence.rows_scanned + value.rows_scanned))
          reject("incomplete structured page");
        request ??= echoed;
        evidence.rows_scanned += value.rows_scanned;
        evidence.malformed_rows += value.malformed_rows;
        if (consume) {
          try { consume(value.rows); }
          catch (cause) {
            throw Object.assign(new Error(cause.message, { cause }), { evidence: { initial, page } });
          }
        } else {
          for (const row of value.rows) arrayPush(evidence.rows, row);
        }
        for (const error of value.errors) arrayPush(evidence.errors, error);
        if (value.rows_exhausted === true && continuation == null) {
          evidence.rows_exhausted = true;
          evidence.diagnosis_complete = evidence.malformed_rows === 0;
          return evidence;
        }
        start = continuation?.start_row;
        if (value.rows_exhausted !== false || continuation?.kind !== "structured" ||
            !Number.isSafeInteger(start) || start <= echoed.start_row ||
            start !== echoed.start_row + value.rows_scanned ||
            (request.end_row != null && start > request.end_row))
          reject("missing or non-advancing structured continuation");
        if (initial.retained_artifact_complete !== true || typeof artifact_id !== "string" ||
            !artifact_id || typeof canonical_sha256 !== "string" ||
            !/^[a-f0-9]{64}$/.test(canonical_sha256) || !Number.isSafeInteger(canonical_bytes) ||
            canonical_bytes < 0)
          reject("continuation has no authenticated retained snapshot");
        if (pageCount >= max_pages) reject("structured page limit reached");
        try {
          page = await capability("read_tool_output")({
            artifact_id, selectors: [{ ...request, start_row: start }], max_bytes: 1024 * 1024,
          });
        } catch (cause) {
          evidence.cause = cause;
          reject("retained continuation failed");
        }
        ++pageCount;
        if (!consume) arrayPush(evidence.pages, page);
        if (page.artifact_id !== artifact_id || page.canonical_sha256 !== canonical_sha256 ||
            page.canonical_bytes !== canonical_bytes || page.historical_authenticity !== "authenticated" ||
            page.retained_artifact_complete !== true || page.delivered_selection_complete !== true)
          reject("retained page identity or coverage changed");
      }
    };
  Object.defineProperty(globalThis, "read_structured_rows", {
    value: async function read_structured_rows(path, selector, options = {}) {
      return walkStructured(path, selector, options);
    },
  });
  installBatchWorkflows(walkStructured);

  Object.defineProperty(globalThis, "read_files", {
    value: (() => {
      const implementation = async function read_files(
      paths,
      options = {},
      helper,
    ) {
      if (!options || typeof options !== "object" || nativeIsArray(options) ||
          Reflect.ownKeys(options).some(key => ![
            "concurrency", "full", "intent", "revision", "source_hashes", "refresh_hashes", "line_ranges", "selectors_by_path",
            "outline", "symbols",
          ].includes(key)))
        throw new TypeError("read_files expects local read options");
      const { concurrency = 4, full = false, intent, revision, source_hashes, refresh_hashes,
        line_ranges, selectors_by_path, outline = false, symbols } = options;
      // Repeated exact paths share one observation within this batch; paths
      // are not canonicalized across aliases.
      if (
        !Array.isArray(paths) ||
        paths.length > 32 ||
        paths.some((path) => typeof path !== "string" || !path.trim())
      ) {
        throw new TypeError("read_files requires an array of up to 32 nonempty paths");
      }
      integer(concurrency, 1, 16, "concurrency");
      if (intent !== undefined && intent !== "browse" && intent !== "exact")
        throw new TypeError("read_files intent must be browse or exact");
      if (typeof outline !== "boolean")
        throw new TypeError("outline must be boolean");
      if (outline || symbols !== undefined) {
        if (full || line_ranges !== undefined || selectors_by_path !== undefined ||
            (outline && symbols !== undefined))
          throw new TypeError("choose only one of outline, symbols, full, line_ranges or selectors_by_path");
        if (!outline && (!symbols || typeof symbols !== "object" || nativeIsArray(symbols)))
          throw new TypeError("symbols must declare names for every requested path");
      }
      if (typeof full !== "boolean")
        throw new TypeError("full must be boolean");
      const requested = [...paths];
      const unique = [...new Set(requested)];
      const selected = new Map();
      if (outline) {
        for (const path of unique)
          selected.set(path, [{ kind: "section", id: "outline" }]);
      } else if (symbols !== undefined) {
        let count = 0;
        for (const path of unique) {
          const names = ownDescriptor(symbols, path)?.value;
          const n = nativeIsArray(names) && ownDescriptor(names, "length")?.value;
          if (!Number.isSafeInteger(n) || n < 1 || n > 64 - count)
            throw new TypeError(`symbols requires names for every path and at most 64 total: ${path}`);
          const selectors = [];
          for (let i = 0; i < n; ++i) {
            const name = ownDescriptor(names, i)?.value;
            if (typeof name !== "string" || !name.trim())
              throw new TypeError(`symbols requires nonempty symbol names: ${path}`);
            arrayPush(selectors, { kind: "symbol", name });
          }
          count += selectors.length;
          selected.set(path, selectors);
        }
      } else if (selectors_by_path !== undefined) {
        if (full || line_ranges !== undefined)
          throw new TypeError("selectors_by_path cannot combine with full or line_ranges");
        if (!selectors_by_path || typeof selectors_by_path !== "object" || nativeIsArray(selectors_by_path))
          throw new TypeError("selectors_by_path must declare selectors for every requested path");
        let count = 0;
        for (const path of unique) {
          const selectors = ownDescriptor(selectors_by_path, path)?.value;
          if (!nativeIsArray(selectors) || !selectors.length || selectors.length > 64 - count)
            throw new TypeError(`selectors_by_path requires selectors for every path and at most 64 total: ${path}`);
          count += selectors.length;
          selected.set(path, selectors);
        }
      }
      if (line_ranges !== undefined) {
        if (full)
          throw new TypeError("line_ranges cannot combine with full");
        if (!line_ranges || typeof line_ranges !== "object" || nativeIsArray(line_ranges))
          throw new TypeError("line_ranges must declare ranges for every requested path");
        let count = 0;
        for (const path of unique) {
          const ranges = ownDescriptor(line_ranges, path)?.value;
          if (!nativeIsArray(ranges) || !ranges.length || ranges.length > 64 - count)
            throw new TypeError(`line_ranges requires ranges for every path and at most 64 total: ${path}`);
          const selectors = [];
          for (const range of ranges) {
            const start = range?.[0], end = range?.[1];
            if (!nativeIsArray(range) || range.length !== 2 || !isLineWindow("lines", start, end))
              throw new TypeError(`line_ranges requires [start, end] inclusive line pairs: ${path}`);
            arrayPush(selectors, { kind: "lines", start, end });
          }
          count += selectors.length;
          selected.set(path, selectors);
        }
      }
      // Accept only an immutable declared commit, never resolve a mutable ref
      // independently for each file. Native reads retain their normal gates.
      if (revision !== undefined &&
          (typeof revision !== "string" || !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i.test(revision)))
        throw new TypeError("revision must be a full immutable Git commit OID");
      const expected = new Map();
      if (source_hashes !== undefined) {
        if (!source_hashes || typeof source_hashes !== "object" || Array.isArray(source_hashes))
          throw new TypeError("source_hashes must declare a SHA-256 for every requested path");
        for (const path of unique) {
          const hash = ownDescriptor(source_hashes, path)?.value;
          // Prints give the 12-character form, which the patch grammar accepts too.
          if (typeof hash !== "string" || !/^[0-9a-f]{12,64}$/i.test(hash))
            throw new TypeError(`missing or invalid source_hashes identity: ${path}`);
          expected.set(path, hash.toLowerCase());
        }
      }
      const refresh = new Map();
      if (refresh_hashes !== undefined) {
        if (revision !== undefined || source_hashes !== undefined)
          throw new TypeError("refresh_hashes cannot combine with revision or source_hashes");
        if (!refresh_hashes || typeof refresh_hashes !== "object" || Array.isArray(refresh_hashes))
          throw new TypeError("refresh_hashes must map requested paths to prior source hashes");
        for (const path of unique) {
          const prior = ownDescriptor(refresh_hashes, path);
          if (!prior) continue;
          const hash = prior.value;
          if (typeof hash !== "string" || !/^[0-9a-f]{64}$/i.test(hash))
            throw new TypeError(`invalid refresh_hashes identity: ${path}; use the full prior SHA-256`);
          refresh.set(path, hash.toLowerCase());
        }
      }
      // A filtered or partitioned batch can be empty. Validate options as
      // usual, but no native capability or dispatch is needed for zero paths.
      if (unique.length === 0) return [];
      const read = capability("read_file");
      // Bound aggregate full-recovery data to 8 MiB, in addition to the normal
      // per-call payload cap. Oversize results retain their initial receipt.
      const fullReadBudget = 8 * 1024 * 1024;
      let remainingBytes = fullReadBudget;
      // Reserve a worst-case script first page before dispatch. When native
      // custody reports a smaller source, return its unused content credit
      // before admitting the next call. Wide batches of small files need not
      // use a token preview and create an artifact just to get the suffix.
      const scriptPageBytes = 1024 * 1024;
      let firstPageCredits = fullReadBudget;
      let firstPagesPending = 0;
      let pageSettled;
      let wakePageWaiters;
      const reserveScriptPage = async () => {
        while (firstPageCredits < scriptPageBytes) {
          // Outstanding reservations can refund unused bytes. Only fall
          // back to preview once that temporary pressure has cleared.
          if (firstPagesPending === 0) return false;
          pageSettled ??= new Promise(resolve => { wakePageWaiters = resolve; });
          await pageSettled;
        }
        firstPageCredits -= scriptPageBytes;
        ++firstPagesPending;
        return true;
      };
      // A file awaiting several recovery pages must not occupy a worker for
      // its entire lifetime. FIFO admission bounds individual nested calls,
      // allowing queued initial reads to overlap the first file's recovery.
      let activeCalls = 0;
      const queue = [];
      const schedule = (action, branch) =>
        new Promise((resolve, reject) => {
          const start = async () => {
            ++activeCalls;
            try {
              // Tag only the synchronous native dispatch. Never leave the
              // caller or a queued sibling in another branch's context.
              const previous = observeHelper?.("helper_enter", helper, branch);
              let pending;
              try { pending = action(); }
              finally { observeHelper?.("helper_leave", helper, previous); }
              resolve(await pending);
            } catch (error) {
              reject(error);
            } finally {
              --activeCalls;
              queue.shift()?.();
            }
          };
          if (activeCalls < concurrency) void start();
          else queue.push(start);
        });
      const settled = await Promise.allSettled(
        unique.map(async (path, branch) => {
          const prior = refresh.get(path);
          const selectors = selected.get(path);
          // Wait outside the native scheduler so a waiting branch never
          // occupies a call slot needed by the reads that can unblock it.
          const scriptPage = full && readFileFullSnapshot && await reserveScriptPage();
          let initial;
          try {
            initial = await schedule(() => read({
              path, revision, ...(scriptPage ? { full_snapshot: true } : {}),
              ...(expected.size || refresh_hashes !== undefined ? { intent: "exact" } :
                intent === undefined ? {} : { intent }),
              ...(selectors ? { selectors } : {}),
              ...(prior === undefined ? {} : { if_source_hash: prior }),
            }), branch);
          } finally {
            if (scriptPage) {
              const size = initial?.canonical_bytes;
              if (Number.isSafeInteger(size) && size >= 0 && size < scriptPageBytes)
                firstPageCredits += scriptPageBytes - size;
              --firstPagesPending;
              const wake = wakePageWaiters;
              pageSettled = wakePageWaiters = undefined;
              wake?.();
            }
          }
          if (!initial || initial.tool_failure) {
            const reason = initial?.tool_failure?.message;
            fail(typeof reason === "string" && reason
              ? `native file read failed: ${reason.replace(/[\r\n]+/g, " ").slice(0, 300)}`
              : "native file read returned no usable receipt", { initial });
          }
          if (initial.read_mode === "not_found")
            return {initial, missing:true, file_complete:false};
          const evidence = {
            initial,
            pages: [],
            file_complete: initial.file_complete === true,
            consistency: {
              kind: revision !== undefined ? "git_commit" : expected.size ? "declared_identities" : "independent",
              status: "unknown",
              atomic_live_workspace: false,
              ...(revision === undefined && !expected.size ? {} : {
                reason: "Independent file observations do not establish an atomic live-workspace snapshot.",
              }),
            },
          };
          // Nothing was declared, so this says only that nothing was checked. Scripts
          // can still read it; every printed row would otherwise repeat it.
          if (revision === undefined && !expected.size)
            Object.defineProperty(evidence, "consistency", {enumerable: false});
          const totalLines = Number.isSafeInteger(initial.total_lines) && initial.total_lines >= 0
            ? initial.total_lines : undefined;
          if (totalLines !== undefined) evidence.total_lines = totalLines;
          if (prior !== undefined && initial.unchanged === true) {
            // This is a freshness observation, not newly acquired content.
            // Only the caller can establish prior coverage for the same scope.
            if (initial.source_sha256 !== prior || initial.file_complete !== false ||
                initial.retained_bytes !== 0 || initial.artifact_id ||
                !Array.isArray(initial.results) || initial.results.length !== 0)
              fail("invalid unchanged read receipt", evidence);
            if (line_ranges !== undefined && (totalLines === undefined ||
                selectors.some(({ start }) => start > totalLines)))
              fail("incomplete file selection: no native coverage for a requested line window", evidence);
            evidence.unchanged = true;
            return evidence;
          }
          if (revision !== undefined) {
            evidence.consistency.revision = revision.toLowerCase();
            if (initial.git_source?.commit_oid !== revision.toLowerCase() ||
                initial.git_source?.path !== path ||
                typeof initial.git_source?.repository_root !== "string" ||
                typeof initial.git_source?.blob_oid !== "string" ||
                typeof initial.environment_id !== "string")
              fail("read did not establish the declared immutable Git snapshot", evidence);
            evidence.consistency.status = "verified";
            evidence.consistency.reason = "Read from the declared immutable commit, not the live workspace.";
          }
          if (expected.has(path)) {
            evidence.consistency.source_sha256 = expected.get(path);
            if (typeof initial.source_sha256 !== "string")
              fail("read has no source identity to verify", evidence);
            if (!initial.source_sha256.toLowerCase().startsWith(expected.get(path))) {
              evidence.consistency.status = "inconsistent";
              fail("file differs from its declared source identity", evidence);
            }
            evidence.consistency.status = "verified";
            if (revision === undefined)
              evidence.consistency.reason = "Per-file source identities match; sequential or concurrent opens are not atomic.";
          }
          // For the native default full snapshot there are no user
          // selectors to check. Its complete delivery receipt already proves
          // all rows were admitted; a caller using only metadata need not
          // materialize the selected text just to repeat that check here.
          const defaultFullyDelivered =
            full && selectors === undefined && evidence.file_complete &&
            initial.delivered_selection_complete === true;
          if (
            initial.complete !== true ||
            (!defaultFullyDelivered &&
              (!Array.isArray(initial.results) ||
                initial.results.some(r => r.status !== "ok" || r.complete !== true)))
          ) {
            fail("incomplete file read", evidence);
          }
          if (line_ranges !== undefined) {
            const reject = message => fail("incomplete file selection: " + message, evidence);
            if (typeof initial.source_sha256 !== "string" || !/^[a-f0-9]{64}$/i.test(initial.source_sha256))
              reject("missing source identity");
            // Match the native EOF contract but never label an overhanging
            // window as complete at the originally requested coordinates.
            evidence.line_windows = restoreLineWindows(selectors, initial.results, reject, totalLines);
            evidence.selection_complete = evidence.line_windows.every(window => window.requested_end === undefined);
            return evidence;
          }
          if (!full) return evidence;
          const size = initial.canonical_bytes;
          if (
            !Number.isSafeInteger(size) ||
            size > remainingBytes ||
            size < 0
          ) {
            fail("full read exceeds its bounded snapshot scope", evidence);
          }
          // Reserve the whole snapshot synchronously before any recovery await.
          // Duplicate paths share this reservation; uneven files share the budget.
          remainingBytes -= size;
          if (evidence.file_complete) return evidence;
          // Recovery addresses the retained UTF-8 snapshot, not the original
          // file bytes (which differ for decoded UTF-16 sources).
          const hash = initial.canonical_sha256 ?? initial.source_sha256;
          if (
            typeof hash !== "string" ||
            !hash ||
            !initial.artifact_id ||
            initial.retained_artifact_complete !== true
          ) {
            const reason = typeof initial.snapshot_error === "string"
              ? `: ${initial.snapshot_error.replace(/[\r\n]+/g, " ").slice(0, 260)}` : "";
            fail(`full read delivered only a prefix without a recoverable whole-file snapshot${reason}`, evidence);
          }
          let offset = 0;
          const consume = (page) => {
            if (!Array.isArray(page.results) || page.results.length === 0) {
              fail("missing recovery ranges", evidence);
            }
            const before = offset;
            for (const part of page.results) {
              // An oversized selector is an envelope, not delivered source.
              // Native recovery appends its exact fragments as separate results.
              if (
                part.status === "selector_too_large" &&
                part.complete === false &&
                part.text === undefined &&
                Array.isArray(part.child_selectors)
              )
                continue;
              const range = part.canonical_range;
              if (
                part.status !== "ok" ||
                part.complete !== true ||
                typeof part.text !== "string" ||
                !range ||
                range.start !== offset ||
                !Number.isSafeInteger(range.end) ||
                range.end > size ||
                range.end <= offset ||
                bytes(part.text) !== range.end - range.start
              ) {
                fail("noncontiguous or incomplete snapshot evidence", evidence);
              }
              offset = range.end;
            }
            if (offset <= before)
              fail("snapshot recovery made no progress", evidence);
          };
          consume(initial);
          const tail = initial.continuation;
          if (
            tail?.kind !== "bytes" ||
            tail.start !== offset ||
            tail.end !== size
          ) {
            fail("missing exact file continuation", evidence);
          }
          // The full-read scope is already authorized. Recover only the unread
          // suffix of the original artifact, never reopen a mutable source file.
          const recovery = () => ({
            tool: "read_tool_output",
            arguments: {
              artifact_id: initial.artifact_id,
              selectors: [{ kind: "bytes", start: offset, end: size }],
              max_bytes: 1024 * 1024,
            },
          });
          let recover;
          for (let call = 0; offset < size && call < 64; call++) {
            let page;
            try {
              recover ??= capability("read_tool_output");
              page = await schedule(() =>
                recover({
                  artifact_id: initial.artifact_id,
                  selectors: [{ kind: "bytes", start: offset, end: size }],
                  max_bytes: 1024 * 1024,
                }),
                branch,
              );
            } catch (cause) {
              evidence.cause = cause;
              // Only transport failure exposes the last verified cursor. A
              // returned page with drift/gaps must not advertise a safe retry.
              evidence.recovery = recovery();
              fail("snapshot recovery failed", evidence);
            }
            evidence.pages.push(page);
            if (
              page.canonical_sha256 !== hash ||
              page.canonical_bytes !== size ||
              page.artifact_id !== initial.artifact_id
            ) {
              fail("snapshot identity changed", evidence);
            }
            consume(page);
            if (offset < size) {
              const stop = page.continuation_stop;
              // Budget and automatic page-limit stops are both bounded,
              // resumable pages of this same snapshot.
              if (
                (stop?.reason !== "budget" && stop?.reason !== "page_limit") ||
                stop.resumable !== true ||
                stop.selector?.kind !== "bytes" ||
                stop.selector.start !== offset ||
                stop.selector.end !== size
              )
                fail("recovery needs a decision", evidence);
            } else if (page.complete !== true) {
              fail("recovery did not certify completion", evidence);
            }
          }
          if (offset !== size) {
            evidence.recovery = recovery();
            fail("recovery call limit reached", evidence);
          }
          evidence.file_complete = true;
          return evidence;
        }),
      );
      if (revision !== undefined) {
        const anchor = settled.find(result => result.status === "fulfilled")?.value.initial;
        for (let i = 0; anchor && i < settled.length; ++i) {
          const result = settled[i];
          if (result.status !== "fulfilled") continue;
          const evidence = result.value;
          if (evidence.initial.git_source.repository_root !== anchor.git_source.repository_root ||
              evidence.initial.environment_id !== anchor.environment_id) {
            evidence.consistency.status = "inconsistent";
            const reason = new Error("batch crossed repository or environment identities");
            reason.evidence = evidence;
            settled[i] = { status: "rejected", reason };
          }
        }
      }
      // Retain all started work, including failures and successful siblings.
      const byPath = new Map(unique.map((path, i) => [path, settled[i]]));
      return requested.map((path) => {
        const row = byPath.get(path);
        if (row.value?.missing) {
          const {initial} = row.value;
          // Remain rejected for dependency and batch consumers, but carry
          // only inert data so the entire batch can round-trip through store.
          return {path, status:"rejected", missing:true, exists:false, file_complete:false,
            candidates:initial.existing_paths ?? [],
            reason:{message:initial.delivery_note, evidence:{initial}}};
        }
        const file_complete = row.status === "fulfilled" && row.value.file_complete === true;
        const initial = row.value?.initial;
        // The same hash, also beside the row's other facts. Scripts look for it
        // here, and reading undefined costs a repeated acquisition. Enumerable
        // so it survives store/load; it adds no freshness or coverage.
        if (typeof initial?.source_sha256 === "string")
          row.value.source_sha256 = initial.source_sha256;
        const result = initial?.module_resolution
          ? { requested_path: path, path: initial.path, resolved_path: initial.path, ...row, file_complete }
          : { path, ...row, file_complete };
        if (file_complete) {
          // Coverage and identity have already been validated. Forward only the
          // native proof from the receipt that completed the acquisition.
          const { initial, pages } = row.value;
          const ref = (pages[pages.length - 1] ?? initial).criterion_evidence;
          if (ref !== undefined)
            Object.defineProperty(result, "criterion_evidence", { value: ref, enumerable: false });
          if (full && revision === undefined) registerCommandEvidence.rememberOriginal(result);
        }
        return result;
      });
      };
      return function read_files(paths, options) {
        const helper = observeHelper?.("helper");
        const promise = implementation(paths, options, helper);
        observeHelper?.("helper_bind", helper, promise);
        return promise;
      };
    })(),
  });

  // Project an existing full read; do not reopen a file or discard its receipt.
  Object.defineProperty(globalThis, "full_read_text", {
    value: function full_read_text(row) {
      if (row?.missing) fail("path not found on disk: " + row.path + " (check list_files or module path)", row);
      if (row?.status === "rejected") throw row.reason;
      const value = row?.value, initial = value?.initial;
      if (row?.status !== "fulfilled" || value?.file_complete !== true ||
          !initial || !Array.isArray(value.pages) || !Number.isSafeInteger(initial.canonical_bytes))
        fail("full_read_text requires a complete read_files row", row);
      const parts = [];
      let offset = 0;
      for (const page of [initial, ...value.pages]) {
        if (page !== initial && (!initial.artifact_id || page.artifact_id !== initial.artifact_id ||
            page.canonical_sha256 !== (initial.canonical_sha256 ?? initial.source_sha256) ||
            page.canonical_bytes !== initial.canonical_bytes))
          fail("full_read_text snapshot changed", row);
        for (const part of page.results) {
          if (part.status === "selector_too_large" && part.complete === false &&
              part.text === undefined && Array.isArray(part.child_selectors)) continue;
          if (part.status !== "ok" || part.complete !== true || typeof part.text !== "string" ||
              part.canonical_range?.start !== offset || part.canonical_range.end !== offset + bytes(part.text))
            fail("full_read_text needs contiguous text", row);
          parts.push(part.text);
          offset = part.canonical_range.end;
        }
      }
      if (offset !== initial.canonical_bytes) fail("full_read_text missing bytes", row);
      return parts.join("");
    },
  });

  // Convert a completed original UTF-8 snapshot, never decoded or rendered text.
  Object.defineProperty(globalThis, "full_read_bytes", {
    value: function full_read_bytes(row) {
      const initial = row?.value?.initial;
      const hash = initial?.source_sha256;
      if (typeof hash !== "string" || !/^[a-f0-9]{64}$/.test(hash) ||
          !(initial.readback_sha256 === hash || (initial.snapshot_original_utf8 === true &&
            (initial.canonical_sha256 ?? hash) === hash)))
        fail("full_read_bytes requires a whole original UTF-8 readback", row);
      return new TextEncoder().encode(full_read_text(row));
    },
  });

  // An index over existing receipts, never a replacement for their authority.
  // No cell-global cache: a new batch cannot inherit another read's coverage.
  Object.defineProperty(globalThis, "source_batch", {
    value: function source_batch(rows) {
      const check = (ok, message, evidence = rows) => {
        if (!ok) fail("source_batch: " + message, evidence);
      };
      check(Array.isArray(rows) && rows.length <= 32, "expected up to 32 read_files rows");
      const entries = new Map();
      for (const row of rows) {
        const path = row?.path;
        check(typeof path === "string" && path.trim() && !entries.has(path) &&
          (row.status === "fulfilled" || row.status === "rejected"), "expected distinct read_files paths");
        const value = row.value;
        const initial = value?.initial;
        if (row.status === "rejected") {
          entries.set(path, { row, info: { path, state: "rejected",
            reason: String(row.reason?.message ?? row.reason) } });
          continue;
        }
        const { environment_id, path: resolved, source_sha256, git_source } = initial ?? {};
        check(typeof environment_id === "string" && environment_id && typeof resolved === "string" && resolved && typeof source_sha256 === "string" &&
          /^[a-f0-9]{64}$/.test(source_sha256), "missing source identity: " + path);
        const state = value.unchanged === true ? "unchanged" :
          value.selection_complete === false ? "clipped" :
          row.file_complete && value.file_complete ? "full" : "partial";
        const info = { path, state, environment_id, resolved, source_sha256,
          ...(initial.module_resolution && { requested_path: initial.requested_path,
            resolved_path: resolved, module_resolution: initial.module_resolution }),
          ...(git_source && { commit: git_source.commit_oid }) };
        entries.set(path, { row, info });
      }
      const manifest = () => Array.from(entries.values(), ({ info }) => ({ ...info }));
      const delta = prior => {
        check(Array.isArray(prior) && prior.length <= 32, "expected a prior manifest");
        const before = new Map(prior.map(info => [info.path, info]));
        check(before.size === prior.length, "duplicate prior paths");
        const changes = [];
        for (const [path, { info }] of entries) {
          const old = before.get(path);
          before.delete(path);
          const status = info.state === "rejected" ? "unavailable" : !old ? "new_scope" :
            old.state === "rejected" || !/^[a-f0-9]{64}$/.test(old.source_sha256) ? "unknown" :
            old.environment_id !== info.environment_id || old.resolved !== info.resolved ||
            old.commit !== info.commit ? "different_source" :
            old.source_sha256 === info.source_sha256 ? "same_hash" : "changed";
          changes.push({ path, status });
        }
        for (const path of before.keys()) changes.push({ path, status: "outside_scope" });
        return changes;
      };
      const file = path => {
        const entry = entries.get(path);
        check(entry && entry.info.state !== "rejected", "unavailable path: " + path);
        const { row, info } = entry;
        const initial = row.value.initial;
        check(initial.source_sha256 === info.source_sha256 && initial.path === info.resolved &&
          initial.environment_id === info.environment_id && row.path === path, "receipt changed: " + path);
        if (entry.text === undefined) entry.text = full_read_text(row);
        return entry;
      };
      const lines = path => {
        const entry = file(path);
        if (!entry.offsets) {
          const { text } = entry;
          const end = entry.row.value.initial.total_lines;
          check(end <= 250000, "narrow the selection for a large line index: " + path);
          const span = exactLineSpan({ text, selector: { kind: "lines", start: 1, end } });
          check(span || (end === 0 && text === ""), "inconsistent line count: " + path);
          entry.offsets = span?.offsets ?? [0];
        }
        return entry;
      };
      const group = (requests, width, project) => {
        check(Array.isArray(requests) && requests.length > 0 && requests.length <= 64,
          "expected 1–64 requests");
        return Array.from(requests, tuple => {
          check(Array.isArray(tuple) && tuple.length === width, "invalid request tuple");
          return project(...tuple);
        });
      };
      const window = (path, start, end) => {
        const { text, offsets, info } = lines(path);
        check(isLineWindow("lines", start, end) && end < offsets.length, "range outside source: " + path);
        return { path, source_sha256: info.source_sha256, start, end,
          text: text.slice(offsets[start - 1], offsets[end]) };
      };
      const unique = (path, needle) => {
        const { text } = file(path);
        check(typeof needle === "string" && needle.length, "expected a nonempty literal");
        const at = text.indexOf(needle);
        check(at >= 0 && text.indexOf(needle, at + 1) < 0, "missing or ambiguous literal: " + path);
        return at;
      };
      const draft = (requests, width, build) => {
        return group(requests, width, (path, ...args) => {
          const { info, row } = file(path);
          const initial = row.value.initial;
          check(!initial.module_resolution && !initial.git_source && !info.commit &&
            (initial.readback_sha256 === info.source_sha256 || (initial.snapshot_original_utf8 === true &&
              (initial.canonical_sha256 ?? info.source_sha256) === info.source_sha256)),
            "draft needs one live original UTF-8 snapshot per path: " + path);
          return [path, info.source_sha256, ...build(path, ...args)];
        });
      };

      const batch = {
        rows, manifest, delta,
        async refresh() {
          const hashes = [];
          for (const [path, { info }] of entries) {
            check(info.state === "full" && !info.commit, "refresh requires full live sources: " + path);
            file(path);
            hashes.push([path, info.source_sha256]);
          }
          const fresh = await read_files([...entries.keys()], {
            full: true, refresh_hashes: Object.fromEntries(hashes),
          });
          return { rows: fresh, delta: source_batch(fresh).delta(manifest()) };
        },
        windows(requests) {
          let remaining = 8 * 1024 * 1024;
          return group(requests, 3, (path, start, end) => {
            // Display windows may clip like read_files. Drafts use strict window().
            check(isLineWindow("lines", start, end), "invalid line window: " + path);
            const result = window(path, start, Math.min(end, lines(path).offsets.length - 1));
            if (result.end !== end) {
              result.requested_end = end;
              result.clamped = true;
              result.selection_complete = false;
            }
            remaining -= bytes(result.text);
            check(remaining >= 0, "requested windows exceed 8 MiB");
            return result;
          });
        },
        numbered() {
          let remaining = 50000;
          return Array.from(entries, ([path, { row, info }]) => {
            check(Array.isArray(row.value?.line_windows), "expected line_ranges results: " + path);
            return { ...info, windows: row.value.line_windows.map(({ text, ...range }) => {
              remaining -= range.end - range.start + 1;
              check(remaining >= 0, "numbered output exceeds 50000 lines");
              const span = exactLineSpan({ text, selector: { kind: "lines", ...range } });
              check(span, "inconsistent window: " + path);
              const numbered = [];
              for (let i = 0; i < span.offsets.length - 1; ++i)
                numbered.push([range.start + i, text.slice(span.offsets[i], span.offsets[i + 1])]);
              return { ...range, lines: numbered };
            }) };
          });
        },
        find(literal, context = 0) {
          check(typeof literal === "string" && literal && !/[\r\n]/.test(literal) &&
            Number.isInteger(context) && context >= 0 && context <= 20, "expected a line literal and 0–20 context lines");
          let remaining = 50000;
          return Array.from(entries.keys(), path => {
            const { text, offsets, info } = lines(path);
            const ranges = [];
            for (let n = 1; n < offsets.length; ++n) {
              if (!text.slice(offsets[n - 1], offsets[n]).includes(literal)) continue;
              check(--remaining >= 0, "more than 50000 matching lines; narrow the query");
              const start = Math.max(1, n - context);
              const end = Math.min(offsets.length - 1, n + context);
              const last = ranges.at(-1);
              if (last && start <= last.end + 1) {
                last.end = end;
                last.hits.push(n);
              } else ranges.push({ start, end, hits: [n] });
            }
            return { ...info, matches: ranges.map(range => ({ ...range,
              text: text.slice(offsets[range.start - 1], offsets[range.end]) })) };
          });
        },
        locate(requests) {
          return group(requests, 2, (path, offset) => {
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
        between(requests) {
          let remaining = 8 * 1024 * 1024;
          return group(requests, 3, (path, left, right) => {
            const { info, text } = file(path);
            const start = unique(path, left) + left.length, end = unique(path, right);
            check(start <= end, "overlapping or reversed anchors: " + path);
            const body = text.slice(start, end);
            remaining -= bytes(body);
            check(remaining >= 0, "requested spans exceed 8 MiB");
            return { path, source_sha256: info.source_sha256, start, end, text: body };
          });
        },
        replace(requests) {
          const seen = new Set();
          return { replace: draft(requests, 3, (path, from, to) => {
            check(!seen.has(path), "one literal per file in b.replace; use apply_patch_plan with original ranges or counted literals: " + path);
            seen.add(path);
            unique(path, from);
            check(typeof to === "string" && from !== to, "expected a changed literal");
            return [from, to, 1];
          }) };
        },
        ranges(requests) {
          // KDA prepare_edits: validate the original ranges before trimming.
          // Shared context must not conceal a conflict between two requests.
          const before = [], last = new Map();
          const update = draft(requests, 4, (path, start, end, replacement) => {
            const { info } = entries.get(path);
            const key = info.resolved;
            // Like KDA workspace_edits, a gap consumes no original lines.
            // Retain each insertion in request order, including equal positions.
            if (start === "after") {
              check(Number.isSafeInteger(end) && end >= 0 && end < lines(path).offsets.length,
                "insertion outside source: " + path);
              before.push({ path, source_sha256: info.source_sha256, after: end, text: "" });
            } else {
              before.push(window(path, start, end));
            }
            check((start === "after" ? end : start - 1) >= (last.get(key) ?? 0),
              "overlapping or unordered ranges: " + path);
            last.set(key, end);
            check(Array.isArray(replacement) && (replacement.length || start !== "after"),
              "expected a line array; [] deletes an inclusive range only");
            return [start, end, Array.from(replacement, line => {
              check(typeof line === "string" && !/[\r\n\0]/.test(line), "invalid replacement line");
              return line;
            })];
          });
          // Keep at least one line on each side of an ordinary replacement.
          // Explicit gap insertions already have no preimage to trim.
          for (const edit of update) {
            const [path, , start, end, replacement] = edit;
            if (start === "after") continue;
            const entry = lines(path);
            const { text, offsets } = entry;
            const length = end - start + 1;
            if (length === 1 || replacement.length <= 1) continue;
            // A BOM can change the native hunk's interpretation of line one.
            if (text.startsWith("\uFEFF") && replacement.some(line => line.startsWith("\uFEFF"))) continue;
            const line = n => text.slice(offsets[n-1], offsets[n]).replace(/\r?\n$/, "");
            const limit = Math.min(length, replacement.length) - 1;
            let left = 0, right = 0;
            while (left < limit && line(start + left) === replacement[left]) left++;
            // When lines shift, mixed endings depend on the original donor
            // positions. Don't move the suffix across different donors.
            if (length !== replacement.length)
              entry.mixedEndings ??= text.includes("\r\n") && /(?:^|[^\r])\n/.test(text);
            if (length === replacement.length || !entry.mixedEndings) {
              while (left + right < limit && line(end - right) === replacement.at(-1 - right)) right++;
            }
            if (left || right) {
              edit[2] += left;
              edit[3] -= right;
              edit[4] = replacement.slice(left, replacement.length - right);
            }
          }
          return { before, plan: { update } };
        },
        // For uniformly terminated files the native line donors all
        // agree. Never guess the postimage of an ambiguous line ending.
        previewRanges(requests) {
          const result = batch.ranges(requests);
          const files = new Map();
          let remaining = 8 * 1024 * 1024;
          for (const [path, hash, start, end, replacement] of result.plan.update) {
            const {text, offsets} = lines(path);
            let file = files.get(path);
            if (!file) {
              const newline = text.includes("\r\n") ? "\r\n" : "\n";
              check(text.endsWith("\n") && !/\r(?!\n)/.test(text) &&
                (newline === "\n" || !/(?:^|[^\r])\n/.test(text)),
                "preview needs uniform LF or CRLF and a final newline: " + path);
              const bom = text.startsWith("\uFEFF") ? "\uFEFF" : "";
              file = {path, hash, newline, parts:[bom], cursor:bom.length};
              files.set(path, file);
              remaining -= bom.length;
            }
            const at = offsets[start === "after" ? end : start - 1];
            const kept = text.slice(file.cursor, at);
            file.parts.push(kept);
            remaining -= kept.length;
            for (const line of replacement) {
              check(!line.startsWith("\uFEFF") && line.isWellFormed(), "ambiguous signature or malformed line: " + path);
              remaining -= line.length + file.newline.length;
              check(remaining >= 0, "preview exceeds 8 Mi UTF-16 units");
              file.parts.push(line, file.newline);
            }
            file.cursor = Math.max(file.cursor, offsets[end]);
          }
          const expected = Array.from(files.values(), ({path, hash, parts, cursor}) => {
            const original = file(path).text;
            remaining -= original.length - cursor;
            check(remaining >= 0, "preview exceeds 8 Mi UTF-16 units");
            parts.push(original.slice(cursor));
            const text = parts.join("");
            check(text !== original, "unchanged postimage: " + path);
            return {path, source_sha256:hash, text};
          });
          return {...result, expected};
        },
        move(path, start, end, after) {
          const block = window(path, start, end);
          check(Number.isSafeInteger(after) && (after < start - 1 || after > end),
            "move destination must be outside the block and change its position: " + path);
          const body = start === 1 ? block.text.replace(/^\uFEFF/, "") : block.text;
          const insert = [path, "after", after, body.replace(/\r?\n$/, "").split(/\r?\n/)];
          const remove = [path, start, end, []];
          return batch.previewRanges(after < start ? [insert, remove] : [remove, insert]);
        },
      };
      return batch;
    },
  });
  Object.defineProperty(globalThis, "read_sources", {
    value: async function read_sources(paths, options) {
      return source_batch(await read_files(paths, options));
    },
  });

  // A checked final status attests completion of the checklist's own input.
  // Explicit resolutions and the native revision and evidence gates take precedence.
  let checked = false;
  Object.defineProperty(globalThis, "set_plan_status", {
    value: async function set_plan_status(prior, updates, resolve = [], { compact = true } = {}) {
      if (typeof prior?.revision !== "string" || !/^[a-f0-9]{64}$/.test(prior.revision) ||
          !Array.isArray(updates) || !updates.length || !Array.isArray(resolve))
        throw new TypeError("expected a prior plan receipt, status pairs and optional resolution IDs");
      const set = updates.map(pair => {
        if (!Array.isArray(pair) || pair.length !== 2 || !Number.isSafeInteger(pair[0]) ||
            pair[0] < 0 || !["pending","in_progress","completed"].includes(pair[1]))
          throw new TypeError("expected [index,status] pairs");
        return {index: pair[0], status: pair[1]};
      });
      const closing = checked && arguments.length < 3 && set.every(row => row.status === "completed");
      checked = false;
      return capability("update_plan")({expected_revision: prior.revision, set,
        ...(resolve.length && {resolve}),
        ...(compact === true && {receipt: closing ? "checked_status_v1" : "status_v1"})});
    },
  });

  // The caller certifies the outgoing step. Send both statuses in one CAS
  // update so the plan never observes two in-progress steps.
  Object.defineProperty(globalThis, "advance_plan_step", {
    value: async function advance_plan_step(prior, completed, next) {
      if (completed === next) throw new TypeError("expected distinct outgoing and incoming step indexes");
      return globalThis.set_plan_status(prior, [[completed, "completed"], [next, "in_progress"]]);
    },
  });

  Object.defineProperty(globalThis, "search_files", {
    value: __codex_paginate_search(async function search_files(
      pattern,
      {
        path = ".",
        glob = [],
        ignore_case = false,
        fixed = Array.isArray(pattern),
        hidden = false,
        no_ignore = false,
        lines = false,
        max_per_file = 10,
        force_fresh = false,
        hydrate = false,
        enclosing = false,
        context_lines = 3,
        max_hydrated_files = 8,
        preferred_paths = [],
        count_only = false,
        overlapping = false,
      } = {},
      paged = false,
    ) {
      // The native search operation uses fixed ripgrep argv, never a shell.
      // Structured results stay in the cell until printed.
      const multi = Array.isArray(pattern);
      const semantics = __codex_search_semantics(pattern, { fixed, ignore_case, overlapping });
      const patterns = (multi ? pattern : [pattern]).map((value, index) => {
        const item = typeof value === "string" ? { id: String(index), pattern: value } : value;
        if (!item || typeof item.id !== "string" || !item.id ||
          typeof item.pattern !== "string" || !item.pattern ||
          ((multi || overlapping) && bytes(item.pattern) > 1024))
          throw new TypeError("patterns require a nonempty id and 1–1024 UTF-8 bytes, without newlines or lone surrogates");
        if (item.pattern.includes("\0") ||
          /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(item.pattern))
          throw new TypeError("patterns cannot contain NUL or lone surrogates; argv must preserve the supplied text");
        if (fixed && item.pattern.includes("\n"))
          throw new TypeError("fixed-string search requires single-line text; use an array for separate literal patterns");
        return { id: item.id, pattern: item.pattern };
      });
      if ((!multi && typeof pattern !== "string") || patterns.length < 1 ||
        patterns.length > 64 || new Set(patterns.map(p => p.id)).size !== patterns.length)
        throw new TypeError("search_files requires a string or 1–64 literal patterns with unique ids");
      if (count_only && (lines || hydrate || enclosing))
        throw new TypeError("count_only cannot include lines or hydration");
      const paths = typeof path === "string" ? [path] : path;
      if (
        !Array.isArray(paths) ||
        paths.length < 1 ||
        paths.length > 32 ||
        paths.some((p) => typeof p !== "string" || !p.trim())
      ) {
        throw new TypeError(
          "path must be a nonempty string or 1–32 nonempty strings",
        );
      }
      const globs = typeof glob === "string" ? [glob] : glob;
      if (
        !Array.isArray(globs) ||
        globs.length > 64 ||
        globs.some((g) => typeof g !== "string" || !g)
      ) {
        throw new TypeError(
          "glob must be a nonempty string or at most 64 nonempty strings",
        );
      }
      for (const [name, value] of Object.entries({
        hidden,
        no_ignore,
        lines,
        force_fresh,
        hydrate,
        enclosing,
        count_only,
      })) {
        if (typeof value !== "boolean")
          throw new TypeError(`${name} must be boolean`);
      }
      integer(max_per_file, 1, 1000, "max_per_file");
      integer(context_lines, 0, 20, "context_lines");
      integer(max_hydrated_files, 1, 32, "max_hydrated_files");
      if (!Array.isArray(preferred_paths) || preferred_paths.length > 32 ||
          preferred_paths.some(path => typeof path !== "string" || !path.trim()))
        throw new TypeError("preferred_paths must be an array of at most 32 nonempty search-result paths");
      hydrate ||= enclosing;
      lines ||= hydrate;
      const jsonSearch = lines || multi || count_only || overlapping;
      // rg visits the tree once and emits candidate lines. A bounded literal
      // automaton classifies each line once, retaining duplicate pattern ids
      // and matches hidden by rg's leftmost union (e.g. he / she / hers).
      // No JS regex executes user patterns. Multi-literal folding is ASCII;
      // single-pattern regex searches retain ripgrep's Unicode semantics.
      const literal = fixed && (multi || overlapping);
      const fold = text => ignore_case ? text.replace(/[A-Z]/g, c => c.toLowerCase()) : text;
      const trie = [{ next: new Map(), fail: 0, output: [] }];
      if (literal) {
        patterns.forEach((item, index) => {
          let state = 0;
          for (const char of fold(item.pattern)) {
            if (!trie[state].next.has(char)) {
              trie[state].next.set(char, trie.length);
              trie.push({ next: new Map(), fail: 0, output: [] });
            }
            state = trie[state].next.get(char);
          }
          trie[state].output.push(index);
        });
        const queue = [...trie[0].next.values()];
        for (let at = 0; at < queue.length; ++at) {
          const state = queue[at];
          for (const [char, child] of trie[state].next) {
            let fallback = trie[state].fail;
            while (fallback && !trie[fallback].next.has(char)) fallback = trie[fallback].fail;
            trie[child].fail = trie[fallback].next.get(char) ?? 0;
            trie[child].output.push(...trie[trie[child].fail].output);
            queue.push(child);
          }
        }
      }
      const classify = text => {
        const counts = patterns.map(() => 0), next = patterns.map(() => 0);
        let state = 0, end = 0;
        for (const char of fold(text)) {
          end += char.length;
          while (state && !trie[state].next.has(char)) state = trie[state].fail;
          state = trie[state].next.get(char) ?? 0;
          for (const index of trie[state].output) {
            const start = end - patterns[index].pattern.length;
            if (overlapping || start >= next[index]) {
              ++counts[index];
              next[index] = end;
            }
          }
        }
        return counts;
      };
      // Extend the existing authorized snapshot/structure owner, not rg's
      // previews: one bounded read per file, normalized/deduplicated selectors,
      // whole-source hashes and immutable recovery for oversized selections.
      const read = hydrate ? capability("read_file") : undefined;
      const inspect = __codex_native_search();
      // Fixed flags keep the record format independent of user configuration:
      // Search NUL-containing files as text: otherwise rg can silently stop at
      // a NUL without a per-file JSON event, even for a negative result.
      const args = [
        "--no-config",
        "--text",
        "--color",
        "never",
        "--null",
        "--path-separator",
        "/",
        "--with-filename",
      ];
      args.push(ignore_case ? "--ignore-case" : "--case-sensitive");
      if (literal && ignore_case) args.push("--no-unicode");
      if (fixed) args.push("--fixed-strings");
      if (hidden) args.push("--hidden");
      if (no_ignore) args.push("--no-ignore");
      for (const g of globs) args.push("--glob", g);
      // One lookahead distinguishes an exact limit from omitted matches; it is
      // never included in legacy counts, previews or hydration selections.
      args.push(...(jsonSearch
        ? ["--json", ...(lines && !paged ? ["--max-count", String(max_per_file + 1)] : [])]
        : ["--count", "--stats"]));
      // Only the producer needs the literal union. Keep the complete
      // ordered ID list for classification, including deliberate aliases.
      const probes = [...new Set(patterns.map(item => item.pattern))];
      for (const probe of probes) args.push("--regexp", probe);
      args.push("--", ...new Set(paths));
      const scopeOptions = { path: paths, glob: globs, hidden, no_ignore, lines, max_per_file,
        ...(paged ? { page_size: null } : {}) };
      const evidence = { program: "rg", args, semantics,
        coverage: { complete: false, scope: __codex_search_scope(scopeOptions) } };
      try {
        evidence.result = await inspect({
          operation: "search", arguments: {
            paths: [...new Set(paths)], patterns: probes, globs,
            fixed, ignore_case, ascii_case: literal && ignore_case, hidden, no_ignore,
            json: jsonSearch, ...(!jsonSearch ? { count_stats: true } : {}),
            ...(lines && !paged && jsonSearch ? { max_count: max_per_file + 1 } : {}),
          },
        });
      } catch (cause) {
        evidence.cause = cause;
        const capture = cause?.tool_failure?.details;
        if (capture?.search_backend === "native_file_search" &&
            capture.capture_failure === "exact_capture_overflow") {
          evidence.result = capture;
          evidence.coverage = { ...capture.coverage,
            scope: __codex_search_scope(scopeOptions, capture) };
          evidence.delivery = capture.delivery;
          evidence.recovery = capture.captures;
          fail("search output exceeded exact capture; recover retained prefixes, then narrow paths or globs", evidence);
        }
        fail(
          `search_files could not run rg (ripgrep): ${cause?.message ?? cause}`,
          evidence,
        );
      }
      const result = evidence.result;
      if (result?.execution_suppressed === true || result?.session_id != null)
        fail("native search did not return a fresh search receipt", evidence);
      // 1 is ripgrep's no-match status; 2 reports errors, possibly beside partial results.
      const code = result?.exit_code;
      const scope = __codex_search_scope(scopeOptions, result);
      if (code !== 0 && code !== 1 && code !== 2) {
        fail(
          typeof result === "string"
            ? `rg did not run: ${result}`
            : `rg failed (exit_code=${code ?? "unknown"})`,
          evidence,
        );
      }
      // Running observations are display packets. Only the terminal carries
      // exact cumulative streams; intermediate packets need not be complete.
      if (result.streams_complete !== true ||
        typeof result.stdout !== "string" ||
        (result.stderr != null && typeof result.stderr !== "string")) {
        evidence.coverage = { complete: false, lower_bound: true,
          scope, scope_exhausted: null,
          result_limit_hit: null, read_errors: { present: code === 2 ? true : null },
          reasons: ["exact_capture_incomplete"] };
        evidence.delivery = { complete: false, truncated: true, exact_capture_complete: false };
        fail(
          "search output exceeded exact capture; narrow path or glob, or omit lines",
          evidence,
        );
      }
      const errors = (result.stderr ?? "")
        .split("\n")
        .map((line) => line.trimEnd())
        .filter(Boolean);
      // Keep producer diagnostics separate from representation/hydration errors.
      // rg does not provide a structured unreadable-file count; do not invent it.
      const readErrors = { present: code === 2 || errors.length > 0,
        diagnostics: errors.slice(0, 20), omitted_diagnostics: Math.max(0, errors.length - 20) };
      const files = new Map();
      const occurrences = new Map();
      const hydrationHits = new Map();
      const normalizePath = (file) => file.replace(/^(\.\/)+/, "");
      const keyFor = __codex_search_path_key(scope);
      let unparsed = false;
      let binary = false;
      let summary;
      let rawMatchingLines = 0, rawMatchingFiles = 0;
      let filesSearched = null;
      if (!jsonSearch) {
        // Keep the compact NUL-delimited count stream. Only a terminal
        // --stats block, not exit 1 alone, establishes traversal on a miss.
        const stats = /\r?\n\d+ matches\r?\n(\d+) matched lines\r?\n(\d+) files contained matches\r?\n(\d+) files searched\r?\n\d+ bytes printed\r?\n\d+ bytes searched\r?\n\d+\.\d+ seconds spent searching\r?\n\d+\.\d+ seconds total\r?\n$/.exec(result.stdout);
        if (stats) summary = { matched_lines: Number(stats[1]),
          searches_with_match: Number(stats[2]), searches: Number(stats[3]) };
        let offset = 0;
        while (offset < (stats?.index ?? result.stdout.length)) {
          const nul = result.stdout.indexOf("\0", offset);
          const end = result.stdout.indexOf("\n", nul + 1);
          if (nul <= offset || end < 0) {
            unparsed = true;
            break;
          }
          const file = normalizePath(result.stdout.slice(offset, nul));
          const count = result.stdout.slice(nul + 1, end).replace(/\r$/, "");
          if (!/^\d+$/.test(count)) {
            unparsed = true;
            break;
          }
          const observed = Number(count);
          if (!Number.isSafeInteger(observed) || observed <= 0) {
            unparsed = true;
            break;
          }
          ++rawMatchingFiles;
          rawMatchingLines += observed;
          const key = keyFor(file);
          const previous = files.get(key);
          if (previous && previous.count !== observed) unparsed = true;
          files.set(key, {
            path: previous && previous.path < file ? previous.path : file,
            count: Math.max(previous?.count ?? 0, observed),
          });
          offset = end + 1;
        }
      } else {
        const commandOutput = result.stdout;
        let openPath;
        if (!commandOutput.endsWith("\n")) unparsed = true;
        const recordAt = (offset) => {
          const end = commandOutput.indexOf("\n", offset);
          return end < 0 ? commandOutput.slice(offset) : commandOutput.slice(offset, end);
        };
        const identity = data => JSON.stringify([
          data.absolute_offset ?? null, data.lines.text.replace(/\r?\n$/, ""), data.submatches ?? null,
        ]);
        for (let offset = 0; offset < commandOutput.length;) {
          const recordOffset = offset;
          const record = recordAt(offset);
          offset += record.length + 1;
          if (!record.trim()) continue;
          let event;
          try {
            event = JSON.parse(record);
          } catch {
            unparsed = true;
            continue;
          }
          if (
            !["begin", "match", "context", "end", "summary"].includes(
              event?.type,
            )
          ) {
            unparsed = true;
            continue;
          }
          const data = event.data;
          if (summary !== undefined) unparsed = true; // duplicate or non-final summary
          if (event.type === "summary") {
            if (openPath !== undefined) unparsed = true;
            summary = data?.stats ?? null;
            continue;
          }
          // The fixed JSON mode emits a begin/end group per matching
          // input. Validate framing before merging overlapping paths.
          const eventPath = data?.path?.text ?? data?.path?.bytes;
          if (typeof eventPath !== "string") unparsed = true;
          if (event.type === "begin") {
            if (openPath !== undefined) unparsed = true;
            openPath = eventPath;
            continue;
          }
          if (openPath !== eventPath) unparsed = true;
          if (event.type === "end") {
            ++rawMatchingFiles;
            openPath = undefined;
          }
          if (event.type === "match") ++rawMatchingLines;
          if (
            event.type !== "match" &&
            !(event.type === "end" && data?.binary_offset != null)
          )
            continue;
          // Byte-encoded paths cannot be losslessly represented by the string path
          // API. Retain their encoding as partial evidence rather than invent a path.
          const file =
            typeof data?.path?.text === "string"
              ? normalizePath(data.path.text)
              : null;
          if (file === null && typeof data?.path?.bytes !== "string") {
            unparsed = true;
            continue;
          }
          const key =
            file === null ? `bytes:${data.path.bytes}` : `text:${keyFor(file)}`;
          const entry = files.get(key) ?? {
            ...(file === null
              ? { path_bytes: data.path.bytes }
              : { path: file }),
            count: 0,
            ...(lines ? { lines: [] } : {}),
            pattern_counts: patterns.map(({ id }) => ({ id, occurrences: 0, matching_lines: 0 })),
          };
          if (file === null) unparsed = true;
          else if (file < entry.path) entry.path = file;
          if (event.type === "end") {
            binary = entry.binary = true;
          } else if (
            Number.isSafeInteger(data?.line_number) && data.line_number > 0 &&
            typeof data.lines?.text === "string"
          ) {
            const text = data.lines.text.replace(/\r?\n$/, "");
            const seen = occurrences.get(key) ?? new Map();
            occurrences.set(key, seen);
            const previous = seen.get(data.line_number);
            if (previous !== undefined) {
              // Keep only offsets into the immutable capture; compare full
              // normalized identities only for actual overlapping observations.
              const prior = recordAt(previous);
              if (prior !== record && identity(JSON.parse(prior).data) !== identity(data)) unparsed = true;
              continue;
            }
            seen.set(data.line_number, recordOffset);
            if (lines && !paged && entry.count >= max_per_file) {
              entry.capped = true;
              files.set(key, entry);
              continue;
            }
            const counts = literal ? classify(data.lines.text.replace(/\n$/, "")) : [data.submatches?.length];
            if (counts.some(count => !Number.isSafeInteger(count) || count < 0)) {
              unparsed = true;
              continue;
            }
            counts.forEach((count, index) => {
              entry.pattern_counts[index].occurrences += count;
              entry.pattern_counts[index].matching_lines += Number(count > 0);
            });
            if (hydrate) {
              const hits = hydrationHits.get(entry) ?? [];
              hydrationHits.set(entry, hits);
              // Context plus enclosing uses at most the owner's 64 selectors.
              if (hits.length < 32)
                hits.push({ line: data.line_number, start: data.absolute_offset,
                  text: data.lines.text });
            }
            if (lines) {
              let start = 0;
              let end = Math.min(text.length, text.length > 240 ? 239 : 240);
              if (text.length > 240 && Array.isArray(data.submatches)) {
                const hit = data.submatches.find((match) =>
                  Number.isSafeInteger(match.start) && match.start >= 0);
                if (hit) {
                  // rg offsets count UTF-8 bytes, not JavaScript code units.
                  let offset = 0, at = 0;
                  while (at < text.length && offset < hit.start) {
                    const cp = text.codePointAt(at);
                    offset += cp < 128 ? 1 : cp < 2048 ? 2 : cp < 65536 ? 3 : 4;
                    at += cp > 65535 ? 2 : 1;
                  }
                  if (offset === hit.start) {
                    start = Math.max(0, at - 80);
                    if (start && /[\uDC00-\uDFFF]/.test(text[start])) --start;
                    // Move only as far as needed to keep the whole first
                    // match, without counting UTF-8 byte offsets as JS indices.
                    const match = hit.match?.text;
                    if (typeof match === "string" && match.length <= 238 &&
                        at + match.length > start + 238 && text.startsWith(match, at)) {
                      start = at + match.length - 238;
                      if (/[\uDC00-\uDFFF]/.test(text[start])) ++start;
                    }
                    end = Math.min(text.length, start + 238);
                  }
                }
              }
              if (end < text.length && /[\uDC00-\uDFFF]/.test(text[end])) --end;
              const truncated = start > 0 || end < text.length;
              const preview = (start ? "…" : "") + text.slice(start, end) +
                (end < text.length ? "…" : "");
              if (paged || entry.lines.length < max_per_file) {
                entry.lines.push({
                  line: data.line_number,
                  text: preview,
                  pattern_counts: counts.flatMap((count, index) => count ? [{ id: patterns[index].id, occurrences: count }] : []),
                  ...(truncated ? { truncated: true,
                    line_byte_start: bytes(text.slice(0, start)),
                    line_byte_end: bytes(text.slice(0, end)),
                    omitted_prefix: start > 0, omitted_suffix: end < text.length } : {}),
                });
              }
            }
            entry.count++;
          } else {
            unparsed = true;
            if (typeof data.lines?.bytes === "string")
              entry.binary = binary = true;
          }
          files.set(key, entry);
        }
      }
      // Compare producer totals before deduplication, per-file limits or
      // literal classification. A hit may be usable even on a partial scan.
      if (Number.isSafeInteger(summary?.searches) && summary.searches >= 0)
        filesSearched = summary.searches;
      const validSummary = filesSearched !== null && summary.matched_lines === rawMatchingLines &&
        summary.searches_with_match === rawMatchingFiles && filesSearched >= rawMatchingFiles &&
        rawMatchingFiles >= files.size && (rawMatchingLines > 0) === (rawMatchingFiles > 0);
      if ((code === 0 && !rawMatchingLines) || (code === 1 && rawMatchingLines)) unparsed = true;
      if (unparsed)
        errors.push(
          "Some positive or unsupported rg output could not be represented; this is not a complete match set.",
        );
      const sorted = [...files.values()].sort((a, b) => {
        const left = a.path ?? a.path_bytes,
          right = b.path ?? b.path_bytes;
        return left < right ? -1 : left > right ? 1 : 0;
      });
      const capped = sorted.some(entry => entry.capped === true);
      // Exhaustion describes traversal, not successful reads or full delivery.
      const scopeExhausted = validSummary && !capped && !unparsed && !binary;
      const searchComplete = scopeExhausted && filesSearched > 0 && !readErrors.present;
      const counts = jsonSearch ? {
        occurrences: sorted.reduce((sum, entry) => sum + entry.pattern_counts.reduce((n, p) => n + p.occurrences, 0), 0),
        matching_lines: sorted.reduce((sum, entry) => sum + entry.count, 0),
        matching_files: sorted.filter(entry => entry.count > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      } : undefined;
      const pattern_counts = jsonSearch ? patterns.map((item, index) => ({
        ...item,
        occurrences: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].occurrences, 0),
        matching_lines: sorted.reduce((sum, entry) => sum + entry.pattern_counts[index].matching_lines, 0),
        matching_files: sorted.filter(entry => entry.pattern_counts[index].matching_lines > 0).length,
        complete: searchComplete,
        lower_bound: !searchComplete,
      })) : undefined;
      let hydration;
      if (hydrate) {
        hydration = { complete: true, truncated: false, files_read: 0,
          max_files: max_hydrated_files, max_matches_per_file: 32,
          max_bytes_per_file: 1024 * 1024 };
        const encoder = new TextEncoder();
        // Reserve priority-ordered slots before dispatch. A failed read
        // never discards a sibling or changes the selected file set.
        const rank = new Map();
        const priorityKey = path => keyFor(path).replaceAll("\\", "/");
        for (const path of preferred_paths) {
          const key = priorityKey(path);
          if (!rank.has(key)) rank.set(key, rank.size);
        }
        const priority = entry => entry.path === undefined ? rank.size : rank.get(priorityKey(entry.path)) ?? rank.size;
        const order = rank.size ? [...sorted].sort((left, right) =>
          priority(left) - priority(right)) : sorted;
        const hydrateFile = async (entry, canRead) => {
          const hits = hydrationHits.get(entry) ?? [];
          const reasons = [];
          let truncated = false;
          if (entry.binary || !entry.path || !hits.length) {
            reasons.push("source_unavailable");
          } else if (!canRead) {
            reasons.push("file_limit");
            truncated = true;
          } else {
            // Match the native structural parser's source extensions (code_sections.rs).
            const structural = enclosing && /\.(rs|py|js|mjs|cjs|jsx)$/i.test(entry.path);
            if (enclosing && !structural) reasons.push("enclosing_unsupported");
            if (entry.count > hits.length) {
              reasons.push("match_limit");
              truncated = true;
            }
            const selectors = hits.flatMap(hit => [
              { kind: "lines", start: Math.max(1, hit.line - context_lines),
                end: hit.line + context_lines },
              ...(structural ? [{ kind: "enclosing", line: hit.line }] : []),
            ]);
            // Structural selector bindings refer to the original request indices.
            // Keep the unmerged requests: native normalization can intentionally
            // decline an oversized union so that smaller windows remain usable.
            let windows = selectors;
            if (!structural && selectors.length > 1) {
              windows = [];
              for (const row of selectors) {
                const last = windows.at(-1);
                if (last && row.start >= last.start && row.start <= last.end + 1)
                  last.end = Math.max(last.end, row.end);
                else windows.push({ ...row });
              }
            }
            try {
              let source = entry.source = await read({ path: entry.path, selectors: windows });
              if (windows.length < selectors.length && source.complete !== true &&
                  (source.continuation != null || source.results?.some(row =>
                    row.status === "selector_too_large" || row.status === "aggregate_omitted"))) {
                // The incomplete union cannot establish the requested coverage.
                // Retain it on drift or a failed split; don't combine snapshots.
                const split = await read({ path: entry.path, selectors });
                if (source.source_sha256 && source.source_sha256 === split.source_sha256 &&
                    source.canonical_sha256 === split.canonical_sha256 &&
                    source.canonical_uri && source.canonical_uri === split.canonical_uri &&
                    source.environment_id && source.environment_id === split.environment_id)
                  source = entry.source = split;
                else reasons.push("source_changed");
              }
              // An explicit enclosing selector is strict, but search hydration
              // can use the requested line context where a complete index has
              // no item. Keep the native receipt (including its errors) intact.
              let selectionComplete = source.complete === true;
              if (structural) {
                const spans = new Map();
                const contextOnly = [];
                const bound = new Set();
                for (const binding of source.selector_bindings ?? []) {
                  const hit = selectors[binding.selector_index];
                  const range = binding.resolved_selectors?.[0];
                  if (hit?.kind !== "enclosing" || range?.kind !== "bytes" ||
                      !source.results?.some(row => row.status === "ok" && row.complete === true &&
                        typeof row.text === "string" && row.canonical_range?.start <= range.start &&
                        row.canonical_range.end >= range.end)) continue;
                  bound.add(hit.line);
                  const key = range.start + ":" + range.end;
                  if (!spans.has(key)) spans.set(key, { start: range.start, end: range.end, lines: [] });
                  spans.get(key).lines.push(hit.line);
                }
                entry.enclosures = [...spans.values()];
                // Match only the complete-index miss emitted by structure.rs;
                // ambiguity, parser recovery, timeouts and omissions stay failures.
                const errors = source.selector_errors ?? [];
                for (const error of errors) {
                  const hit = selectors[error.selector_index];
                  if (hit?.kind !== "enclosing" || error.parse_complete !== true ||
                      error.selector?.line !== hit.line || error.selector.kind !== "enclosing") continue;
                  const miss = `no enclosing code item at line ${hit.line}`;
                  if (error.message === miss ||
                      error.message === miss + " Candidates are nearby code items, not verified enclosures.")
                    contextOnly.push(hit.line);
                }
                if (contextOnly.length) {
                  entry.context_only_lines = contextOnly;
                  selectionComplete = errors.length === contextOnly.length &&
                    !source.selector_errors_omitted && !source.selector_bindings_omitted &&
                    !source.continuation && source.results?.every(row =>
                      row.complete === true && row.status === "ok" && typeof row.text === "string") &&
                    selectors.every(request => request.kind === "enclosing" ||
                      source.results.some(({ selector }) => selector.kind === "lines" &&
                        selector.start <= request.start && selector.end >= Math.min(request.end, source.total_lines)));
                }
                if (hits.some(hit => !bound.has(hit.line) && !contextOnly.includes(hit.line))) {
                  selectionComplete = false;
                }
              }
              if (!selectionComplete) reasons.push("selection_incomplete");
              truncated ||= source.continuation != null || source.results?.some(row =>
                ["selector_too_large", "aggregate_omitted"].includes(row.status) ||
                row.continuation != null) === true;
              // rg and read_file observe mutable files at different instants.
              // Bind only exact hit bytes at their original UTF-8 offsets to
              // this hash; never stamp the rg previews with an unverified hash.
              const ranges = (source.results ?? []).filter(row =>
                row.status === "ok" && typeof row.text === "string" && row.canonical_range
              ).map(row => ({ ...row.canonical_range, bytes: encoder.encode(row.text) }));
              let verified = 0;
              for (const hit of hits) {
                if (!Number.isSafeInteger(hit.start) || hit.start < 0) continue;
                const expected = encoder.encode(hit.text);
                const range = ranges.find(range => range.start <= hit.start &&
                  range.end >= hit.start + expected.length);
                if (!range) continue;
                const offset = hit.start - range.start;
                if (expected.every((byte, i) => byte === range.bytes[offset + i])) ++verified;
                else if (!reasons.includes("source_changed")) reasons.push("source_changed");
              }
              entry.matches_verified = verified;
              if (verified !== hits.length && !reasons.includes("source_changed"))
                reasons.push("match_unavailable");
            } catch (cause) {
              reasons.push("read_error");
              entry.hydration_error = { message: cause?.message ?? String(cause),
                ...(cause?.tool_failure ? { tool_failure: cause.tool_failure } : {}) };
            }
          }
          entry.hydration = { complete: reasons.length === 0, truncated, reasons,
            matches_selected: entry.source ? hits.length : 0,
            matches_omitted: entry.count - (entry.source ? hits.length : 0) };
        };
        const selected = new Set();
        for (const entry of order) {
          if (selected.size >= max_hydrated_files) break;
          if (!entry.binary && entry.path && hydrationHits.get(entry)?.length) selected.add(entry);
        }
        hydration.files_read = selected.size;
        // All started native calls settle before propagating an unexpected
        // processing error. Ordinary per-file read errors remain in the rows.
        // At most eight are in flight; a slot refills as soon as its read ends.
        await __codex_bounded_in_order(order, 8,
          entry => hydrateFile(entry, selected.has(entry)));
        for (const entry of order) {
          hydration.complete &&= entry.hydration.complete;
          hydration.truncated ||= entry.hydration.truncated;
        }
      }
      const previewTruncated = sorted.some(entry => entry.lines?.some(line => line.truncated));
      const delivery = { complete: !previewTruncated && (!hydration || hydration.complete),
        truncated: previewTruncated || hydration?.truncated === true,
        exact_capture_complete: true, preview_truncated: previewTruncated,
        hydration_truncated: hydration?.truncated === true };
      return {
        pattern,
        ...(count_only ? {} : { files: sorted }),
        file_count: sorted.length,
        match_count: sorted.reduce((sum, entry) => sum + entry.count, 0),
        search_complete: searchComplete,
        coverage: { complete: searchComplete, lower_bound: !searchComplete,
          scope,
          observed: { files_searched: filesSearched, matching_files: sorted.length,
            file_paths: "matching_files_only; nonmatching_and_inaccessible_paths_not_enumerated",
            complete: searchComplete },
          scope_exhausted: scopeExhausted, result_limit_hit: capped, read_errors: readErrors,
          reasons: [ ...(readErrors.present ? ["search_error"] : []), ...(capped ? ["line_limit"] : []),
            ...(!validSummary ? [summary === undefined ? "missing_summary" : "invalid_summary"] : []),
            ...(filesSearched === 0 ? ["no_files_searched"] : []),
            ...(unparsed ? ["unrepresentable_output"] : []), ...(binary ? ["binary"] : []) ] },
        semantics: { ...semantics, ...(counts ? {
            overlapping, cross_pattern_overlaps: "independent",
            occurrences: "sum_per_pattern", matching_lines: "union", matching_files: "union" } : {}) },
        ...(counts ? { counts, pattern_counts } : {}),
        delivery,
        complete: searchComplete && (!hydration || hydration.complete),
        ...(hydration ? { hydration,
          truncated: capped || hydration.truncated } : {}),
        ...(errors.length ? { errors: errors.slice(0, 20) } : {}),
        // The host's advisory for this search, such as existing paths near a
        // guessed one that rg could not open. Dropping it cost another search.
        ...(typeof result.repair === "string" && result.repair
          ? { hint: result.repair }
          : {}),
      };
    }),
  });

  // Use before closing a plan or printing a deliverable. A failed guard is
  // a script error for the next cell, never text eligible for final delivery.
  Object.defineProperty(globalThis, "require_checks", {
    value: function require_checks(checks) {
      checked = false;
      const rows = checks && typeof checks === "object" && !Array.isArray(checks)
        ? Object.entries(checks) : [];
      if (!rows.length) throw new TypeError("expected named verification checks");
      const failed = rows.filter(([, value]) => value !== true).map(([name]) => name);
      if (failed.length) throw new Error("Verification not established: " + JSON.stringify(failed));
      checked = true;
    },
  });

  // Send once, then EOF on that same pipe. On uncertainty stop with every
  // observed effect; never replay input, substitute a handle or relaunch.
  Object.defineProperty(globalThis, "finish_stdin", {
    value: async function finish_stdin(launch, chars) {
      const caps = launch?.session_capabilities;
      if (typeof chars !== "string" || !chars.isWellFormed() ||
          launch?.execution_state !== "running" || launch.error != null ||
          launch.tool_failure != null || !Number.isSafeInteger(launch.session_id) ||
          !caps?.stdin || !caps.close_stdin || typeof caps.incarnation !== "string" || !caps.incarnation)
        throw new TypeError("expected an owned running stdin pipe and well-formed UTF-8 text");
      const write = processInteraction();
      const handle = { session_id: launch.session_id, incarnation: caps.incarnation };
      const evidence = { launch };
      try {
        let sent = null;
        if (chars.length !== 0) {
          sent = evidence.sent = await write({ ...handle, chars, acknowledge_only: true, yield_time_ms: 250 });
          if (sent?.execution_state !== "running" || sent.error != null || sent.tool_failure != null ||
              sent.session_id !== handle.session_id || sent.session_capabilities?.incarnation !== handle.incarnation ||
              sent.session_capabilities.close_stdin !== true)
            throw new Error("input did not return the same running, closable pipe");
        }
        const eof = evidence.eof = await write({ ...handle, close_stdin: true, yield_time_ms: 1000 });
        if (eof?.session_id != null && (eof.session_id !== handle.session_id ||
            eof.session_capabilities?.incarnation !== handle.incarnation))
          throw new Error("EOF returned a different owner");
        // Earlier interactions may already have drained output. Include those
        // receipts in order without polling them again.
        const collection = await collectCommand(eof, undefined, sent === null ? [launch] : [launch, sent]);
        return { sent, eof, collection, terminal: collection.terminal };
      } catch (cause) {
        throw Object.assign(new Error("stdin exchange incomplete: " + cause.message, { cause }),
          { evidence: { ...evidence, failure: cause.evidence ?? cause.tool_failure ?? cause } });
      }
    },
  });

  // Keep native observations short enough to renew before the cell idle
  // handoff. Only an unattended collector owns the longer wall-clock budget.
  const commandWindowMs = 300_000;
  const unattendedCollectionMs = 60 * 60 * 1000;
  async function collectCommand(
      initial,
      { max_observations = 256, max_wait_ms, max_bytes = 4 * 1024 * 1024,
        on_progress, expected_exit_code, recover_streams = false } = {},
      prior = [],
    ) {
      try {
        integer(max_observations, 1, 1024, "max_observations");
        if (max_wait_ms !== undefined)
          integer(max_wait_ms, 5_000, commandWindowMs, "max_wait_ms");
        max_bytes = capped(max_bytes, 4 * 1024 * 1024);
        integer(max_bytes, 1, 4 * 1024 * 1024, "max_bytes");
        if (typeof recover_streams !== "boolean")
          throw new TypeError("recover_streams must be a boolean");
        if (expected_exit_code !== undefined)
          integer(expected_exit_code, -2147483648, 4294967295, "expected_exit_code");
        // This is an evidence-collection bound, not a display budget. Keep room
        // for one native receipt when callers request a smaller positive limit.
        max_bytes = Math.max(65536, max_bytes);
        if (on_progress !== undefined && typeof on_progress !== "function")
          throw new TypeError("on_progress must be a function");
      } catch (error) {
        // The producer may already be running. A bad collection option must
        // not erase the caller's only receipt or invite a second launch.
        error.evidence = { success: false, terminal: initial, observations: [initial] };
        throw error;
      }
      // Capture the host's steady clock for this observation chain. Wall-clock
      // corrections must not lengthen the budget or invalidate a live handle.
      const now = globalThis.__codex_monotonic_now;
      const started = now();
      const deadline = started + (max_wait_ms ?? commandWindowMs);
      const unattendedDeadline = started + unattendedCollectionMs;
      let unattended = max_wait_ms === undefined;
      const observations = [];
      const streamParts = [[], []], streamEnds = [0, 0];
      let streamsExact = true, streamsObserved = false;
      // The evidence budget counts the unique observation representation.
      // Preserve the public terminal alias in JSON/storage; serializing both
      // fields can be larger than this explicitly scoped retained-byte budget.
      let observationBytes = 0;
      const evidenceFramingBytes = bytes('{"observations":[]}');
      let nextPrior = 0;
      let current = prior[0] ?? initial;
      let session;
      let incarnation;
      const reject = (message, evidence, code = "failed", cause) => {
        const error = new Error(message);
        // Collection failed, not necessarily the process. Keep the handle and
        // terminal facts but never admit this wrapper as a successful dependency.
        evidence.success = false;
        evidence.ok = false;
        // A collected terminal is this list's last observation; print it once.
        // This aliases display only: success stays false, the evidence whole.
        registerCommandEvidence(evidence, true);
        error.evidence = evidence;
        const inherited = cause?.tool_failure ?? current?.tool_failure;
        const handles = [...(inherited?.live_operations ?? [])];
        if (Number.isInteger(current?.session_id) &&
            current.session_capabilities?.polling === true &&
            typeof current.session_capabilities.incarnation === "string") {
          const arguments_ = { session_id: current.session_id,
            incarnation: current.session_capabilities.incarnation, chars: "" };
          if (!handles.some(handle => handle.tool === "manage_process" &&
              handle.arguments?.operation === "interact" &&
              handle.arguments.arguments?.session_id === arguments_.session_id &&
              handle.arguments.arguments?.incarnation === arguments_.incarnation))
            handles.push({ tool: "manage_process",
              arguments: { operation: "interact", arguments: arguments_ } });
        }
        error.tool_failure = {
          ...inherited,
          code: inherited?.code ?? code,
          message,
          execution_state: inherited?.execution_state ?? (
            !cause && current?.execution_state === "exited" && current?.process_exited === true
              ? "completed" : "unknown"),
          effects: inherited?.effects ?? "unknown",
          retry_safe: false,
          live_operations: handles,
          safe_next_actions: [...(inherited?.safe_next_actions ?? []),
            "A wait ending does not establish process termination. Preserve the evidence and resume only an owner-issued live handle; do not relaunch the command."],
          details: { ...inherited?.details,
            last_observation: { execution_state: current?.execution_state ?? "unknown",
              process_exited: current?.process_exited ?? null,
              exit_code: current?.exit_code ?? null } },
        };
        throw error;
      };
      // Only launch and previously published packets can have external aliases.
      let queued;
      try {
        queued = arrayMap([...prior, initial], copy => copyCommandPacket(copy));
        current = queued[nextPrior++];
      } catch (cause) {
        // Do not read untrusted fields from a packet that failed the plain-data
        // check. Retain the caller's exact object without invoking accessors.
        const error = new Error("could not snapshot the command receipt; inspect the retained receipt before resuming", { cause });
        error.evidence = { success: false, terminal: current, observations: [current] };
        throw error;
      }
      while (true) {
        arrayPush(observations, current);
        const evidence = { terminal: current, observations };
        // Keep the exact exit-code alias. The command evidence owner attaches
        // the lazy joined display output when settling or rejecting collection.
        defineProperty(evidence, "exit_code", {
          value: current?.exit_code, configurable: true, enumerable: true,
        });
        // Concatenate only attributed, contiguous producer bytes. Equal text
        // at later offsets is new output; gaps/unknown slices never certify a
        // complete stream. The terminal receipt itself remains a delta.
        if (current?.stream_chunks_complete === true && Array.isArray(current.stream_ranges) &&
            current.stream_ranges.length === 2) {
          for (const [index, field] of ["stdout", "stderr"].entries()) {
            const range = current.stream_ranges[index], value = current[field];
            if (typeof value !== "string" || !Number.isSafeInteger(range?.start) ||
                !Number.isSafeInteger(range?.end) || range.start !== streamEnds[index] ||
                range.end < range.start || bytes(value) !== range.end - range.start) {
              streamsExact = false;
            } else {
              streamParts[index].push(value);
              streamEnds[index] = range.end;
            }
          }
          streamsObserved = true;
        } else if (current?.stream_ranges?.some(range => range.end !== range.start) || current?.output) {
          streamsExact = false;
        }
        if (current?.execution_state === "exited" && current?.process_exited === true && current.session_id == null) {
          if (current.completion_recovered === true) {
            // After a handle retires, the command ledger may still own both
            // whole streams. They replace the earlier observations; they
            // cannot be appended as a delta or inferred from durable history.
            if (current.output_drained === true && current.streams_complete === true &&
                current.stream_chunks_complete === true && Array.isArray(current.stream_ranges) &&
                current.stream_ranges.length === 2 &&
                arrayEvery(["stdout", "stderr"], (field, index) =>
                  typeof current[field] === "string" && current.stream_ranges[index]?.start === 0 &&
                  current.stream_ranges[index]?.end === bytes(current[field]))) {
              evidence.stdout = current.stdout;
              evidence.stderr = current.stderr;
              evidence.streams_complete = true;
              evidence.stream_chunks_complete = true;
              evidence.stream_ranges = current.stream_ranges;
            }
          } else if (current.output_drained === true && streamsExact && streamsObserved) {
            evidence.stdout = streamParts[0].join("");
            evidence.stderr = streamParts[1].join("");
            evidence.streams_complete = true;
            evidence.stream_chunks_complete = true;
            evidence.stream_ranges = streamEnds.map(end => ({ start: 0, end }));
          } else if (current.streams_complete === true && typeof current.stdout === "string" && typeof current.stderr === "string") {
            // Compatibility with hosts whose terminal receipt owns both whole
            // streams, rather than independent per-receipt ranges.
            evidence.stdout = current.stdout;
            evidence.stderr = current.stderr;
            evidence.streams_complete = true;
          }
        }
        let retainedBytes;
        try {
          if (!stableCommandJSON()) throw new TypeError("command serialization intrinsics changed");
          const serialized = nativeStringify(current, (_key, value) =>
            typeof value === "bigint" ? bigintToString.call(value) : value);
          observationBytes += (serialized === undefined ? 4 : bytes(serialized)) +
            (observations.length > 1 ? 1 : 0);
          retainedBytes = observationBytes + evidenceFramingBytes;
        } catch (cause) {
          reject("could not account for command evidence; retain and resume only the owner handle",
            evidence, "failed", cause);
        }
        if (
          !current ||
          current.error != null ||
          (current.pending_deferred_completions != null &&
            (!Array.isArray(current.pending_deferred_completions) ||
              current.pending_deferred_completions.length))
        ) {
          reject("command needs a decision", evidence);
        }
        // Reuse is settled evidence, not a process observation. Preserve the
        // native receipt and do not register it as a completed command.
        if (prior.length === 0 && observations.length === 1 &&
            current.compilation_evidence_reused === true && current.status === "reused" &&
            current.dependency_coverage === "complete" && current.did_run === false &&
            current.execution_state === "not_started" && current.process_exited === false &&
            current.exit_code === null && current.session_id == null &&
            current.tool_failure == null && current.success !== false &&
            current.original_evidence?.exit_code === 0 &&
            typeof current.original_evidence.call_id === "string" &&
            current.original_evidence.call_id.length > 0) {
          if (expected_exit_code !== undefined)
            reject("reused compilation evidence cannot satisfy an expected exit code; no command ran", evidence);
          if (recover_streams)
            reject("reused compilation evidence cannot recover command streams; no command ran", evidence);
          if (retainedBytes > max_bytes)
            reject("reused compilation evidence exceeded the byte limit; retain the original receipt", evidence);
          return current;
        }
        if (current.completion_recovered === true && current.success !== true) {
          reject("retained command outcome is failed or unresolved; reuse its provenance and output reference, not a dead handle", evidence,
            current.success === false ? "failed" : "uncertain_effects");
        }
        const exited =
          current.process_exited === true ||
          current.execution_state === "exited";
        if (exited) {
          if (
            current.process_exited !== true ||
            current.execution_state !== "exited"
          ) {
            reject("inconsistent command exit state", evidence);
          }
          // An exited process can still own unread output. Drain its authorized
          // handle before interpreting the final exit code, including failures.
          if (current.session_id == null) {
            // An explicit exit contract settles collection, not native success.
            // Keep observation-only, recovered and cancelled outcomes separate.
            const shutdownConfirmed = current.session_capabilities?.shutdown === "shutdown_confirmed";
            const accepted = expected_exit_code === undefined
              ? current.exit_code === 0 || (current.exit_code === 1 && (current.search_no_match === true ||
                (current.outcome === "differences_found" && current.success === true && current.output_drained === true))) || shutdownConfirmed
              : current.exit_code === expected_exit_code && current.output_drained === true &&
                current.status_only !== true && current.completion_recovered !== true &&
                current.tool_failure == null && !shutdownConfirmed;
            if (accepted) {
              if (recover_streams && (current.status_only === true ||
                  shutdownConfirmed || current.output_drained !== true || evidence.streams_complete !== true))
                reject("exact separate command streams are unavailable from the closed owner; retain these observations, do not restart the command", evidence);
              if (retainedBytes > max_bytes)
                reject("command settled but its completed evidence exceeded the byte limit; retain these observations, do not restart the command", evidence);
              evidence.ok = current.exit_code === 0 && current.output_drained === true &&
                current.success !== false && !shutdownConfirmed && current.status_only !== true &&
                current.tool_failure == null && current.error == null;
              evidence.success = current.success ?? evidence.ok;
              if (current.outcome) evidence.outcome = current.outcome;
              registerCommandEvidence(evidence, true);
              return evidence;
            }
            reject(
              (expected_exit_code === undefined ? "command did not succeed" : `command did not settle with expected exit code ${expected_exit_code}`) +
                ` (exit_code=${current.exit_code ?? "unknown"}, ` +
                `execution_state=${current.execution_state ?? "unknown"}, ` +
                `process_exited=${current.process_exited ?? "unknown"})`,
              evidence,
            );
          }
        }
        if (
          (!exited && current.execution_state !== "running") ||
          !Number.isInteger(current.session_id) ||
          current.session_id < 0 ||
          current.session_capabilities?.polling !== true ||
          typeof current.session_capabilities?.incarnation !== "string" ||
          !current.session_capabilities.incarnation ||
          (session !== undefined &&
            (current.session_id !== session ||
              current.session_capabilities.incarnation !== incarnation))
        ) {
          reject("missing or changed live command handle", evidence);
        }
        if (retainedBytes >= max_bytes)
          reject("command evidence byte limit reached; retain these observations and resume only the retained handle", evidence);
        // A writable pipe, TTY, ambiguous capability or shutdown is not an
        // unattended wait. Never extend a short or explicit collection later,
        // even if a subsequent receipt reports closed input.
        const caps = current.session_capabilities;
        if (!exited && (current.tool_failure != null || caps.shutdown === "shutdown_uncertain"))
          reject("command needs a decision", evidence);
        // Preserve the original bounded shutdown path. An exited owner may
        // still have unread bytes, including a nonzero exit's final output.
        if (!exited)
          unattended = unattended && caps.stdin === false && caps.close_stdin === true &&
            caps.shutdown == null && caps.observation?.termination_requested !== true;
        session = current.session_id;
        incarnation = current.session_capabilities.incarnation;
        // Stop with the exact observations and live handle before consuming
        // another packet. The caller can page/retain these bytes and resume the
        // same command; a successful process is never restarted or silently
        // stripped of its earlier output to fit text()/store().
        // Silence is not failure. The owner's no-output notice stays in this
        // observation, so keep waiting on the same handle; a process that stays
        // silent stops at the wait budget with that silence named.
        const silent =
          !exited &&
          current.session_capabilities.observation?.reason ===
            "no_output_observed";
        if (observations.length >= max_observations)
          reject("command observation limit reached", evidence);
        try {
          if (nextPrior < queued.length) {
            current = queued[nextPrior++];
            continue;
          }
          if (on_progress && (await on_progress(copyCommandPacket(current))) !== true)
            reject("command progress needs review", evidence);
          // Renew only the observation window. The monotonic deadline, byte
          // and observation limits, owner, and exact stream cursors span them all.
          const remaining = Math.min(commandWindowMs,
            Math.floor((unattended ? unattendedDeadline : deadline) - now()));
          if (remaining <= 0) {
            // Record the expired collection budget with the native owner.
            // This acknowledgement does not poll, drain, or touch the process.
            try {
              const acknowledgement = await processInteraction()({
                session_id: session,
                incarnation,
                status_only: true,
                __codex_record_build_wait_timeout: true,
              }, { timeout_ms: 2_000 });
              if (acknowledgement?.build_wait_timeout_recorded === true)
                evidence.managed_build_wait_timeout_recorded = true;
            } catch (cause) {
              // Keep the real timeout and the original observations even if
              // the owner could not acknowledge the guard.
              evidence.wait_timeout_acknowledgement_error = cause?.tool_failure ?? String(cause);
            }
            reject(
              silent
                ? "command wait budget reached with no output observed; inspect and resume the retained handle"
                : "command wait budget reached; inspect and resume the retained handle",
              evidence, "timed_out",
            );
          }
          // The nested deadline caps observation even when the native interact operation
          // floors the requested yield at five seconds. Reserve both the
          // manager's OUTPUT_FINALIZATION_RESERVE and NESTED_POLL_MARGIN;
          // otherwise the final 250 ms repeatedly issue zero-duration polls.
          const returnMarginMs = 250 + 2_000;
          // Keep the owner attached; a passive wait or a race could lose it.
          current = await processInteraction()({
            session_id: session,
            incarnation,
            wait_for_output: false,
            yield_time_ms: remaining,
            ...(recover_streams ? { recover_streams: true } : {}),
          }, { timeout_ms: remaining + returnMarginMs });
        } catch (cause) {
          if (cause?.evidence === evidence) throw cause;
          evidence.cause = cause;
          reject(
            "command observation failed; resume only the retained handle",
            evidence, "failed", cause,
          );
        }
      }
  }

  // Own a single noninteractive launch through terminal collection. Leave
  // interactive input, readiness-driven work and explicitly split lifecycles
  // on their existing exec_command or manage_process/interact handles.
  Object.defineProperty(globalThis, "run_command", {
    value: async function run_command(args) {
      if (!args || typeof args !== "object" || nativeIsArray(args))
        throw new TypeError("run_command requires exec_command arguments");
      const launch = { ...args };
      if (launch.pipe_stdin === true || launch.tty === true)
        throw new TypeError("run_command requires a noninteractive command; use exec_command for stdin or a TTY");
      return collectCommand(await capability("exec_command")(launch));
    },
  });

  Object.defineProperty(globalThis, "await_command", {
    value: async function await_command(initial, options) {
      return collectCommand(initial, options);
    },
  });
})();
