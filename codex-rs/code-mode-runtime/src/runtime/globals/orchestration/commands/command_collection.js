// Private to the orchestration factory. Collection can settle exceptional
// exits, but only a clean exit can certify a successful stream save.
const { closedCommand, commandNeedsDecision, shutdownConfirmed, expectedNonzeroExit } = commandFacts;

function canCheckCommandExit(receipt) {
  return receipt.output_drained === true && receipt.status_only !== true &&
    receipt.tool_failure == null && !shutdownConfirmed(receipt);
}

function cleanCommandExit(receipt) {
  return receipt.exit_code === 0 && receipt.success !== false && canCheckCommandExit(receipt);
}

// What to do after a process that ended by itself with an exit code the caller does not
// accept. Undefined while a shutdown, a native failure or unread output leaves that open.
function afterRejectedExit(receipt) {
  return closedCommand(receipt) && Number.isInteger(receipt.exit_code) && canCheckCommandExit(receipt)
    ? `The command has finished with exit code ${receipt.exit_code}; there is nothing to resume. Fix the cause before you run it again.`
    : undefined;
}

// The workspace gate refused the launch, so there is no process to resume.
function neverLaunched(receipt) {
  return receipt?.did_run === false && receipt.execution_state === ExecutionState.NotStarted &&
    receipt.session_id == null;
}

function installCommandCollection({
  integer, bytes, capability, nativeIsArray, arrayPush, arrayMap, arrayEvery,
  defineProperty, nativeStringify,
}, {bigintToString, stableCommandJSON, copyCommandPacket}) {
  const processInteraction = () => {
    const manage = capability("manage_process");
    return (arguments_, options) => manage({ operation: "interact", arguments: arguments_ }, options);
  };
  const decisionRequired = "command collection stopped; inspect error.evidence.terminal for the native error, shutdown status or pending_deferred_completions. Use the original owner's evidence; do not relaunch";
  const collectionFields = ["expected_exit_code"];
  const conflictingCollectionOptions = "expected_exit_code differs between the two arguments of run_command; pass it once, in the second";
  const noStdinReplay = "Do not resend the input or relaunch the command.";
  const resumeExisting = "Pass the matching live_operations entry's arguments unchanged to its tool; do not relaunch the command.";
  const retainWithoutReplay = "Retain the last observation and the failure; do not relaunch the command.";
  const launchAgain = "Nothing was launched. Start the command again after the calls that hold the workspace have finished.";
  const lookupAfterWait = "Pass details.passive_poll.arguments unchanged to manage_process to look for the outcome. This is not a confirmed live operation; do not relaunch the command.";
  // Send once, then EOF on that same pipe. On uncertainty stop with every
  // observed effect; never replay input, substitute a handle or relaunch.
  async function sendInput(launch, chars, options) {
    const caps = launch?.session_capabilities;
    // A command that ended or never started before it could read has its own outcome.
    if (launch?.execution_state !== ExecutionState.Running)
      return collectCommand(launch, options);
    if (launch.error != null || launch.tool_failure != null || !Number.isSafeInteger(launch.session_id) ||
        !caps?.stdin || !caps.close_stdin || typeof caps.incarnation !== "string" || !caps.incarnation)
      throw retainInput(new TypeError("the command runs without an input pipe that can be closed"), launch);
    const write = processInteraction();
    const handle = { session_id: launch.session_id, incarnation: caps.incarnation };
    const evidence = { launch };
    try {
      let sent = null;
      if (chars.length !== 0) {
        sent = evidence.sent = await write({ ...handle, chars, acknowledge_only: true, yield_time_ms: 250 });
        if (sent?.execution_state !== ExecutionState.Running || sent.error != null || sent.tool_failure != null ||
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
      return await collectCommand(eof, options, sent === null ? [launch] : [launch, sent], launch);
    } catch (cause) {
      const terminal = cause.evidence?.terminal;
      const message = closedCommand(terminal)
        ? "command exited during stdin exchange: " + cause.message
        : "stdin exchange incomplete: " + cause.message;
      const next = (terminal?.exit_code !== 0 && afterRejectedExit(terminal)) || noStdinReplay;
      const error = new Error(message + ". " + next, { cause });
      const nativeFailure = cause.tool_failure;
      // Even a retry-safe native write concerns only that write. This helper
      // may already have sent input or EOF; never authorize repeating it.
      if (nativeFailure != null) {
        const actions = nativeFailure.retry_safe
          ? (nativeFailure.live_operations?.length ? [resumeExisting] : [])
          : (nativeFailure.safe_next_actions ?? []);
        error.tool_failure = {
          ...nativeFailure, message: error.message, retry_safe: false,
          safe_next_actions: [...new Set([...actions, next])],
        };
      }
      error.evidence = { ...evidence, failure: cause.evidence ?? nativeFailure ?? cause,
        ...(error.tool_failure ? { tool_failure: error.tool_failure } : {}) };
      throw error;
    }
  }
  const retainInput = (error, receipt) => Object.assign(error, {
    evidence: { success: false, terminal: receipt, observations: [receipt] },
  });
  const snapshotInput = receipt => {
    try {
      return copyCommandPacket(receipt);
    } catch (cause) {
      // Do not read untrusted fields from a packet that failed the plain-data
      // check. Retain the caller's exact object without invoking accessors.
      throw retainInput(new Error("could not snapshot the command receipt; the original is error.evidence.terminal. No poll was sent; do not relaunch",
        { cause }), receipt);
    }
  };

  const closedRecovery = "; retain these observations, do not restart the command";
  // Keep native observations short enough to renew before the cell idle
  // handoff. An unattended command is collected for as long as it works.
  const commandWindowMs = 300_000;
  const maxEvidenceBytes = 4 * 1024 * 1024;
  // A silent compiler is worth the whole budget, a tree that does nothing is not. Only the
  // caller can tell a hung command from one that waits for a good reason.
  const idleHandbackMs = 300_000;
  // The owner measures idleness in steps of this length.
  const idleStepMs = 15_000;
  const idleCommand = ms => `command still runs but printed nothing, and its process tree used practically no CPU or disk for ${Math.floor(ms / 1000)} s; find out what it waits for, end it, or call await_command(error.evidence.terminal) to allow twice as long`;
  // One exit code, or every code that answers the question. Windows DWORDs
  // surface as signed i32, so compare in that form.
  function expectedExitCodes(expected) {
    if (expected === undefined) return undefined;
    const codes = nativeIsArray(expected) ? expected : [expected];
    const count = codes.length;
    integer(count, 1, 16, "expected_exit_code count");
    const normalized = [];
    for (let i = 0; i < count; ++i) {
      const code = codes[i];
      integer(code, -2147483648, 4294967295, "expected_exit_code");
      arrayPush(normalized, code | 0);
    }
    return normalized;
  }
  function collectionOptions({ expected_exit_code } = {}) {
    return { expectedCodes: expectedExitCodes(expected_exit_code), returnsFailure: true };
  }
  // A script that deals with errors gets a failed command as one. In any other script that error
  // would only take the results of all its other calls along.
  const dealsWithErrors = /\bcatch\b|\ballSettled\b|\brejected\b|\breason\b|\.then\s*\(/;
  // The outcome decides something: a condition, a negation or a comparison, not just a print.
  const checksOutcome = /\b(?:if|while)\s*\([^;{]*\.(?:ok|success|exit_code|terminal|outcome)\b|!\s*[\w$.[\]]+\.(?:ok|success)\b|\.(?:ok|success|exit_code)\b\s*(?:\?|&&|\|\||[!=]==?|[<>])/;
  const commandLabel = launch => {
    const label = (launch?.program ?? launch?.cmd ?? launch?.script_body ?? "a command") + "";
    return label.replace(/\s+/g, " ").slice(0, 120).toWellFormed();
  };
  const usesStreams = /\bstd(?:out|err)\b/;
  // The exact text of one stream from the log that the command owner kept, or undefined.
  async function keptStream(artifact_id, stream, end) {
    const parts = [];
    for (let start = 0; start < end;) {
      const page = await capability("read_tool_output")({ artifact_id: artifact_id + ":" + stream,
        selectors: [{ kind: "bytes", start, end }], max_bytes: 1024 * 1024 });
      const part = page.results?.find(row => typeof row.text === "string" && row.canonical_range?.start === start);
      if (!part || part.canonical_range.end <= start || bytes(part.text) !== part.canonical_range.end - start) return;
      parts.push(part.text);
      start = part.canonical_range.end;
    }
    return parts.join("");
  }
  // A long output leaves no whole stream in the receipts. Fetch it for a script that reads one.
  async function completeStreams(evidence, receipt) {
    const ranges = receipt.stream_ranges, id = receipt.raw_output_artifact_id;
    if (typeof id !== "string" || receipt.output_drained !== true || !nativeIsArray(ranges) || ranges.length !== 2 ||
        !arrayEvery(ranges, range => Number.isSafeInteger(range?.end) && range.end >= 0) ||
        ranges[0].end + ranges[1].end > maxEvidenceBytes ||
        !usesStreams.test(globalThis.__codex_cell_source() ?? "")) return;
    try {
      const [stdout, stderr] = await Promise.all([keptStream(id, "stdout", ranges[0].end), keptStream(id, "stderr", ranges[1].end)]);
      if (stdout === undefined || stderr === undefined) return;
      Object.assign(evidence, { stdout, stderr, streams_complete: true, stream_chunks_complete: true,
        stream_ranges: arrayMap(ranges, ({ end }) => ({ start: 0, end })) });
    } catch { /* The receipt itself stays valid and names the log. */ }
  }
  async function collectCommand(initial, { expectedCodes, returnsFailure } = {}, prior = [], launch) {
      // Capture the host's steady clock for this observation chain. Wall-clock
      // corrections must not lengthen the budget or invalidate a live handle.
      const now = globalThis.__codex_monotonic_now;
      const started = now();
      const deadline = started + commandWindowMs;

      let unattended = true;
      let idleLimitMs;
      const observations = [];
      const streamParts = [[], []], streamEnds = [0, 0];
      let streamsExact = true;
      let observedStreamBytes = 0;
      let displayReduced = false;
      // The evidence budget counts the unique observation representation.
      // Preserve the public terminal alias in JSON/storage; serializing both
      // fields can be larger than this explicitly scoped retained-byte budget.
      let observationBytes = 0;
      const evidenceFramingBytes = bytes('{"observations":[]}');
      const queued = arrayMap([...prior, initial], snapshotInput);
      let nextPrior = 1;
      let current = queued[0];
      let session;
      let incarnation;
      const reject = (message, evidence, code = ToolFailureCode.Failed, cause, nextAction = retainWithoutReplay) => {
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
        const currentCaps = current?.session_capabilities;
        let passiveLookup;
        // Never substitute a mismatching observation's process. A newer
        // native failure can leave an older receipt useful for lookup without
        // confirming that it still names a live owner.
        if (Number.isInteger(current?.session_id) &&
            current.session_id >= 0 && currentCaps?.polling === true &&
            (currentCaps.shutdown ?? current.shutdown) !== statuses.ExecShutdownStatus.ShutdownUncertain &&
            typeof currentCaps.incarnation === "string" && currentCaps.incarnation !== "" &&
            (session === undefined || (current.session_id === session && currentCaps.incarnation === incarnation))) {
          const continuation = { tool: "manage_process", arguments: { operation: "interact",
            arguments: { session_id: current.session_id, incarnation: currentCaps.incarnation, chars: "" } } };
          if (inherited == null) {
            handles.push(continuation);
          } else if (!handles.length && inherited.details?.passive_poll == null &&
              (inherited.code === ToolFailureCode.TimedOut || inherited.code === ToolFailureCode.Cancelled ||
               inherited.code === ToolFailureCode.UncertainEffects)) {
            passiveLookup = continuation;
          }
        }
        const refused = inherited == null && neverLaunched(current);
        error.tool_failure = {
          ...inherited,
          code: inherited?.code ?? code,
          message,
          execution_state: inherited?.execution_state ?? (refused ? ToolExecutionState.NotStarted :
            !cause && current?.execution_state === ExecutionState.Exited && current?.process_exited === true
              ? ToolExecutionState.Completed : ToolExecutionState.Unknown),
          effects: inherited?.effects ?? (refused ? ToolEffectsState.None : ToolEffectsState.Unknown),
          retry_safe: refused,
          live_operations: handles,
          safe_next_actions: [...(inherited?.safe_next_actions ?? []),
            refused ? launchAgain : handles.length ? resumeExisting : passiveLookup ? lookupAfterWait : nextAction],
          details: { ...inherited?.details,
            ...(passiveLookup ? { passive_poll: passiveLookup } : {}),
            last_observation: { execution_state: current?.execution_state ?? ExecutionState.Unknown,
              process_exited: current?.process_exited ?? null,
              exit_code: current?.exit_code ?? null } },
        };
        evidence.tool_failure = error.tool_failure;
        throw error;
      };
      // The owner keeps the whole log. Past the evidence limit the earlier receipts
      // give up their text, so that the command can be collected to its end.
      const dropEarlierText = () => {
        for (let index = 0; index < observations.length - 1; ++index) {
          const { output, stdout, stderr, ...receipt } = observations[index];
          observations[index] = { ...receipt, text_omitted: true };
        }
        streamsExact = false;
        displayReduced = true;
        observationBytes = bytes(nativeStringify(observations, (_key, value) =>
          typeof value === "bigint" ? bigintToString.call(value) : value));
      };
      while (true) {
        arrayPush(observations, current);
        const evidence = { terminal: current, observations };
        // A complete last chunk cannot undo a clipped earlier observation.
        // This flag describes the rendered deltas, never exact stream custody.
        // The owner's complete transcript stands in for every delta.
        displayReduced ||= current?.output_reduced === true ||
          current?.current_chunk_display_complete === false;
        if (displayReduced && current?.retained_output_complete !== true) evidence.output_reduced = true;
        // Keep the exact exit-code alias. The command evidence owner attaches
        // the lazy joined display output when settling or rejecting collection.
        defineProperty(evidence, "exit_code", {
          value: current?.exit_code, configurable: true, enumerable: true,
        });
        // Concatenate only attributed, contiguous producer bytes. Equal text
        // at later offsets is new output; gaps/unknown slices never certify a
        // complete stream. A recovered terminal snapshot replaces these deltas.
        const hasChunks = current?.stream_chunks_complete === true &&
          Array.isArray(current.stream_ranges) && current.stream_ranges.length === 2;
        if (hasChunks) {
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
        } else if (current?.stream_ranges?.some((range, i) =>
            range.end !== range.start || range.start !== streamEnds[i]) || current?.output) {
          streamsExact = false;
        }
        // A resumed receipt can start beyond zero even when its delta is empty.
        // Only producer coordinates bound the missing prefix; display clipping
        // alone says nothing about the separate streams.
        if (nativeIsArray(current?.stream_ranges) && current.stream_ranges.length === 2 &&
            arrayEvery(current.stream_ranges, range => Number.isSafeInteger(range?.end) && range.end >= 0))
          observedStreamBytes = current.stream_ranges[0].end + current.stream_ranges[1].end;
        if (closedCommand(current)) {
          if (current.completion_recovered === true ||
              (hasChunks && current.streams_complete === true && current.output_drained === true)) {
            // Both a live recovery and the retired ledger can return
            // whole streams. Replace earlier deltas only with exact ranges.
            if (current.output_drained === true && current.streams_complete === true && hasChunks &&
                arrayEvery(["stdout", "stderr"], (field, index) =>
                  typeof current[field] === "string" && current.stream_ranges[index]?.start === 0 &&
                  current.stream_ranges[index]?.end === bytes(current[field]))) {
              evidence.stdout = current.stdout;
              evidence.stderr = current.stderr;
              evidence.streams_complete = true;
              evidence.stream_chunks_complete = true;
              evidence.stream_ranges = current.stream_ranges;
            }
          } else if (current.output_drained === true && streamsExact && hasChunks) {
            evidence.stdout = streamParts[0].join("");
            evidence.stderr = streamParts[1].join("");
            evidence.streams_complete = true;
            evidence.stream_chunks_complete = true;
            evidence.stream_ranges = streamEnds.map(end => ({ start: 0, end }));
          }
        }
        let retainedBytes;
        try {
          if (!stableCommandJSON()) throw new TypeError("command serialization intrinsics changed");
          const serialized = nativeStringify(current, (_key, value) =>
            typeof value === "bigint" ? bigintToString.call(value) : value);
          observationBytes += (serialized === undefined ? 4 : bytes(serialized)) +
            (observations.length > 1 ? 1 : 0);
          if (observationBytes + evidenceFramingBytes >= maxEvidenceBytes && observations.length > 1)
            dropEarlierText();
          retainedBytes = observationBytes + evidenceFramingBytes;
        } catch (cause) {
          reject("could not account for command evidence; retain and resume only the owner handle",
            evidence, ToolFailureCode.Failed, cause);
        }
        if (commandNeedsDecision(current)) reject(decisionRequired, evidence);
        if (observations.length === 1 && neverLaunched(current))
          reject(current.output || "command did not start", evidence, ToolFailureCode.TimedOut);
        if (current.completion_recovered === true && current.success !== true &&
            !(shutdownConfirmed(current) && current.success == null && current.tool_failure == null)) {
          reject("retained command outcome is failed or unresolved; reuse its provenance and output reference, not a dead handle", evidence,
            current.success === false ? ToolFailureCode.Failed : ToolFailureCode.UncertainEffects, undefined,
            afterRejectedExit(current));
        }
        const exited =
          current.process_exited === true ||
          current.execution_state === ExecutionState.Exited;
        if (exited) {
          if (
            current.process_exited !== true ||
            current.execution_state !== ExecutionState.Exited
          ) {
            reject("inconsistent command exit state", evidence);
          }
          // An exited process can still own unread output. Drain its authorized
          // handle before interpreting the final exit code, including failures.
          if (current.session_id == null) {
            // An explicit exit contract settles collection, not native success.
            // Keep observation-only, recovered and cancelled outcomes separate.
            const cancelled = shutdownConfirmed(current);
            // The native receipt and success stay untouched.
            const accepted = expectedCodes === undefined
              ? current.exit_code === 0 || cancelled ||
                (expectedNonzeroExit(current) && (current.search_no_match === true || current.output_drained === true))
              : expectedCodes.includes(current.exit_code) && current.completion_recovered !== true &&
                canCheckCommandExit(current);
            const source = accepted || !returnsFailure || expectedCodes !== undefined ||
              current.completion_recovered === true || afterRejectedExit(current) === undefined
              ? undefined : globalThis.__codex_cell_source();
            const returned = source !== undefined && !dealsWithErrors.test(source);
            if (returned && !checksOutcome.test(source))
              globalThis.__codex_hold_effects("`" + commandLabel(launch) + "` ended with exit code " + current.exit_code);
            if (accepted || returned) {
              if (retainedBytes > maxEvidenceBytes)
                reject("command settled but its completed evidence exceeded the byte limit" + closedRecovery, evidence);
              evidence.ok = cleanCommandExit(current);
              evidence.success = current.success ?? evidence.ok;
              if (current.outcome) evidence.outcome = current.outcome;
              if (evidence.stdout === undefined) await completeStreams(evidence, current);
              registerCommandEvidence(evidence, true);
              return evidence;
            }
            reject(
              (expectedCodes === undefined ? "command did not succeed" : `command did not settle with expected exit code ${expectedCodes.join(" or ")}`) +
                ` (exit_code=${current.exit_code ?? "unknown"}, ` +
                `execution_state=${current.execution_state ?? ExecutionState.Unknown}, ` +
                `process_exited=${current.process_exited ?? "unknown"})`,
              evidence, ToolFailureCode.Failed, undefined, afterRejectedExit(current),
            );
          }
        }
        if (
          (!exited && current.execution_state !== ExecutionState.Running) ||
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
        if (retainedBytes >= maxEvidenceBytes)
          reject("command evidence byte limit reached; retain these observations and resume only the retained handle", evidence);
        // A writable pipe, TTY, ambiguous capability or shutdown is not an
        // unattended wait. Never extend a short collection later, even if a
        // subsequent receipt reports closed input.
        const caps = current.session_capabilities;
        if (!exited && current.tool_failure != null)
          reject(decisionRequired, evidence);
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
        // observation, so keep waiting on the same handle, but hand it back
        // once this collection itself has been silent for its whole allowance.
        const silent =
          !exited &&
          current.session_capabilities.observation?.reason === ExecObservationReason.NoOutputObserved;
        const idleMs = silent ? current.session_capabilities.observation.idle_for_ms ?? 0 : 0;
        // A resumed wait starts with idleness that its caller already knows of.
        idleLimitMs ??= Math.max(idleHandbackMs, launch === undefined ? 2 * idleMs : 0);
        if (idleMs >= idleLimitMs)
          reject(idleCommand(idleMs), evidence, ToolFailureCode.TimedOut);

        try {
          if (nextPrior < queued.length) {
            current = queued[nextPrior++];
            continue;
          }
          // Renew only the observation window. The monotonic deadline, byte
          // and observation limits, owner, and exact stream cursors span them all.
          const remaining = Math.min(commandWindowMs,
            unattended ? commandWindowMs : Math.floor(deadline - now()),
            idleMs > 0 ? Math.max(idleStepMs, idleLimitMs - idleMs) : commandWindowMs);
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
              evidence, ToolFailureCode.TimedOut,
            );
          }
          // The nested deadline caps observation even when the native interact operation
          // floors the requested yield at five seconds.
          // Keep the owner attached; a passive wait or a race could lose it.
          // A background completion can consume the tail between handoff and
          // the first poll, even when the caller supplied a contiguous prefix.
          // Don't speculate for an uninterrupted launch.
          const resumed = launch === undefined && prior.length === 0 && observations.length === 1;
          const recover = caps.close_stdin === true &&
            caps.shutdown == null && observedStreamBytes < maxEvidenceBytes - retainedBytes &&
            ((!streamsExact && observedStreamBytes > 0) || resumed);
          current = await processInteraction()({
            session_id: session,
            incarnation,
            wait_for_output: false,
            yield_time_ms: remaining,
            ...(recover ? { recover_streams: true } : {}),
          }, { timeout_ms: remaining });
        } catch (cause) {
          if (cause?.evidence === evidence) throw cause;
          evidence.cause = cause;
          // A refused observation did not stop the earlier command. Keep
          // the reason visible even to callers that print only error.message.
          const refusal = cause?.tool_failure;
          reject(
            refusal?.code === ToolFailureCode.StaleInput && refusal.execution_state === ToolExecutionState.NotStarted
              ? `command observation refused (${ToolFailureCode.StaleInput}): ${refusal.message}`
              : "command observation failed",
            evidence, ToolFailureCode.Failed, cause,
          );
        }
      }
  }

  // Own a single noninteractive launch through terminal collection. Leave
  // interactive input, readiness-driven work and explicitly split lifecycles
  // on their existing exec_command or manage_process/interact handles.
  Object.defineProperty(globalThis, "run_command", {
    value: async function run_command(args, options) {
      if (!args || typeof args !== "object" || nativeIsArray(args))
        throw new TypeError("run_command requires exec_command arguments");
      const launch = { ...args };
      const input = launch.pipe_stdin;
      if (typeof input === "string") {
        if (!input.isWellFormed()) throw new TypeError("pipe_stdin needs well-formed UTF-8 text");
        launch.pipe_stdin = true;
      }
      // Both arguments describe this one command, so these fields mean the same in either.
      let chosen = options;
      for (const field of collectionFields) {
        const beside = launch[field];
        delete launch[field];
        if (beside === undefined) continue;
        if (options?.[field] !== undefined && nativeStringify(options[field]) !== nativeStringify(beside))
          throw new TypeError(conflictingCollectionOptions);
        chosen = { ...chosen, [field]: beside };
      }
      // Validate and snapshot once, before the command can have effects.
      const collection = collectionOptions(chosen);
      const started = await capability("exec_command")(launch);
      if (typeof input === "string") return sendInput(started, input, collection);
      // An interactive command goes on with its caller, who owns the input.
      if (launch.pipe_stdin === true || launch.tty === true) return started;
      return collectCommand(started, collection, [], launch);
    },
  });

  Object.defineProperty(globalThis, "await_command", {
    value: async function await_command(initial, options) {
      let collection;
      try {
        collection = collectionOptions(options);
      } catch (error) {
        // The producer may already be running. Keep the caller's only receipt.
        throw retainInput(error, initial);
      }
      return collectCommand(initial, collection);
    },
  });
}
