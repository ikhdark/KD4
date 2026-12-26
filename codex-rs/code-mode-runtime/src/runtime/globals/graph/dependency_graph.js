// Cell-local dependency execution. Tool dispatch, permissions, cancellation and
// resource admission remain owned by the normal nested-tool runtime.
// Only this factory's failed maps and pending decision handoffs carry this
// disposition. Caller-defined objects can have arbitrary node IDs and fields.
const blockedGraphValues = new WeakSet();
const postconditionFailed = "postcondition failed";
(() => {
const observeGraph = globalThis.__codex_graph_observation;
const monotonicNow = globalThis.__codex_monotonic_now;
const originalResolveTool = globalThis.resolve_tool;
const groupedWaitStatuses = Object.freeze(statuses.GroupWaitStatuses);
const GraphOutcome = Object.freeze({Success: "success", Failed: "failed", Interrupted: "interrupted"});
delete globalThis.__codex_graph_observation;
async function executeGraph(nodes, { concurrency = 4, targets } = {}, registerObservation) {
    if (!Array.isArray(nodes) || nodes.length === 0 || nodes.length > 256) {
      throw new TypeError("run_graph requires 1–256 nodes");
    }
    if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 16) {
      throw new TypeError(
        "run_graph concurrency must be an integer from 1 to 16",
      );
    }
    // Without `accept`, explicit failed tool receipts reject the prerequisite.
    // A zero exit is not enough when a command result is observation-only or
    // still has a handle to collect. Honor the command owner's typed empty
    // search result without interpreting other nonzero exits as success.
    const isCommand = (value) =>
      value !== null &&
      typeof value === "object" &&
      ["exit_code", "execution_state", "process_exited"].some(
        (key) => key in value,
      );
    const isProcessSubscription = (value) =>
      value?.subscription_closed === true && Number.isSafeInteger(value.session_id) &&
      typeof value.incarnation === "string" && typeof value.exit_status === "string";
    // A grouped wait owns observations, not command output or completion.
    const isGroupedProcessObservation = (value) =>
      (value?.mode === GroupWaitMode.All || value?.mode === GroupWaitMode.Any) &&
      groupedWaitStatuses.includes(value.status) &&
      Number.isSafeInteger(value.elapsed_ms) && value.elapsed_ms >= 0 &&
      Array.isArray(value.outcomes) && value.outcomes.length > 0 &&
      value.outcomes.every((outcome) =>
        Number.isSafeInteger(outcome?.session_id) &&
        typeof outcome.incarnation === "string" && typeof outcome.status === "string");
    const commandReceiptReady = (receipt) =>
      receipt.success !== false && !commandNeedsDecision(receipt) && receipt.tool_failure == null &&
      receipt.session_id == null && receipt.status_only !== true && receipt.output_drained !== false &&
      !shutdownConfirmed(receipt) &&
      (receipt.execution_state == null || receipt.execution_state === ExecutionState.Exited) &&
      (receipt.process_exited == null || receipt.process_exited === true) &&
      (receipt.completion_recovered !== true || receipt.success === true);
    const settledNonzero = (receipt) =>
      closedCommand(receipt) && receipt.output_drained === true && expectedNonzeroExit(receipt);
    // Read and graph batches settle independently; resolution of the batch
    // does not mean every member succeeded. Match the helpers' row shapes,
    // not arbitrary domain values that happen to have a status field.
    const isFailedBatchRow = (item) =>
      (item?.status === BatchStatus.Rejected || item?.status === BatchStatus.Skipped) &&
      Object.hasOwn(item, "reason") &&
      ((item.status === BatchStatus.Rejected && typeof item.path === "string" && item.file_complete === false) ||
        (Number.isSafeInteger(item.input_index) && item.input_index >= 0 &&
          (item.status === BatchStatus.Rejected || Array.isArray(item.blocked_by))));
    // Promise.allSettled supplies no input_index. Recognize its exact pair
    // of own fields only in a settlement array, never a lone domain status.
    const isSettlement = row =>
      ((row?.status === BatchStatus.Fulfilled && Object.hasOwn(row, "value")) ||
       (row?.status === BatchStatus.Rejected && Object.hasOwn(row, "reason"))) &&
      Object.hasOwn(row, "status") && Reflect.ownKeys(row).length === 2;
    // Judge the requested context coordinates, not just native packet delivery.
    // A clipped read can settle natively, including after live byte recovery.
    const incompleteContextRead = (result) =>
      result?.selection_complete === false && result.unchanged !== true &&
      (result.query?.detail === "preview" || result.query?.detail === "ranges") &&
      typeof result.query.path === "string" && Array.isArray(result.pages) &&
      Object.hasOwn(result, "initial");
    // Display helpers return the original owner receipt when they cannot
    // project it faithfully. Classify that receipt, not the display shell.
    const resultReceipt = (result) => {
      if (result?.success === false || result?.tool_failure != null) return result;
      if (incompleteContextRead(result)) return result.initial;
      const display = result?.base === null && Object.hasOwn(result, "observation") &&
        Object.keys(result).length === 2 ? result.observation : result;
      if (display?.kind === "unprojected" && Object.hasOwn(display, "receipt") &&
          Object.keys(display).length === 2) return display.receipt;
      // A fulfilled collect_commands or run_recipe row reports settlement,
      // including expected nonzero exits, cancellation and compilation reuse.
      if (result?.status === BatchStatus.Fulfilled && Number.isSafeInteger(result.input_index) &&
          result.input_index >= 0 && result.success !== false && result.tool_failure == null) {
        const command = result.value?.command ?? result.value;
        if (command?.compilation_evidence_reused === true ||
            (isCommand(command?.terminal) && Array.isArray(command.observations))) return command;
      }
      return result;
    };
    const resultItems = (value) => {
      if (Array.isArray(value)) return value;
      // Composite helpers retain the owner packets. Include them alongside
      // the wrapper without recursively scanning arbitrary result payloads.
      if (value && typeof value === "object") {
        if (Object.hasOwn(value, "coherent_snapshot_verified") &&
            Object.hasOwn(value, "unstaged") && Object.hasOwn(value, "staged"))
          return [value, value.unstaged, value.staged];
        if (Object.hasOwn(value, "eof") && Object.hasOwn(value, "sent") &&
            isCommand(value.collection?.terminal) && Array.isArray(value.collection.observations))
          return [value, value.collection];
        const rows = Object.getOwnPropertyDescriptor(value, "rows")?.value;
        if (Array.isArray(rows) && rows.length <= readFilePathLimit) {
          const failed = rows.find(isFailedBatchRow);
          if (failed) return [value, failed];
        }
      }
      return [value];
    };
    // read_file can deliver a successful discovery observation without
    // acquiring the source. The filename does not make it an optional input.
    const isReadSourceAbsent = (item) =>
      typeof item?.path === "string" && typeof item.environment_id === "string" &&
      ((item.read_mode === ReadMode.NotFound && item.file_complete === false && item.selection_status === SelectionStatus.Failed) ||
        (item.status === PathStatus.NotFound && item.exists === false));
    const defaultRejection = (value) => {
      let reason = postconditionFailed;
      const accepts = (result) => {
        const item = resultReceipt(result);
        if (blockedGraphValues.has(item)) return false;
        if (isReadSourceAbsent(item)) {
          reason = "required source absent (default postcondition)";
          return false;
        }
        if (incompleteContextRead(result) ||
            (item !== result && typeof item?.path === "string" &&
             typeof item.environment_id === "string" && item.complete === false &&
             item.unchanged !== true && item.delivered_selection_complete === false)) {
          reason = "incomplete source selection (default postcondition)";
          return false;
        }
        if (item?.tool_failure != null) {
          reason = "explicit tool failure (default postcondition)";
          return false;
        }
        if (item?.success === false || isFailedBatchRow(item) || isProcessSubscription(item) ||
            isGroupedProcessObservation(item) ||
            (item?.completion_recovered === true && item.success !== true) ||
            // A managed-build wait acknowledgment has no command lifecycle fields.
            (item?.status_only === true && typeof item.build_wait_timeout_recorded === "boolean") ||
            // Recovering a patch receipt does not check the current guarded bytes.
            (item?.historical_receipt === true && item.current_freshness_verified === false)) return false;
        if (!isCommand(item)) return true;
        if (!commandReceiptReady(item)) return false;
        // await_command and run_command also expose a top-level exit code, but
        // cancellation, pending work and other owner facts live on the terminal.
        const observations = item.observations;
        if (Array.isArray(observations) && observations.length > 0 && isCommand(item.terminal)) {
          const terminal = item.terminal;
          if (terminal.exit_code !== item.exit_code || !commandReceiptReady(terminal)) return false;
          if (item.exit_code === 0) return true;
          // Keep the existing owner-identity check for the typed nonzero exception.
          return terminal === observations[observations.length - 1] && settledNonzero(terminal);
        }
        return item.exit_code === 0 || settledNonzero(item);
      };
      // Settlement preserves every sibling, but is not a success condition.
      // Apply the same postconditions to the original fulfilled receipts,
      // including read/command batches, without replacing their evidence.
      let seen;
      const acceptsBatch = batch => {
        if (!Array.isArray(batch) || !batch.every(isSettlement))
          return resultItems(batch).every(accepts);
        // Nested aggregates can share the same settled group.
        if (seen?.has(batch)) return true;
        (seen ??= new Set()).add(batch);
        return batch.every(row => row.status === BatchStatus.Fulfilled &&
          accepts(row) && acceptsBatch(row.value));
      };
      return acceptsBatch(value) ? undefined : reason;
    };
    const resultsSucceeded = (value) => defaultRejection(value) === undefined;
    // Capture definitions before running callbacks. Reject the entire graph
    // before starting any effect, including errors in disconnected components.
    const graph = new Map();
    for (const node of nodes) {
      if (
        !node ||
        typeof node.id !== "string" ||
        !node.id.trim() ||
        node.id.length > 256 ||
        graph.has(node.id) ||
        typeof node.run !== "function" ||
        (node.accept !== undefined && typeof node.accept !== "function") ||
        (node.deps !== undefined && !Array.isArray(node.deps)) ||
        (node.requires !== undefined && !Array.isArray(node.requires)) ||
        (node.step_id !== undefined &&
          (typeof node.step_id !== "string" ||
            !node.step_id.trim() ||
            node.step_id.length > 256))
      ) {
        // Name the first offending node and field. The graph is rejected
        // either way, so reading the definition again starts no work.
        const id = node?.id;
        const label =
          typeof id === "string" && id.trim() && id.length <= 256
            ? ` ${JSON.stringify(id)}`
            : "";
        let problem =
          "step_id must be a nonempty string of at most 256 characters";
        if (!node) problem = "expected {id, deps?, run, accept?}";
        else if (!label)
          problem = "id must be a nonempty string of at most 256 characters";
        else if (graph.has(id)) problem = "id repeats an earlier node";
        else if (typeof node.run !== "function")
          problem = "run must be a function, async (deps) => value";
        else if (node.accept !== undefined && typeof node.accept !== "function")
          problem =
            "accept must be a function, async (value) => boolean, or omitted";
        else if (node.deps !== undefined && !Array.isArray(node.deps))
          problem = "deps must be an array of node IDs";
        else if (node.requires !== undefined && !Array.isArray(node.requires))
          problem = "requires must be an array of tool names";
        throw new TypeError(`run_graph node ${graph.size}${label}: ${problem}`);
      }
      const deps = [...(node.deps ?? [])];
      if (
        deps.some((id) => typeof id !== "string") ||
        new Set(deps).size !== deps.length
      ) {
        throw new TypeError(`invalid dependencies for ${node.id}`);
      }
      const requires = [...(node.requires ?? [])];
      if (
        requires.length > 128 ||
        requires.some((name) => typeof name !== "string" || !name.trim())
      ) {
        throw new TypeError(
          `invalid required tool capabilities for ${node.id}`,
        );
      }
      const estimated_ms = node.estimated_ms ?? 0;
      if (
        !Number.isFinite(estimated_ms) ||
        estimated_ms < 0 ||
        estimated_ms > 86_400_000
      ) {
        throw new TypeError(`invalid estimated_ms for ${node.id}`);
      }
      const resources = node.resources ?? {};
      if (
        typeof resources !== "object" ||
        Array.isArray(resources) ||
        Object.keys(resources).some((key) => key !== "read" && key !== "write")
      ) {
        throw new TypeError(`invalid resources for ${node.id}`);
      }
      const claims = {};
      for (const mode of ["read", "write"]) {
        const keys = resources[mode] ?? [];
        if (
          !Array.isArray(keys) ||
          keys.length > 128 ||
          keys.some(
            (key) => typeof key !== "string" || !key.trim() || key.length > 256,
          ) ||
          new Set(keys).size !== keys.length
        ) {
          throw new TypeError(`invalid ${mode} resources for ${node.id}`);
        }
        claims[mode] = [...keys];
      }
      if (claims.read.some((key) => claims.write.includes(key))) {
        throw new TypeError(`duplicate read/write resource for ${node.id}`);
      }
      graph.set(node.id, {
        deps,
        requires,
        run: node.run,
        accept: node.accept ?? resultsSucceeded,
        step_id: node.step_id,
        estimated_ms,
        claims,
        ordinal: graph.size,
      });
    }
    for (const [id, node] of graph) {
      const dependency = node.deps.find((dep) => dep === id || !graph.has(dep));
      if (dependency !== undefined) {
        const error = new TypeError(`missing or self dependency for ${id}`);
        error.graph_conflict = {
          kind: dependency === id ? "self_dependency" : "missing_dependency",
          node_id: id,
          dependency_id: dependency,
        };
        throw error;
      }
    }
    const visited = new Set();
    const visiting = new Set();
    function visit(id) {
      if (visiting.has(id)) {
        const path = [...visiting];
        const error = new TypeError(`dependency cycle at ${id}`);
        error.graph_conflict = { kind: "dependency_cycle", cycle: [...path.slice(path.indexOf(id)), id] };
        throw error;
      }
      if (visited.has(id)) return;
      visiting.add(id);
      for (const dep of graph.get(id).deps) visit(dep);
      visiting.delete(id);
      visited.add(id);
    }
    for (const id of graph.keys()) visit(id);

    // Selection is explicit and happens before effects, never by abandoning
    // already-started work. Validate even disconnected definitions above.
    if (
      targets !== undefined &&
      (!Array.isArray(targets) ||
        !targets.length ||
        targets.some((id) => typeof id !== "string" || !graph.has(id)) ||
        new Set(targets).size !== targets.length)
    ) {
      throw new TypeError("run_graph targets require distinct known node IDs");
    }
    const selected = new Set();
    function select(id) {
      if (selected.has(id)) return;
      selected.add(id);
      for (const dep of graph.get(id).deps) select(dep);
    }
    for (const id of targets ?? graph.keys()) select(id);
    // An explicitly excluded branch needs valid structure, not capabilities
    // that will never be dispatched. Check the entire selected closure before
    // any effect, including transitive dependencies of requested targets.
    let missingCapabilities;
    let missingCount = 0,
      diagnosticBytes = 2; // The JSON array's brackets.
    // Snapshot once when a selected requirement needs it. Compute-only graphs
    // need no catalog; later invocations still observe the current catalog.
    let capabilities, missingNames;
    for (const id of selected) {
      for (const name of graph.get(id).requires) {
        capabilities ??= new Set(ALL_TOOL_NAMES);
        if (capabilities.has(name)) continue;
        // Discovery uses presentation names; retained canonical aliases use
        // exactly the same admitted, ambiguity-aware resolver as dispatch.
        const binding = Object.getOwnPropertyDescriptor(globalThis, "resolve_tool");
        if (binding && Object.hasOwn(binding, "value") && binding.value === originalResolveTool &&
            typeof originalResolveTool === "function") {
          if (!missingNames?.has(name)) {
            if (originalResolveTool(name) !== undefined) {
              capabilities.add(name);
              continue;
            }
            (missingNames ??= new Set()).add(name);
          }
        } else if (typeof globalThis.resolve_tool === "function" &&
            globalThis.resolve_tool(name) !== undefined) {
          capabilities.add(name);
          continue;
        }
        ++missingCount;
        missingCapabilities ??= [];
        // Failure-only, bounded diagnostics. Names are exact or explicitly
        // omitted, never shortened into a different callable capability.
        // Check a cheap lower bound before allocating escaped JSON/UTF-8.
        if (missingCapabilities.length >= 64 || id.length + name.length > 4096)
          continue;
        const entry = { node_id: id, tool: name };
        const cost = new TextEncoder().encode(JSON.stringify(entry)).length +
          (missingCapabilities.length ? 1 : 0);
        if (missingCapabilities.length < 64 && diagnosticBytes + cost <= 4096) {
          missingCapabilities.push(entry);
          diagnosticBytes += cost;
        }
      }
    }
    if (missingCapabilities) {
      const error = new TypeError(
        "required tool capabilities are unavailable; no nodes started",
      );
      error.missing_capabilities = missingCapabilities;
      error.omitted_capabilities = missingCount - missingCapabilities.length;
      throw error;
    }
    // Longest remaining estimated path first. Equal estimates, including the
    // default zero, start the longer remaining dependency chain (node count)
    // first, then keep input order. Ranks affect admission, never results.
    const ranks = new Map();
    for (const id of [...visited].reverse()) {
      if (!selected.has(id)) continue;
      const node = graph.get(id);
      const rank = (ranks.get(id) ?? 0) + node.estimated_ms;
      ranks.set(id, rank);
      for (const dep of node.deps)
        ranks.set(dep, Math.max(ranks.get(dep) ?? 0, rank));
    }
    const depths = new Map();
    for (const id of [...visited].reverse()) {
      if (!selected.has(id)) continue;
      const depth = (depths.get(id) ?? 0) + 1;
      depths.set(id, depth);
      for (const dep of graph.get(id).deps)
        depths.set(dep, Math.max(depths.get(dep) ?? 0, depth));
    }
    const admissionOrder = [...graph.keys()]
      .filter((id) => selected.has(id))
      .sort(
        (a, b) =>
          ranks.get(b) - ranks.get(a) ||
          depths.get(b) - depths.get(a) ||
          graph.get(a).ordinal - graph.get(b).ordinal,
      );
    const results = Object.create(null);
    const priority = new Map(admissionOrder.map((id, i) => [id, i]));
    // Give native provenance exact names once and graph-local edge indexes.
    const observation = observeGraph?.("graph", admissionOrder,
      admissionOrder.map((id) => graph.get(id).deps.map((dep) => priority.get(dep))));
    registerObservation(observation);
    const remainingDeps = new Map(
      admissionOrder.map((id) => [id, graph.get(id).deps.length]),
    );
    const consumers = new Map(admissionOrder.map((id) => [id, []]));
    for (const id of admissionOrder) {
      for (const dep of graph.get(id).deps) consumers.get(dep).push(id);
    }
    const pending = new Set(
      admissionOrder.filter((id) => remainingDeps.get(id) === 0),
    );
    const running = new Set();
    // Bounded online experiment: preserve declared admission for resource
    // claims and track only positive-cost root service within this graph.
    const rootCosts = concurrency > 1 && typeof monotonicNow === "function" &&
      admissionOrder.every((id) => {
        const { read, write } = graph.get(id).claims;
        return !read.length && !write.length;
      })
      ? new Map(admissionOrder.flatMap((id) => {
        const { deps, estimated_ms } = graph.get(id);
        return !deps.length && estimated_ms > 0 ? [[id, estimated_ms]] : [];
      }))
      : null;
    const startedRoots = rootCosts?.size ? new Map() : null;
    const completedService = startedRoots ? new Map() : null;
    function readyInPriorityOrder() {
      const ready = [...pending].sort((a, b) => priority.get(a) - priority.get(b));
      if (!startedRoots?.size || running.size !== concurrency - 1 || ready.length < 2)
        return ready;
      const first = ready[0], cost = rootCosts.get(first);
      if (cost === undefined || consumers.get(first).length) return ready;
      const now = monotonicNow();
      const next = ready.findIndex((id, index) => {
        const { deps } = graph.get(id);
        if (!index || deps.length !== 1 || rootCosts.get(deps[0]) !== cost)
          return false;
        const sample = completedService.get(deps[0]);
        const rank = ranks.get(id);
        if (sample === undefined || rank <= 0 || rank >= Math.min(cost, sample))
          return false;
        // The still-running same-class root supplies a censored lower bound,
        // not a completed cost estimate. A 10% allowance covers launch skew
        // between the roots; it must still exceed the declared root cost.
        return [...startedRoots].some(([peer, startedAt]) =>
          rootCosts.get(peer) === cost &&
          now - startedAt > cost && now - startedAt >= sample * 0.9,
        );
      });
      if (next > 0) ready.unshift(ready.splice(next, 1)[0]);
      return ready;
    }
    let remaining = selected.size,
      wake;
    function settled(id) {
      const startedAt = startedRoots?.get(id);
      if (startedAt !== undefined) {
        startedRoots.delete(id);
        if (results[id]?.status === BatchStatus.Fulfilled)
          completedService.set(id, monotonicNow() - startedAt);
      }
      --remaining;
      for (const consumer of consumers.get(id)) {
        const count = remainingDeps.get(consumer) - 1;
        remainingDeps.set(consumer, count);
        if (count === 0) pending.add(consumer);
      }
      // One wakeup per scheduling frontier. Promise.race repeatedly attaches
      // reactions to every slow sibling and retains them until that sibling ends.
      const notify = wake;
      wake = undefined;
      if (notify) notify();
    }
    // All claims are acquired together on this JS thread. No partial leases,
    // lock-order cycles, or cross-cell authority. Normal tool gates still apply.
    const readers = new Map();
    const writers = new Set();
    function available({ claims }, rank, waitingReads, waitingWrites) {
      return (
        claims.read.every(
          (key) => !writers.has(key) && (waitingWrites.get(key) ?? -1) <= rank,
        ) &&
        claims.write.every(
          (key) =>
            !writers.has(key) &&
            !readers.has(key) &&
            (waitingReads.get(key) ?? -1) <= rank &&
            (waitingWrites.get(key) ?? -1) <= rank,
        )
      );
    }
    function acquire({ claims }) {
      if (!claims.read.length && !claims.write.length) return null;
      // Callback receivers expose normalized claims. Release the exact keys
      // acquired here even if a callback later edits or replaces those claims.
      const lease = { read: [...claims.read], write: [...claims.write] };
      for (const key of lease.read)
        readers.set(key, (readers.get(key) ?? 0) + 1);
      for (const key of lease.write) writers.add(key);
      return lease;
    }
    function release(lease) {
      if (!lease) return;
      for (const key of lease.read) {
        if (readers.get(key) === 1) readers.delete(key);
        else readers.set(key, readers.get(key) - 1);
      }
      for (const key of lease.write) writers.delete(key);
    }
    async function execute(id, node) {
      const index = priority.get(id);
      const previousContext = observeGraph?.("enter", observation, id, index);
      let value,
        produced = false;
      try {
        const dependencies = Object.create(null);
        for (const dep of node.deps) dependencies[dep] = results[dep].value;
        if (startedRoots && rootCosts.has(id)) startedRoots.set(id, monotonicNow());
        value = await node.run(Object.freeze(dependencies));
        produced = true;
        // Promise resolution is not tool success. `accept` establishes the
        // node's behavioral postcondition; defaults reject explicit failures.
        let reason;
        if (node.accept === resultsSucceeded) {
          reason = await defaultRejection(value);
        } else if ((await node.accept(value)) !== true) {
          reason = postconditionFailed;
        }
        if (reason !== undefined) {
          results[id] = { status: BatchStatus.Rejected, value, reason };
        } else {
          results[id] = { status: BatchStatus.Fulfilled, value };
        }
      } catch (reason) {
        // Acceptance can fail after a successful, expensive effect. Keep its
        // evidence/live handle so recovery never needs to repeat that effect.
        // Preserve object identity for recovery scripts. The display serializer
        // projects bounded diagnostics without modifying the settled evidence.
        results[id] = produced
          ? { status: BatchStatus.Rejected, value, reason }
          : { status: BatchStatus.Rejected, reason };
      } finally {
        observeGraph?.("leave", observation, id, index, previousContext, results[id]?.status ?? GraphOutcome.Interrupted);
      }
    }
    const blocked = dep => results[dep].status !== BatchStatus.Fulfilled;
    while (remaining) {
      let skipped = false;
      // Ready higher-ranked work must not be starved by refilling its resource
      // with shorter branches. Equal-rank/default admission remains compatible.
      // These are scheduling reservations, never acquired or cross-cell leases.
      const waitingReads = new Map(),
        waitingWrites = new Map();
      for (const id of readyInPriorityOrder()) {
        const node = graph.get(id);
        if (node.deps.some(blocked)) {
          results[id] = {
            status: BatchStatus.Skipped,
            reason: "dependency failed",
            blocked_by: node.deps.filter(blocked),
          };
          pending.delete(id);
          settled(id);
          skipped = true;
        } else if (running.size < concurrency) {
          const rank = ranks.get(id);
          if (!available(node, rank, waitingReads, waitingWrites)) {
            for (const key of node.claims.read)
              waitingReads.set(
                key,
                Math.max(waitingReads.get(key) ?? -1, rank),
              );
            for (const key of node.claims.write)
              waitingWrites.set(
                key,
                Math.max(waitingWrites.get(key) ?? -1, rank),
              );
            continue;
          }
          pending.delete(id);
          const lease = acquire(node);
          // Defer callbacks until the task is registered, even when run throws.
          running.add(id);
          Promise.resolve()
            .then(() => execute(id, node))
            .finally(() => {
              release(lease);
              running.delete(id);
              settled(id);
            });
        }
      }
      // Propagate skipped chains locally before waiting on an unrelated task.
      if (skipped) continue;
      if (running.size)
        await new Promise((resolve) => {
          wake = resolve;
        });
      else if (remaining)
        throw new Error("dependency graph cannot make progress; no nodes are running");
    }
    const ordered = Object.create(null);
    const succeeded = Object.values(results).every(result => result.status === BatchStatus.Fulfilled);
    observeGraph?.("finish", observation, succeeded ? GraphOutcome.Success : GraphOutcome.Failed);
    for (const [id, node] of graph) {
      if (!selected.has(id)) continue;
      ordered[id] = results[id];
      // Integer-like object keys enumerate numerically; retain a persistable
      // ordering witness without proxies or reserving any caller's node ID.
      ordered[id].input_index = node.ordinal;
      if (node.step_id !== undefined) ordered[id].step_id = node.step_id;
    }
    if (!succeeded) {
      const error = new Error(
        "dependency graph failed; all started nodes settled; no node was retried",
      );
      error.results = ordered;
      blockedGraphValues.add(error);
      blockedGraphValues.add(ordered);
      throw error;
    }
    return ordered;
}

function bindObservation(start) {
  let observation;
  const promise = start(id => { observation = id; });
  if (observation !== undefined) observeGraph?.("graph_bind", observation, promise);
  return promise;
}

function run_graph(nodes, options) {
  return bindObservation(register => executeGraph(nodes, options, register));
}
Object.defineProperty(globalThis, "run_graph", { value: run_graph });

async function executeEach(items, run, { concurrency } = {}, registerObservation) {
    if (!Array.isArray(items) || items.length < 1 || items.length > 256) {
      throw new TypeError("run_graph.each requires 1–256 items");
    }
    if (typeof run !== "function") {
      throw new TypeError("run_graph.each requires an item callback");
    }
    const nodes = items.map((item, index) => ({
      id: String(index),
      run: () => run(item, index),
    }));
    try {
      return Object.values(await executeGraph(nodes, { concurrency }, registerObservation));
    } catch (error) {
      if (!error?.results) throw error;
      return Object.values(error.results);
    }
}
Object.defineProperty(run_graph, "each", {
  value: function each(items, run, options) {
    return bindObservation(register => executeEach(items, run, options, register));
  },
});
})();
