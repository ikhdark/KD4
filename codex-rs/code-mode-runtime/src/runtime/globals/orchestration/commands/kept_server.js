// Owns one long-running server per name across cells: reuse it while its launch
// and its start-only inputs are unchanged, otherwise stop it before a new start.
(() => {
  const LaunchReason = Object.freeze({
    NotKept: "not_kept", ArgumentsChanged: "arguments_changed", InputsChanged: "inputs_changed",
    Exited: "exited",
  });
  const notReady = "server is running but has not printed a ready text yet; call keep_server again with the same arguments to keep waiting, not a new launch";
  const endedEarly = "server ended before it printed a ready text; its output is in error.evidence.ended";
  const notStopped = "the earlier server could not be confirmed stopped, so no new one was started; inspect error.evidence";
  const ownerChanged = "another cell replaced this server with different arguments or inputs; inspect error.evidence";
  // The owner's event filter takes no longer literal.
  const maxReadyBytes = 256;
  // Bound the launch metadata independently of the process output.
  const maxRecordLength = 16_384;
  const queues = new Map();

  const interact = (server, request, options) => capability("manage_process")({
    operation: "interact", arguments: { ...server, ...request },
  }, options);
  const fail = (message, evidence, cause) => {
    throw Object.assign(new Error(message, { cause }), { evidence });
  };

  async function inputHashes(paths) {
    const hashes = Object.create(null);
    for (const path of paths) {
      const { sha256 } = await capability("inspect_files")({ operation: "checksum", arguments: { path } });
      if (!/^[a-f0-9]{64}$/.test(sha256)) throw new Error("no checksum for server input " + path);
      hashes[path] = sha256;
    }
    return hashes;
  }

  async function awaitReady(ready, timeout_ms, result) {
    const { server } = result;
    // Only a readiness hint is disposable. Never use facts to decide ownership.
    const key = JSON.stringify(["server-ready", server.incarnation]);
    if (ready.includes(sessionFact(key))) return result;
    const observed = await interact(server, { event_filter: { contains: ready, timeout_ms } },
      { timeout_ms });
    const matched = observed.events?.find(event => ready.includes(event.contains));
    const status = await interact(server, { status_only: true });
    if (status.status === ExecutionState.Running) {
      if (!matched) fail(notReady, { ...result, observed });
      sessionFact(key, matched.contains);
      return result;
    }
    if (status.status !== ExecutionState.Exited) fail(notStopped, { ...result, observed, status });
    const ended = await interact(server, { wait_for_output: false, yield_time_ms: 250 })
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
    const { yield_time_ms: _yield, ...launch } = args;
    const encoded = JSON.stringify(launch);
    if (encoded.length + JSON.stringify(inputs).length > maxRecordLength)
      throw new TypeError("keep_server arguments and inputs are too long; put the settings in a file and list it in inputs");
    const request = { ...JSON.parse(encoded), yield_time_ms: 250,
      kept_server: { name, inputs: await inputHashes(inputs) } };
    // The process manager either claims the name before spawning or returns
    // its exact existing owner. A second cell may win a replacement race.
    const key = JSON.stringify(["server", name]);
    let reason = sessionFact(key) ? LaunchReason.Exited : LaunchReason.NotKept;
    let changed_inputs, replacing = false;
    let started = await capability("exec_command")(request);
    while (started?.kept_server) {
      const owner = started.kept_server;
      const { server, status, arguments_changed, changed_inputs: changed } = owner;
      if (status !== ExecutionState.Running) fail(notStopped, owner);
      if (!arguments_changed && !changed.length)
        return awaitReady(ready, timeout_ms, { reused: true, server });
      if (replacing) fail(ownerChanged, owner);
      reason = arguments_changed ? LaunchReason.ArgumentsChanged : LaunchReason.InputsChanged;
      if (changed.length) changed_inputs = changed;
      await stop(server);
      replacing = true;
      started = await capability("exec_command")(request);
    }
    const result = { reused: false, reason, ...(changed_inputs && { changed_inputs }) };
    if (started?.execution_state !== ExecutionState.Running || !Number.isSafeInteger(started.session_id) ||
        typeof started.session_capabilities?.incarnation !== "string")
      fail(endedEarly, { ...result, ended: started });
    const server = { session_id: started.session_id, incarnation: started.session_capabilities.incarnation };
    sessionFact(key, server.incarnation);
    return awaitReady(ready, timeout_ms, { ...result, server, launch: started });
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
