// Within a read-only wave, group unnamed requests by exact message bytes.
// Named producers keep their own ownership boundary. Never retry a spawn.
(() => {
  function tool(name) {
    const fn = resolve_tool(`agents.${name}`);
    if (typeof fn !== "function") throw new TypeError(`required tool unavailable: agents.${name}`);
    return fn;
  }

  const nonemptyString = value => typeof value === "string" && value.trim().length > 0;

  function nativeFailure(call) {
    const failure = (call.status === "rejected" ? call.reason : call.value)?.tool_failure;
    return failure ? { tool_failure: failure } : {};
  }

  // Keep each wave below the host's combined tool/notification callback
  // ceiling; account for other in-flight work at the native admission gate.
  const waveConcurrency = 16;
  const scheduleTimeout = globalThis.setTimeout;
  const callbackCapacity = typeof canAdmitCallback === "function" ? canAdmitCallback : null;
  let admissionPause;
  async function withCallbackSlot(run, item) {
    while (callbackCapacity && !callbackCapacity()) {
      // Share one timer across all waiters in this cell while the host is full.
      admissionPause ??= new Promise(resolve => scheduleTimeout(resolve, 10))
        .finally(() => { admissionPause = undefined; });
      await admissionPause;
    }
    // No yield between the capacity check and the native dispatch. A rejected
    // call is recorded, never attempted again by this dispatch queue.
    return run(item);
  }

  async function settleWaveCalls(items, run) {
    const results = new Array(items.length);
    let next = 0;
    async function worker() {
      while (next < items.length) {
        const i = next++;
        try {
          results[i] = { status: "fulfilled", value: await withCallbackSlot(run, items[i]) };
        } catch (reason) {
          results[i] = { status: "rejected", reason };
        }
      }
    }
    await Promise.all(Array.from({ length: Math.min(waveConcurrency, items.length) }, worker));
    return results;
  }

  Object.defineProperty(globalThis, "spawn_read_wave", {
    value: async function spawn_read_wave(requests, options = {}) {
      if (!Array.isArray(requests) || requests.length < 1 || requests.length > 256)
        throw new TypeError("spawn_read_wave requires 1–256 requests");
      // One optional worker configuration applies to the whole wave, including
      // producers shared by multiple rows. Omission keeps native agent defaults.
      const { model, reasoning_effort } = options;
      for (const [key, value] of Object.entries({ model, reasoning_effort })) {
        if (value !== undefined && !nonemptyString(value))
          throw new TypeError(`spawn_read_wave ${key} must be a nonempty string`);
      }
      const config = Object.fromEntries(Object.entries({ model, reasoning_effort })
        .filter(([, value]) => value !== undefined));
      const ids = new Set(), named = new Map(), rows = [];
      for (const row of requests) {
        const { id, producer, message } = row ?? {};
        if (typeof id !== "string" || !id.trim() || ids.has(id))
          throw new TypeError("spawn_read_wave requires distinct nonempty string IDs");
        if (typeof message !== "string" || !message.trim() ||
            (producer !== undefined && (typeof producer !== "string" || !producer.trim() ||
              (named.has(producer) && named.get(producer) !== message))))
          throw new TypeError("Conflicting or empty producer assignment");
        ids.add(id);
        if (producer !== undefined) named.set(producer, message);
        rows.push({ id, producer, message });
      }
      const automatic = new Map(), messages = new Map();
      const prefix = `read_wave_${Math.random().toString(36).slice(2)}_`;
      let suffix = 0;
      for (const row of rows) {
        if (row.producer === undefined) {
          if (!automatic.has(row.message)) {
            let name;
            do { name = prefix + suffix++; } while (named.has(name));
            automatic.set(row.message, name);
          }
          row.producer = automatic.get(row.message);
        }
        messages.set(row.producer, row.message);
        delete row.message;
      }
      const spawn = tool("spawn_agent");
      const producers = [...messages.keys()];
      const calls = await settleWaveCalls(producers, task_name =>
        spawn({ task_name, message: messages.get(task_name), ...config }));
      const admitted = [], unresolved = [];
      for (const [i, call] of calls.entries()) {
        const producer = producers[i];
        if (call.status === "fulfilled" && call.value?.assignment_id && call.value?.task_name) {
          admitted.push({ producer, target: call.value.task_name, assignment_id: call.value.assignment_id });
        } else {
          unresolved.push({ producer, outcome: call.status === "rejected"
            ? String(call.reason) : "No confirmed assignment and task name",
            ...nativeFailure(call), ...(call.status === "fulfilled" ? { response: call.value } : {}) });
        }
      }
      return { rows, admitted, unresolved };
    },
  });

  // The compact V1 payload is a worker claim, never an acceptance result.
  // Do not parse non-completed or blocked receipts as successful handoffs.
  function structuredHandoff(receipt, summary) {
    if (receipt.status !== "completed" || !Array.isArray(receipt.blockers) || receipt.blockers.length)
      return { state: "unavailable", reason: "receipt_not_completed_and_unblocked" };

    const invalid = { state: "invalid", reason: "invalid_compact_v1_handoff" };
    let payload;
    try {
      payload = JSON.parse(summary);
    } catch {
      return invalid;
    }
    const findingIds = new Set();
    if (payload?.v !== 1 || !Array.isArray(payload.findings) ||
        !Array.isArray(payload.unresolved_ids) ||
        !payload.unresolved_ids.every(nonemptyString) ||
        new Set(payload.unresolved_ids).size !== payload.unresolved_ids.length)
      return invalid;
    for (const finding of payload.findings) {
      if (!nonemptyString(finding?.id) || findingIds.has(finding.id) ||
          !nonemptyString(finding.disposition) || !nonemptyString(finding.claim) ||
          !Array.isArray(finding.evidence) || !finding.evidence.every(nonemptyString))
        return invalid;
      findingIds.add(finding.id);
    }
    return { state: "ready", findings: payload.findings, unresolved_ids: payload.unresolved_ids };
  }

  async function collect(wave, { timeout_ms, completion_mode, structured = true }, checkpointed) {
    const { rows, admitted, unresolved, receipt_lookups = [] } = wave;
    if (typeof structured !== "boolean")
      throw new TypeError("collect_read_wave structured must be a boolean");
    const mode = completion_mode ?? (checkpointed ? "ready" : "all");
    if (mode !== "all" && mode !== "any" && mode !== "ready")
      throw new TypeError('collect_read_wave completion_mode must be "all", "any", or "ready"');
    const reports = [], unavailable = [], indices = new Map();
    // A completed wait pins the attempt. Later collections retry only its
    // exact receipt lookup; an attempt that has not settled still needs a wait.
    const ready = [...receipt_lookups], left = [], retry = [];
    let pending = [], reason = null;
    if (admitted.length) {
      const wait = tool("wait_agent");
      const { completion } = await withCallbackSlot(wait, {
        targets: admitted.map(a => a.target), completion_mode: mode,
        ...(timeout_ms === undefined ? {} : { timeout_ms }),
      });
      reason = completion.reason;
      // Before attempt pinning, only the admitted target and assignment are known.
      pending = completion.pending ?? admitted.filter(a => completion.unresolved_targets?.includes(a.target))
        .map(a => ({ agent_path: a.target, assignment_id: a.assignment_id }));
      const attempts = new Map(completion.outcomes.map(o => [o.assignment_id, o.attempt_id]));
      for (const admission of admitted) {
        const attempt_id = attempts.get(admission.assignment_id);
        if (attempt_id) ready.push({ ...admission, attempt_id });
        else left.push(admission);
      }
    }
    if (ready.length) {
      const lookup = resolve_tool("agents.get_agent_task");
      const reads = await settleWaveCalls(ready, ({ assignment_id, attempt_id }) => {
        if (typeof lookup !== "function") throw new TypeError("required tool unavailable: agents.get_agent_task");
        return lookup({ assignment_id, attempt_id, ...(structured ? {} : { compact_handoff: false }) });
      });
      for (const [i, read] of reads.entries()) {
        const pin = ready[i], { producer, assignment_id, attempt_id } = pin;
        const receipt = read.status === "fulfilled" ? read.value?.receipt : null;
        const compact = receipt && read.value.compact_handoff;
        // The native compact view omits receipt.summary but carries the
        // parsed V1 payload. The ordinary view still returns the exact text.
        const summary = typeof receipt?.summary === "string" ? receipt.summary
          : compact?.v === 1 ? JSON.stringify(compact) : undefined;
        if (receipt?.assignment_id === assignment_id && receipt.attempt_id === attempt_id &&
            nonemptyString(receipt.status) && summary !== undefined) {
          indices.set(producer, reports.length);
          reports.push({
            producer, assignment_id, attempt_id, status: receipt.status, summary,
            ...(structured ? { handoff: structuredHandoff(receipt, summary) } : {}),
          });
        } else {
          retry.push(pin);
          unavailable.push({ producer, assignment_id, attempt_id, outcome: read.status === "rejected"
            ? String(read.reason) : "Exact terminal receipt unavailable", ...nativeFailure(read) });
        }
      }
    }
    const collected = {
      results: rows.map(({ id, producer }) => ({ id, producer, report_index: indices.get(producer) ?? null })),
      reports, unresolved, unavailable, pending, reason,
    };
    // Keep a resumable wave after either a partial wait or a failed exact lookup.
    if (mode !== "all" || checkpointed || left.length || retry.length) {
      const names = new Set([...left, ...retry].map(a => a.producer));
      collected.remaining = {
        rows: rows.filter(row => names.has(row.producer)), admitted: left, unresolved: [],
        ...(retry.length ? { receipt_lookups: retry } : {}),
      };
    }
    return collected;
  }

  // Keep the original request mapping and the moving frontier in one cell-store
  // record. A failed or stale cell cannot commit claims without its frontier.
  function checkpoint(key, wave, { findings_by_request, dispositions } = {}) {
    if (!nonemptyString(key) || load(key) !== undefined)
      throw new TypeError("read-wave checkpoint requires a new nonempty store key");
    if (!findings_by_request || typeof findings_by_request !== "object" || Array.isArray(findings_by_request) ||
        !Array.isArray(dispositions) || !dispositions.length || !dispositions.every(nonemptyString) ||
        new Set(dispositions).size !== dispositions.length)
      throw new TypeError("read-wave checkpoint requires finding IDs by request and distinct dispositions");

    const { rows, admitted, unresolved, receipt_lookups } = wave;
    const scope = new Map();
    if (rows.length !== Object.keys(findings_by_request).length)
      throw new TypeError("declare finding IDs for exactly the wave's request IDs");
    for (const { id, producer } of rows) {
      const ids = Object.hasOwn(findings_by_request, id) && findings_by_request[id];
      if (!Array.isArray(ids) || !ids.every(nonemptyString) || new Set(ids).size !== ids.length)
        throw new TypeError("declare distinct finding IDs for request " + id);
      // An alias shares this producer's receipt, not a second occurrence.
      if (!scope.has(producer)) scope.set(producer, new Set());
      for (const finding of ids) scope.get(producer).add(finding);
    }
    store(key, {
      kind: "read_wave_checkpoint_v1", rows, admitted, findings_by_request, dispositions,
      scope: Object.fromEntries([...scope].map(([producer, ids]) => [producer, [...ids]])),
      unresolved, remaining: { rows, admitted, unresolved: [], ...(receipt_lookups ? { receipt_lookups } : {}) },
      findings: {}, issues: {},
    });
  }

  function applyClaims(state, batch) {
    const changes = [], issues = [];
    for (const row of batch.unavailable) {
      const { producer } = row;
      issues.push([producer, {
        ...row, state: "receipt_unavailable", unresolved_ids: state.scope[producer],
      }]);
    }
    for (const report of batch.reports) {
      const { producer, assignment_id, attempt_id, handoff, status } = report;
      const identity = { assignment_id, attempt_id };
      const assigned = state.scope[producer];
      if (handoff.state !== "ready") {
        issues.push([producer, { ...identity, state: handoff.state, status, unresolved_ids: assigned }]);
        continue;
      }

      const allowed = new Set(assigned), represented = new Set(handoff.unresolved_ids);
      const rejected = handoff.unresolved_ids.filter(id => !allowed.has(id))
        .map(id => ({ id, reason: "unassigned_unresolved_id" }));
      for (const finding of handoff.findings) {
        const { id, disposition, claim, evidence } = finding;
        represented.add(id);
        if (!allowed.has(id)) {
          rejected.push({ id, reason: "unassigned_id" });
        } else if (!state.dispositions.includes(disposition)) {
          rejected.push({ id, reason: "unknown_disposition" });
        } else if (Object.hasOwn(state.findings, id)) {
          // Keep the first claim and the competing claim's exact recovery IDs.
          // Even an identical claim from another producer is not an overwrite.
          rejected.push({ id, reason: "claim_already_recorded" });
        } else {
          const value = { disposition, claim, evidence, ...identity };
          Object.defineProperty(state.findings, id, { value, enumerable: true });
          changes.push(id);
        }
      }
      const omitted_ids = assigned.filter(id => !represented.has(id));
      const unresolved_ids = [...new Set([
        ...handoff.unresolved_ids, ...omitted_ids, ...rejected.map(row => row.id),
      ])];
      if (unresolved_ids.length) {
        issues.push([producer, { ...identity, state: "unresolved", unresolved_ids, omitted_ids, rejected }]);
      }
    }
    return { changes, issues: Object.fromEntries(issues) };
  }

  const activeCheckpoints = new Set();
  async function collect_read_wave(waveOrKey, options = {}) {
    if (typeof waveOrKey !== "string") return collect(waveOrKey, options, false);
    const key = waveOrKey, state = load(key);
    if (state?.kind !== "read_wave_checkpoint_v1")
      throw new TypeError("read-wave checkpoint does not exist: " + key);
    if (options.structured === false)
      throw new TypeError("read-wave checkpoints require structured reports");
    // Different cells use the store's revision guard; within a cell there
    // must also be only one collector staging an update to this key.
    if (activeCheckpoints.has(key))
      throw new TypeError("read-wave checkpoint already collecting: " + key);
    activeCheckpoints.add(key);
    try {
      const batch = await collect(state.remaining, options, true);
      const { changes, issues } = applyClaims(state, batch);
      if (state.remaining.admitted.length || state.remaining.receipt_lookups?.length) {
        const priorIssues = { ...state.issues };
        for (const { producer } of batch.reports) delete priorIssues[producer];
        store(key, {
          ...state, remaining: batch.remaining, issues: { ...priorIssues, ...issues },
        });
      }
      return { ...batch, claims_recorded: changes, issues };
    } finally {
      activeCheckpoints.delete(key);
    }
  }

  Object.defineProperty(collect_read_wave, "checkpoint", { value: checkpoint });
  Object.defineProperty(globalThis, "collect_read_wave", { value: collect_read_wave });
})();
