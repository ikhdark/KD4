// Mechanical continuations only. These helpers use normal nested-tool dispatch;
// they do not grant permissions, retry effects, or establish semantic completion.
function capability(name) {
  const tool = resolveNativeTool(name);
  if (typeof tool !== "function")
    throw new TypeError(`required native tool unavailable: ${name}`);
  return tool;
}

// JSON text of caller data that a helper parses again. Parsing would round a BigInt, so refuse it.
function reparsedJson(value) {
  return JSON.stringify(value, (_key, item) => {
    if (typeof item === "bigint") throw new TypeError("a BigInt cannot be copied through JSON without rounding");
    return item;
  });
}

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
  const ownDescriptor = Object.getOwnPropertyDescriptor;
  const nativeIsArray = Array.isArray;
  const arrayPush = Function.prototype.call.bind(Array.prototype.push);
  const arrayMap = Function.prototype.call.bind(Array.prototype.map);
  const arrayEvery = Function.prototype.call.bind(Array.prototype.every);
  const defineProperty = Object.defineProperty;
  const nativeJSON = JSON;
  const nativeStringify = JSON.stringify;
  const isLineWindow = (kind, start, end) => kind === "lines" &&
    Number.isSafeInteger(start) && Number.isSafeInteger(end) && start > 0 && end >= start;

  // Private to this bootstrap. Capture intrinsics before any caller code runs.
  const common = {
    fail, integer, capped, bytes, capability, isLineWindow, ownDescriptor, nativeIsArray,
    arrayPush, arrayMap, arrayEvery, defineProperty, nativeJSON, nativeStringify,
  };
  const packets = createCommandPackets(common);
  installGuardedLine(common);
  installOutputRecovery(common);
  const {exactLineSpan, restoreLineWindows} = installSourceLines(common);
  installOutputSelection(common, restoreLineWindows);
  installRecoveryDirectory(common);
  installEditEvidence(common, restoreLineWindows);
  installStructuredReads(common);
  installFileReads(common, restoreLineWindows);
  installSourceBatch(common, exactLineSpan);
  installSourceView(common);

  // A checked final status attests completion of the checklist's own input.
  // Omission and undefined use this private default. Even [] is an explicit choice.
  const omittedResolveIds = Object.freeze([]);
  let checked = false;
  const stepStatuses = Object.freeze(Object.values(StepStatus));
  Object.defineProperty(globalThis, "set_plan_status", {
    value: async function set_plan_status(prior, updates, resolve = omittedResolveIds, { compact = true } = {}) {
      if (typeof prior?.revision !== "string" || !/^[a-f0-9]{64}$/.test(prior.revision) ||
          !Array.isArray(updates) || !Array.isArray(resolve) || (!updates.length && !resolve.length))
        throw new TypeError("expected a prior plan receipt and status pairs or explicit resolution IDs");
      const set = updates.map(pair => {
        if (!Array.isArray(pair) || pair.length !== 2 || !Number.isSafeInteger(pair[0]) ||
            pair[0] < 0 || !stepStatuses.includes(pair[1]))
          throw new TypeError("expected [index,status] pairs");
        return {index: pair[0], status: pair[1]};
      });
      const armed = checked;
      checked = false;
      const closing = armed && resolve === omittedResolveIds && set.every(row => row.status === StepStatus.Completed);
      return capability("update_plan")({expected_revision: prior.revision,
        ...(set.length && {set}),
        ...(resolve.length && {resolve}),
        ...(compact === true && {receipt: closing ? "checked_status_v1" : "status_v1"})});
    },
  });

  // The caller certifies the outgoing step. Send both statuses in one CAS
  // update so the plan never observes two in-progress steps.
  Object.defineProperty(globalThis, "advance_plan_step", {
    value: async function advance_plan_step(prior, completed, next) {
      if (completed === next) throw new TypeError("expected distinct outgoing and incoming step indexes");
      return globalThis.set_plan_status(prior, [[completed, StepStatus.Completed], [next, StepStatus.InProgress]]);
    },
  });

  installSearchFiles(common);

  const checkedValue = value => {
    if (value === null || value === undefined || value === false) return String(value);
    if (nativeIsArray(value)) return `array(${value.length})`;
    if (typeof value === "number" || typeof value === "bigint") return `${typeof value} ${value}`;
    if (typeof value !== "string") return typeof value;
    return value.length <= 40 ? `string ${nativeStringify(value)}` : `string of ${value.length} characters`;
  };
  // Use before closing a plan or printing a deliverable. A failed guard is
  // a script error for the next cell, never text eligible for final delivery.
  Object.defineProperty(globalThis, "require_checks", {
    value: function require_checks(checks) {
      checked = false;
      const rows = checks && typeof checks === "object" && !Array.isArray(checks)
        ? Object.entries(checks) : [];
      if (!rows.length) throw new TypeError("expected named verification checks");
      const failed = rows.filter(([, value]) => value !== true);
      if (failed.length) {
        // Show what each check received, never the text or structure behind it.
        fail("Verification not established: " + failed.map(([name, value]) => `${name} is ${checkedValue(value)}`).join(", "), {
          kind: VerificationChecks, passed: rows.length - failed.length,
        });
      }
      checked = true;
    },
  });

  const missingAnswer = "final_answer needs a nonempty answer string and successful require_checks in this cell";
  Object.defineProperty(globalThis, "final_answer", {
    value: function final_answer(answer, checks) {
      if (checks !== undefined) globalThis.require_checks(checks);
      if (!checked || typeof answer !== "string" || !answer.trim()) throw new TypeError(missingAnswer);
      checked = false;
      emitAnswer(answer);
    },
  });

  installCommandCollection(common, packets);
})();
