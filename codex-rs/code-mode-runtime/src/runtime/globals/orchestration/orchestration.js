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
    fail, integer, capped, bytes: utf8Length, capability, isLineWindow, ownDescriptor, nativeIsArray,
    arrayPush, arrayMap, arrayEvery, defineProperty, nativeJSON, nativeStringify,
  };
  installPrinting(common);
  installKeyList(common);
  const packets = createCommandPackets(common);
  installOutputRecovery(common);
  const {exactLineSpan, restoreLineWindows} = installSourceLines(common);
  installOutputSelection(common);
  installRecoveryDirectory(common);
  installFileReads(common, restoreLineWindows);
  installSourceBatch(common, exactLineSpan);
  installSourceView(common);

  const stepStatuses = Object.freeze(Object.values(StepStatus));
  Object.defineProperty(globalThis, "set_plan_status", {
    // A prior result in front is from earlier versions. It still shows which rows an index means.
    value: async function set_plan_status(...given) {
      const prior = Array.isArray(given[0]) ? undefined : given.shift();
      const updates = given[0];
      if (!Array.isArray(updates) || !updates.length)
        throw new TypeError("expected [index,status] pairs, or [index,\"blocked\",reason]");
      const set = updates.map(pair => {
        const blocks = Array.isArray(pair) && pair[1] === StepBlock.Blocked;
        if (!Array.isArray(pair) || pair.length !== (blocks ? 3 : 2) || !Number.isSafeInteger(pair[0]) ||
            pair[0] < 0 || !(blocks ? typeof pair[2] === "string" : stepStatuses.includes(pair[1])))
          throw new TypeError("expected [index,status] pairs, or [index,\"blocked\",reason]");
        return {index: pair[0], status: pair[1], ...(blocks && {reason: pair[2]})};
      });
      return capability("update_plan")({set,
        ...(typeof prior?.revision === "string" && {expected_revision: prior.revision})});
    },
  });

  // The caller certifies the outgoing step.
  Object.defineProperty(globalThis, "advance_plan_step", {
    value: async function advance_plan_step(...given) {
      const prior = typeof given[0] === "number" ? undefined : given.shift();
      const [completed, next] = given;
      if (completed === next) throw new TypeError("expected distinct outgoing and incoming step indexes");
      return globalThis.set_plan_status(prior, [[completed, StepStatus.Completed], [next, StepStatus.InProgress]]);
    },
  });

  installSearchFiles(common);

  let checked = false;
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
      printing.answered();
      emitAnswer(answer);
    },
  });

  installCommandCollection(common, packets);
})();
