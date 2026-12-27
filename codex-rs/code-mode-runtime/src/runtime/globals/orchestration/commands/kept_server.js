// Owns one long-running server per name across cells: reuse it while its launch
// and its start-only inputs are unchanged, otherwise stop it before a new start.
(() => {
  const LaunchReason = Object.freeze({
    NotKept: "not_kept", ArgumentsChanged: "arguments_changed", InputsChanged: "inputs_changed",
    Exited: "exited", Unavailable: "owner_unavailable",
  });
  const notReady = "server is running but has not printed a ready text yet; call keep_server again with the same arguments to keep waiting, not a new launch";
  const endedEarly = "server ended before it printed a ready text; its output is in error.evidence.ended";
  const notStopped = "the earlier server could not be confirmed stopped, so no new one was started; inspect error.evidence";
  // status_only: the owner keeps no observation of this process any more.
  const ownerUnavailable = "unavailable";
  // The owner's event filter takes no longer literal.
  const maxReadyBytes = 256;
  // One session fact holds at most 64 KiB, in up to three bytes per character.
  const maxRecordLength = 16_384;
  const queues = new Map();

  // The owner record is a session fact, because every cell sees it at once. A stored
  // value appears only when its cell ends, and never when that cell is stopped.
  const read = key => {
    const record = sessionFact(key);
    return record && JSON.parse(record);
  };
  // Another cell may have started a different server under this name meanwhile.
  const update = (key, kept, next) => {
    if (read(key)?.server.incarnation === kept.server.incarnation) sessionFact(key, next && JSON.stringify(next));
  };

  const interact = (server, request, options) => capability("manage_process")({
    operation: "interact", arguments: { ...server, ...request },
  }, options);
  const ordered = value => value === null || typeof value !== "object" || Array.isArray(value) ? value
    : Object.fromEntries(Object.entries(value).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)));
  const launchKey = launch => JSON.stringify(launch, (_key, value) => ordered(value));
  const fail = (message, evidence, cause) => {
    throw Object.assign(new Error(message, { cause }), { evidence });
  };

  async function inputHashes(paths) {
    const hashes = {};
    for (const path of paths) {
      const { sha256 } = await capability("inspect_files")({ operation: "checksum", arguments: { path } });
      if (!/^[a-f0-9]{64}$/.test(sha256)) throw new Error("no checksum for server input " + path);
      hashes[path] = sha256;
    }
    return hashes;
  }

  async function awaitReady(key, kept, ready, timeout_ms, result) {
    if (typeof kept.ready === "string" && ready.includes(kept.ready)) return result;
    const observed = await interact(kept.server, { event_filter: { contains: ready, timeout_ms } },
      { timeout_ms: timeout_ms + returnMarginMs });
    const matched = observed.events?.find(event => ready.includes(event.contains));
    if (observed.exit_status !== ExecutionState.Exited && matched) {
      update(key, kept, { ...kept, ready: matched.contains });
      return result;
    }
    const status = await interact(kept.server, { status_only: true });
    if (status.status === ExecutionState.Running) fail(notReady, { ...result, observed });
    update(key, kept, null);
    const ended = await interact(kept.server, { wait_for_output: false, yield_time_ms: 250 })
      .catch(cause => cause?.tool_failure ?? String(cause));
    fail(endedEarly, { ...result, observed, status, ended });
  }

  async function stop(server) {
    let stopped;
    try {
      stopped = await interact(server, { terminate: true });
    } catch (cause) {
      fail(notStopped, { server, tool_failure: cause?.tool_failure }, cause);
    }
    if (!commandFacts.shutdownConfirmed(stopped)) fail(notStopped, { server, stopped });
  }

  async function keep(name, args, options) {
    const { ready, inputs, timeout_ms = 60_000 } = options ?? {};
    const texts = (value, low, high) => Array.isArray(value) && value.length >= low && value.length <= high &&
      value.every(text => typeof text === "string" && text !== "");
    if (typeof name !== "string" || !/^[\w.-]{1,64}$/.test(name))
      throw new TypeError("keep_server requires a name of 1–64 letters, digits, dots, dashes or underscores");
    if (args === null || typeof args !== "object" || Array.isArray(args) || args.pipe_stdin === true || args.tty === true)
      throw new TypeError("keep_server requires noninteractive exec_command arguments");
    if (!texts(ready, 1, 8) || ready.some(text => new TextEncoder().encode(text).length > maxReadyBytes))
      throw new TypeError("keep_server requires ready: 1–8 literal texts the server prints when it is up, each at most " + maxReadyBytes + " bytes");
    if (!texts(inputs, 0, 32))
      throw new TypeError("keep_server requires inputs: the files the server reads only at start, or [] if there are none");
    if (!Number.isInteger(timeout_ms) || timeout_ms < 1_000 || timeout_ms > 240_000)
      throw new TypeError("invalid timeout_ms: expected an integer from 1000 through 240000");
    const key = JSON.stringify(["server", name]);
    const { yield_time_ms: _yield, ...launch } = args;
    const wanted = launchKey(launch);
    if (wanted.length + JSON.stringify(inputs).length > maxRecordLength)
      throw new TypeError("keep_server arguments and inputs are too long; put the settings in a file and list it in inputs");
    const hashes = await inputHashes(inputs);
    const kept = read(key);
    let reason = LaunchReason.NotKept, changed_inputs;
    if (kept) {
      const { status } = await interact(kept.server, { status_only: true });
      const changed = [...new Set([...Object.keys(hashes), ...Object.keys(kept.inputs)])]
        .filter(path => hashes[path] !== kept.inputs[path]);
      if (status === ExecutionState.Running) {
        if (kept.launch === wanted && changed.length === 0)
          return awaitReady(key, kept, ready, timeout_ms, { reused: true, server: kept.server });
        reason = kept.launch === wanted ? LaunchReason.InputsChanged : LaunchReason.ArgumentsChanged;
        if (changed.length) changed_inputs = changed;
        await stop(kept.server);
      } else if (status === ExecutionState.Exited) {
        reason = LaunchReason.Exited;
      } else if (status === ownerUnavailable) {
        reason = LaunchReason.Unavailable;
      } else {
        fail(notStopped, { server: kept.server, status });
      }
      update(key, kept, null);
    }
    const started = await capability("exec_command")({ ...launch, yield_time_ms: 250 });
    const result = { reused: false, reason, ...(changed_inputs && { changed_inputs }) };
    if (started?.execution_state !== ExecutionState.Running || !Number.isSafeInteger(started.session_id) ||
        typeof started.session_capabilities?.incarnation !== "string")
      fail(endedEarly, { ...result, ended: started });
    const server = { session_id: started.session_id, incarnation: started.session_capabilities.incarnation };
    // Keep the owner before waiting: a timeout must not lose a live server.
    const next = { launch: wanted, inputs: hashes, server, ready: false };
    const first = sessionFact(key, JSON.stringify(next));
    if (first !== undefined) {
      // Another cell started this name during the launch above. Its server stays.
      sessionFact(key, first);
      await stop(server);
      return keep(name, args, options);
    }
    return awaitReady(key, next, ready, timeout_ms, { ...result, server, launch: started });
  }

  Object.defineProperty(globalThis, "keep_server", {
    // Calls for one name run in order, so two branches cannot start it twice.
    value: function keep_server(name, args, options) {
      const run = () => keep(name, args, options);
      const next = (queues.get(name) ?? Promise.resolve()).then(run, run);
      queues.set(name, next.catch(() => {}));
      return next;
    },
  });
})();
