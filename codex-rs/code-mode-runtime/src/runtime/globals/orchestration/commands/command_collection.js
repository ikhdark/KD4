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

// Private bridge to the batch installer's bounded, indexed settlement.
let collectCommandGroup;

function installCommandCollection({
  integer, capped, bytes, capability, nativeIsArray, arrayPush, arrayMap, arrayEvery,
  defineProperty, nativeStringify,
}, {bigintToString, stableCommandJSON, copyCommandPacket}) {
  const processInteraction = () => {
    const manage = capability("manage_process");
    return (arguments_, options) => manage({ operation: "interact", arguments: arguments_ }, options);
  };
  const decisionRequired = "command collection stopped; inspect error.evidence.terminal for the native error, shutdown status or pending_deferred_completions. Use the original owner's evidence; do not relaunch";
  const noStdinReplay = "Do not repeat finish_stdin, resend input or relaunch the command.";
  const resumeExisting = "Pass the matching live_operations entry's arguments unchanged to its tool; do not relaunch the command.";
  const retainWithoutReplay = "Retain the last observation and the failure; do not relaunch the command.";
  const lookupAfterWait = "Pass details.passive_poll.arguments unchanged to manage_process to look for the outcome. This is not a confirmed live operation; do not relaunch the command.";
  // Send once, then EOF on that same pipe. On uncertainty stop with every
  // observed effect; never replay input, substitute a handle or relaunch.
  Object.defineProperty(globalThis, "finish_stdin", {
    value: async function finish_stdin(launch, chars) {
      const caps = launch?.session_capabilities;
      if (typeof chars !== "string" || !chars.isWellFormed() ||
          launch?.execution_state !== ExecutionState.Running || launch.error != null ||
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
        const collection = await collectCommand(eof, undefined, sent === null ? [launch] : [launch, sent]);
        return { sent, eof, collection, terminal: collection.terminal };
      } catch (cause) {
        const terminal = cause.evidence?.terminal;
        const message = closedCommand(terminal)
          ? "command exited during stdin exchange: " + cause.message
          : "stdin exchange incomplete: " + cause.message;
        const error = new Error(message + ". " + noStdinReplay, { cause });
        const nativeFailure = cause.tool_failure;
        // Even a retry-safe native write concerns only that write. This helper
        // may already have sent input or EOF; never authorize repeating it.
        if (nativeFailure != null) {
          const actions = nativeFailure.retry_safe
            ? (nativeFailure.live_operations?.length ? [resumeExisting] : [])
            : (nativeFailure.safe_next_actions ?? []);
          error.tool_failure = {
            ...nativeFailure, message: error.message, retry_safe: false,
            safe_next_actions: [...actions, noStdinReplay],
          };
        }
        error.evidence = { ...evidence, failure: cause.evidence ?? nativeFailure ?? cause,
          ...(error.tool_failure ? { tool_failure: error.tool_failure } : {}) };
        throw error;
      }
    },
  });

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

  collectCommandGroup = (receipts, options, settle) => {
    // Snapshot every input before any progress callback or poll. Reject every
    // occurrence of an ambiguous live owner, but still drain unrelated owners.
    const owners = new Map();
    const inputs = arrayMap(receipts, initial => {
      try {
        const packet = snapshotInput(initial);
        if (!packet || typeof packet !== "object" || nativeIsArray(packet))
          throw retainInput(new TypeError("expected an original command receipt"), packet);
        if (packet.session_id == null) return { packet };
        const owner = packet.session_capabilities?.incarnation;
        if (typeof owner !== "string" || !owner || owner.includes("\0"))
          throw retainInput(new TypeError("missing command incarnation"), packet);
        owners.set(owner, (owners.get(owner) ?? 0) + 1);
        return { packet, owner };
      } catch (reason) {
        return { reason };
      }
    });
    return settle(inputs, input => {
      if (Object.hasOwn(input, "reason")) throw input.reason;
      const { packet, owner } = input;
      if (owner !== undefined && owners.get(owner) !== 1)
        throw retainInput(new TypeError("duplicate command incarnation; no poll issued for this owner"), packet);
      return collectCommand(packet, options, [], [packet]);
    });
  };

  const closedRecovery = "; retain these observations, do not restart the command";
  // Keep native observations short enough to renew before the cell idle
  // handoff. Only an unattended collector owns the longer wall-clock budget.
  const commandWindowMs = 300_000;
  const maxEvidenceBytes = 4 * 1024 * 1024;
  const unattendedCollectionMs = 60 * 60 * 1000;
  // One exit code, or every code that answers the question. Windows DWORDs
  // surface as signed i32, so compare in that form.
  function expectedExitCodes(expected) {
    if (expected === undefined) return undefined;
    const codes = nativeIsArray(expected) ? arrayMap(expected, code => code) : [expected];
    integer(codes.length, 1, 16, "expected_exit_code count");
    return arrayMap(codes, code => {
      integer(code, -2147483648, 4294967295, "expected_exit_code");
      return code | 0;
    });
  }
  async function collectCommand(initial, options = {}, prior = [], snapshots, launch) {
      let max_observations, max_wait_ms, max_bytes, on_progress, expected_exit_code, recover_streams, expectedCodes;
      try {
        ({ max_observations = 256, max_wait_ms, max_bytes = maxEvidenceBytes,
          on_progress, expected_exit_code, recover_streams } = options);
      } catch (cause) {
        // An option getter can throw the same object for multiple siblings.
        // Never replace its evidence or alias one sibling's receipt to another.
        throw retainInput(new TypeError("could not read command collection options", { cause }), initial);
      }
      try {
        integer(max_observations, 1, 1024, "max_observations");
        if (max_wait_ms !== undefined)
          integer(max_wait_ms, 5_000, commandWindowMs, "max_wait_ms");
        max_bytes = capped(max_bytes, maxEvidenceBytes);
        integer(max_bytes, 1, maxEvidenceBytes, "max_bytes");
        if (recover_streams !== undefined && typeof recover_streams !== "boolean")
          throw new TypeError("recover_streams must be a boolean");
        expectedCodes = expectedExitCodes(expected_exit_code);
        // This is an evidence-collection bound, not a display budget. Keep room
        // for one native receipt when callers request a smaller positive limit.
        max_bytes = Math.max(65536, max_bytes);
        if (on_progress !== undefined && typeof on_progress !== "function")
          throw new TypeError("on_progress must be a function");
      } catch (error) {
        // The producer may already be running. A bad collection option must
        // not erase the caller's only receipt or invite a second launch.
        throw retainInput(error, initial);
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
      let streamsExact = true;
      let autoRecover = recover_streams === undefined && launch?.artifact_only_on_success !== true &&
        launch?.quiet_on_success !== true && launch?.output_encoding == null;
      let observedStreamBytes = 0;
      let displayReduced = false;
      // The evidence budget counts the unique observation representation.
      // Preserve the public terminal alias in JSON/storage; serializing both
      // fields can be larger than this explicitly scoped retained-byte budget.
      let observationBytes = 0;
      const evidenceFramingBytes = bytes('{"observations":[]}');
      // A group has already captured these exact packets for owner preflight.
      const queued = snapshots ?? arrayMap([...prior, initial], snapshotInput);
      let nextPrior = 1;
      let current = queued[0];
      let session;
      let incarnation;
      const reject = (message, evidence, code = ToolFailureCode.Failed, cause) => {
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
        error.tool_failure = {
          ...inherited,
          code: inherited?.code ?? code,
          message,
          execution_state: inherited?.execution_state ?? (
            !cause && current?.execution_state === ExecutionState.Exited && current?.process_exited === true
              ? ToolExecutionState.Completed : ToolExecutionState.Unknown),
          effects: inherited?.effects ?? ToolEffectsState.Unknown,
          retry_safe: false,
          live_operations: handles,
          safe_next_actions: [...(inherited?.safe_next_actions ?? []),
            handles.length ? resumeExisting : passiveLookup ? lookupAfterWait : retainWithoutReplay],
          details: { ...inherited?.details,
            ...(passiveLookup ? { passive_poll: passiveLookup } : {}),
            last_observation: { execution_state: current?.execution_state ?? ExecutionState.Unknown,
              process_exited: current?.process_exited ?? null,
              exit_code: current?.exit_code ?? null } },
        };
        evidence.tool_failure = error.tool_failure;
        throw error;
      };
      while (true) {
        arrayPush(observations, current);
        const evidence = { terminal: current, observations };
        // A complete last chunk cannot undo a clipped earlier observation.
        // This flag describes the rendered deltas, never exact stream custody.
        displayReduced ||= current?.output_reduced === true ||
          current?.current_chunk_display_complete === false;
        if (displayReduced) evidence.output_reduced = true;
        // Keep the exact exit-code alias. The command evidence owner attaches
        // the lazy joined display output when settling or rejecting collection.
        defineProperty(evidence, "exit_code", {
          value: current?.exit_code, configurable: true, enumerable: true,
        });
        // Concatenate only attributed, contiguous producer bytes. Equal text
        // at later offsets is new output; gaps/unknown slices never certify a
        // complete stream. A recovered terminal snapshot replaces these deltas.
        const hasChunks = current?.output_encoding == null && current?.stream_chunks_complete === true &&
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
        autoRecover &&= current?.output_encoding == null && current?.quiet_success !== true;
        if (autoRecover && nativeIsArray(current?.stream_ranges) && current.stream_ranges.length === 2 &&
            arrayEvery(current.stream_ranges, range => Number.isSafeInteger(range?.end) && range.end >= 0))
          observedStreamBytes = current.stream_ranges[0].end + current.stream_ranges[1].end;
        if (closedCommand(current)) {
          if (current.completion_recovered === true ||
              (hasChunks && current.streams_complete === true && current.output_drained === true)) {
            // Both live recover_streams and the retired ledger can return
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
          } else if (current.output_drained !== false && current.streams_complete === true &&
              (current.output_encoding != null || current.stream_ranges == null || current.output_drained == null) &&
              typeof current.stdout === "string" && typeof current.stderr === "string") {
            // Explicitly decoded text and older whole-stream receipts are
            // usable as text, never as original UTF-8 byte ranges.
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
            evidence, ToolFailureCode.Failed, cause);
        }
        if (commandNeedsDecision(current)) reject(decisionRequired, evidence);
        // Reuse is settled evidence, not a process observation. Preserve the
        // native receipt and do not register it as a completed command.
        if (prior.length === 0 && observations.length === 1 &&
            current.compilation_evidence_reused === true && current.status === ValidationReceiptStatus.Reused &&
            current.dependency_coverage === DependencyCoverage.Complete && current.did_run === false &&
            current.execution_state === ExecutionState.NotStarted && current.process_exited === false &&
            current.exit_code === null && current.session_id == null &&
            current.tool_failure == null && current.success !== false &&
            current.original_evidence?.exit_code === 0 &&
            typeof current.original_evidence.call_id === "string" &&
            current.original_evidence.call_id.length > 0) {
          if (expectedCodes !== undefined)
            reject("reused compilation evidence cannot satisfy an expected exit code; no command ran", evidence);
          if (recover_streams)
            reject("reused compilation evidence cannot recover command streams; no command ran", evidence);
          if (retainedBytes > max_bytes)
            reject("reused compilation evidence exceeded the byte limit; retain the original receipt", evidence);
          return current;
        }
        if (current.completion_recovered === true && current.success !== true &&
            !(shutdownConfirmed(current) && current.success == null && current.tool_failure == null)) {
          reject("retained command outcome is failed or unresolved; reuse its provenance and output reference, not a dead handle", evidence,
            current.success === false ? ToolFailureCode.Failed : ToolFailureCode.UncertainEffects);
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
            if (accepted) {
              if (recover_streams && (current.status_only === true ||
                  cancelled || current.output_drained !== true || evidence.streams_complete !== true))
                reject("exact separate command streams are unavailable from the closed owner" + closedRecovery, evidence);
              if (retainedBytes > max_bytes)
                reject("command settled but its completed evidence exceeded the byte limit" + closedRecovery, evidence);
              evidence.ok = cleanCommandExit(current);
              evidence.success = current.success ?? evidence.ok;
              if (current.outcome) evidence.outcome = current.outcome;
              registerCommandEvidence(evidence, true);
              return evidence;
            }
            reject(
              (expectedCodes === undefined ? "command did not succeed" : `command did not settle with expected exit code ${expectedCodes.join(" or ")}`) +
                ` (exit_code=${current.exit_code ?? "unknown"}, ` +
                `execution_state=${current.execution_state ?? ExecutionState.Unknown}, ` +
                `process_exited=${current.process_exited ?? "unknown"})`,
              evidence,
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
        if (retainedBytes >= max_bytes)
          reject("command evidence byte limit reached; retain these observations and resume only the retained handle", evidence);
        // A writable pipe, TTY, ambiguous capability or shutdown is not an
        // unattended wait. Never extend a short or explicit collection later,
        // even if a subsequent receipt reports closed input.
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
        // observation, so keep waiting on the same handle; a process that stays
        // silent stops at the wait budget with that silence named.
        const silent =
          !exited &&
          current.session_capabilities.observation?.reason === ExecObservationReason.NoOutputObserved;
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
              evidence, ToolFailureCode.TimedOut,
            );
          }
          // The nested deadline caps observation even when the native interact operation
          // floors the requested yield at five seconds. Reserve both the
          // manager's OUTPUT_FINALIZATION_RESERVE and NESTED_POLL_MARGIN;
          // otherwise the last part of the window repeatedly issues zero-duration polls.
          // Keep the owner attached; a passive wait or a race could lose it.
          // A background completion can consume the tail between handoff and
          // the first poll, even when the caller supplied a contiguous prefix.
          // Don't speculate for a smaller budget or an uninterrupted launch.
          const resumed = launch === undefined && prior.length === 0 && observations.length === 1;
          const recover = recover_streams || (autoRecover && caps.close_stdin === true &&
            caps.shutdown == null && observedStreamBytes < max_bytes - retainedBytes &&
            ((!streamsExact && observedStreamBytes > 0) || (resumed && max_bytes === maxEvidenceBytes)));
          current = await processInteraction()({
            session_id: session,
            incarnation,
            wait_for_output: false,
            yield_time_ms: remaining,
            ...(recover ? { recover_streams: true } : {}),
          }, { timeout_ms: remaining + returnMarginMs });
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
      if (launch.pipe_stdin === true || launch.tty === true)
        throw new TypeError("run_command requires a noninteractive command; use exec_command for stdin or a TTY");
      // Refuse a malformed expectation before the command exists.
      expectedExitCodes(options?.expected_exit_code);
      return collectCommand(await capability("exec_command")(launch), options, [], undefined, launch);
    },
  });

  Object.defineProperty(globalThis, "await_command", {
    value: async function await_command(initial, options) {
      return collectCommand(initial, options);
    },
  });
}
