  // Canonical helper evidence is not a diagnostic preview. Clone data
  // descriptors without invoking user code, retaining every node and control
  // field. Storage's existing byte admission rejects an oversized snapshot
  // before changing a key; display overflow uses canonical cell-output custody.
  // Only recovery of an uncaught error's results supplies an omission counter. Ordinary
  // canonical transport/storage remains strict and never silently drops data.
  let cloneWork;
  const accessorOmitted = '[accessor omitted]';
  function canonicalError(error, display = false, omissions) {
    const active = new Set();
    const completed = new WeakMap();
    const unsupported = message => {
      if (!omissions) throw new TypeError(message);
      ++omissions.count;
      const marker = Object.create(null);
      marker.code_mode_evidence_omitted = true;
      marker.reason = message;
      return marker;
    };
    function clone(value, depth = 0) {
      if (typeof value === 'function' || typeof value === 'symbol')
        return unsupported('Unsupported canonical error evidence value');
      if (value === null || typeof value !== 'object') return value;
      if (depth >= 128 || isProxy(value) || active.has(value))
        return unsupported('Canonical error evidence is cyclic, proxied, or too deep');
      if (completed.has(value)) return completed.get(value);
      takeCloneWork();
      if (display && unmodifiedNativeEvidence(value)) {
        completed.set(value, value);
        return value;
      }
      const isError = isNativeError(value);
      // Diagnostic causes can be circular or arbitrarily deep. Preserve the
      // complete result map while keeping those diagnostics bounded.
      // Canonical transport/storage never accepts this lossy fallback.
      if (display && depth > 0 && isError && !descriptor(value, 'results')) {
        const projected = errorProjection(value);
        completed.set(value, projected);
        return projected;
      }
      // Nested errors share this clone's active/depth guards: a second
      // canonicalError here would let mutually nested errors recurse forever.
      const proto = prototype(value);
      if (!isError && proto !== null && proto !== objectPrototype && proto !== arrayPrototype)
        return unsupported('Canonical error evidence must contain plain data');
      active.add(value);
      try {
        const array = Array.isArray(value);
        const result = array ? [] : Object.create(null);
        if (array) result.length = descriptor(value, 'length').value;
        const names = isError ? [...new Set(['name', 'message', 'cause', 'evidence', 'results',
          ...keys(value).filter(key => key !== 'stack')])] : keys(value);
        const command = commandEvidenceOf(value);
        takeCloneWork(names.length);
        for (const key of names) {
          if (array && key === 'length') continue;
          let field = descriptor(value, key);
          if (!field && isError && key === 'name' && proto !== null && !isProxy(proto))
            field = descriptor(proto, key);
          if (!field) continue;
          // Do not invoke getters or omit caller edits to the built-in wrapper.
          if (command && !field.enumerable && field.configurable &&
              ((key === 'output' && hasOwn(field, 'get') &&
                field.get === command.output && field.set === undefined) ||
               (key === 'exit_code' && hasOwn(field, 'value') && !field.writable &&
                field.value === command.exitCode))) continue;
          const content = 'value' in field ? clone(field.value, depth + 1) :
            unsupported('Canonical error evidence cannot contain accessors');
          Object.defineProperty(result, key, {value: content,
            enumerable: true, writable: true, configurable: true});
        }
        completed.set(value, result);
        return result;
      } finally { active.delete(value); }
    }
    return clone(error);
  }
  // Uncaught results need failure isolation, not the global body-stripping
  // diagnostic preview. Encode each native node/value independently. Only an
  // unsupported field receives an explicit marker; exact siblings stay exact.
  function graphEvidence(value, maxBytes, encode) {
    if (!value || typeof value !== 'object' || isProxy(value) || maxBytes < 2) return null;
    let remaining = maxBytes - 2; // Outer braces
    const rows = [];
    const take = bytes => {
      if (bytes > remaining) throw budgetExceeded;
      remaining -= bytes;
    };
    const quote = key => {
      take(jsonStringBytes(key, true, remaining));
      return stringify(key);
    };
    const omitted = reason => '{"code_mode_evidence_omitted":true,"reason":' + stringify(reason) + '}';
    const attempt = (item, key, allowance) => {
      try {
        const json = encode(item, key, allowance);
        return json === null ? {reason: 'canonical_byte_limit'} :
          json === '{}' ? {omitted: true} : {field: stringSlice(json, 1, -1)};
      } catch (error) {
        return {reason: error === cloneWorkExceeded ? 'canonical_work_limit' : 'unserializable_field'};
      }
    };
    try {
      for (const id of keys(value)) {
        if (rows.length) take(1);
        const node = descriptor(value, id);
        if (node && 'value' in node && node.value && typeof node.value === 'object' &&
            !isProxy(node.value) && [null, objectPrototype].includes(prototype(node.value))) {
          take(3); // Colon and node braces
          const name = quote(id);
          const status = descriptor(node.value, 'status')?.value;
          const fields = [], incomplete = [];
          let omissionCount = 0;
          const evidencePrefix = '"_codex_evidence":{"complete":false,"incomplete_fields":[';
          const evidenceSuffix = '],"omission_count":';
          // Admit each field once, with the key and its comma charged to the
          // same budget as its content. Reserve metadata when first needed.
          for (const key of keys(node.value)) {
            const field = descriptor(node.value, key);
            const allowance = Math.max(0, remaining - Number(fields.length !== 0));
            let part = field && 'value' in field ? attempt(field.value, key, allowance) :
              {reason: 'unserializable_field'};
            let losses = 0;
            if (part.reason === 'unserializable_field' && field && 'value' in field) {
              const omissions = {count: 0};
              try {
                const canonical = withCloneWork(allowance,
                  () => canonicalError(field.value, false, omissions));
                part = attempt(canonical, key, allowance);
              } catch (error) {
                if (error === cloneWorkExceeded) part = {reason: 'canonical_work_limit'};
              }
              if (part.field !== undefined) losses = omissions.count;
            }
            if (part.omitted) {
              // Optional fields follow JSON object semantics. Keep essential
              // settlement slots actionable with explicit, non-budget causes.
              if (!(key === 'status' || (key === 'value' && status === BatchStatus.Fulfilled) ||
                    (key === 'reason' && status === BatchStatus.Rejected))) continue;
              part.reason = typeof field.value === 'function' || typeof field.value === 'symbol'
                ? 'unsupported_value' : 'json_undefined';
            }
            if (fields.length) take(1);
            if (part.field !== undefined) {
              take(utf8Length(part.field));
              fields.push(part.field);
            } else {
              const marker = omitted(part.reason);
              take(marker.length + 1);
              fields.push(quote(key) + ':' + marker);
              ++losses;
            }
            if (losses) {
              if (!incomplete.length) {
                // Don't overwrite a custom node's field with recovery metadata.
                if (hasOwn(node.value, '_codex_evidence')) return null;
                take(evidencePrefix.length + evidenceSuffix.length + 2); // comma and final brace
              } else take(1);
              const prevDigits = omissionCount ? String(omissionCount).length : 0;
              omissionCount += losses;
              take(String(omissionCount).length - prevDigits);
              incomplete.push(quote(key));
            }
          }
          if (incomplete.length)
            fields.push(evidencePrefix + incomplete.join(',') + evidenceSuffix + omissionCount + '}');
          rows.push(name + ':{' + fields.join(',') + '}');
        } else {
          const part = node && 'value' in node ? attempt(node.value, id, remaining) :
            {reason: 'unsupported_node'};
          if (part.field !== undefined) {
            take(utf8Length(part.field));
            rows.push(part.field);
          } else {
            const marker = '{"_codex_evidence":{"complete":false},"value":' +
              omitted(part.reason || 'json_undefined') + '}';
            take(marker.length + 1);
            rows.push(quote(id) + ':' + marker);
          }
        }
      }
      return '{' + rows.join(',') + '}';
    } catch (error) {
      // If even a truthful marker cannot be admitted, let the caller use
      // bounded control recovery. Don't silently claim a partial map.
      if (error === budgetExceeded) return null;
      throw error;
    }
  }
  let canonicalSerialization = false;
  const nativeFailureMessages = new WeakMap();
  const nativeFailureMessageOf = nativeFailureMessages.get.bind(nativeFailureMessages);
  const setNativeFailureMessage = nativeFailureMessages.set.bind(nativeFailureMessages);
  // Only the bridge can register its canonical, single-field failure envelope.
  // Reverify the actual caught error rather than trusting its current shape.
  function registerNativeFailureMessage(error, message) {
    if (message.length > 4096) return;
    const failure = descriptor(error, 'tool_failure')?.value;
    const snapshot = parseExact(message);
    if (keys(snapshot).length === 1 && hasOwn(snapshot, 'tool_failure') &&
        same(failure, snapshot.tool_failure)) {
      setNativeFailureMessage(error, {message, failure, snapshot: snapshot.tool_failure, names: keys(error)});
    }
  }
  function repeatsToolFailure(owner, value) {
    const registered = nativeFailureMessageOf(owner);
    if (!registered || registered.message !== value) return false;
    const names = keys(owner);
    const failure = descriptor(owner, 'tool_failure')?.value;
    return failure === registered.failure && names.length === registered.names.length &&
      names.every((name, index) => name === registered.names[index]) &&
      same(failure, registered.snapshot);
  }
  // One command receipt reaches a helper's evidence as terminal, as the last
  // observation and often as a whole stream. Shared by ordinary printing and by
  // caught errors; undefined means print the value as it is.
  function commandDisplay(item, diagnostic = false) {
    const command = commandEvidenceOf(item);
    if (command?.terminal && descriptor(item, 'terminal')?.value === command.terminal &&
        descriptor(item, 'observations')?.value === command.observations &&
        descriptor(item, 'observations').enumerable && descriptor(item, 'terminal').enumerable &&
        command.count > 0 && command.observations.length === command.count &&
        descriptor(command.observations, command.observations.length - 1)?.value === command.terminal &&
        prototype(item) === objectPrototype && !descriptor(item, 'toJSON') &&
        !descriptor(objectPrototype, 'toJSON') && inert(command.observations, new Set()) &&
        keys(item).every(key => {
          const field = descriptor(item, key);
          return !field.enumerable || key === 'observations' || key === 'terminal' ||
            // The collector's own plain-data stream coverage, printed as is.
            (key === 'stream_ranges' && 'value' in field && isArray(field.value) && inert(field.value, new Set())) ||
            ('value' in field && (field.value === null || ['boolean','string','number'].includes(typeof field.value)));
        })) {
      // Same object in the same displayed array, not a reconstructed or
      // cross-request reference. The terminal keeps its native projection.
      // Keep terminal controls first even if the display is cut short.
      const observations = [];
      for (let i = 0; i < command.observations.length - 1; i++) {
        const field = descriptor(command.observations, i);
        if (!field || !('value' in field)) return undefined;
        observations.push(field.value);
      }
      observations.push({same_as: 'terminal'});
      const display = {...item, observations};
      // Hide only the unchanged collector aliases of a native quiet receipt.
      // The script retains the original streams and can print them explicitly.
      const receipt = get(command.terminal);
      if (receipt?.projected?.quiet_success === true && !receipt.root &&
          same(command.terminal, receipt.original) && display.streams_complete === true &&
          display.stdout === receipt.original.stdout && display.stderr === receipt.original.stderr) {
        delete display.stdout;
        delete display.stderr;
        return display;
      }
      // Only the projector renders the private retained_stdout layout. A
      // diagnostic can also be serialized directly, with a raw terminal.
      const projected = receipt?.projected;
      if (!diagnostic && projected && !receipt.root && hasOwn(projected, 'display_only') &&
          !hasOwn(projected, 'output') && !hasOwn(receipt.original, 'display_only') &&
          display.ok === true && display.success === true && display.exit_code === 0 &&
          display.streams_complete === true && display.stream_chunks_complete === true &&
          display.stderr === '' && receipt.original.stderr === '' &&
          typeof display.stdout === 'string' && display.stdout === receipt.original.stdout &&
          display.stdout === receipt.original.output && originalDisplayRealm() &&
          same(command.terminal, receipt.original) &&
          same(display.stream_ranges, receipt.original.stream_ranges)) {
        // These fields encode stdout itself, unlike merged or normalized
        // output layouts. Name the visible encoding, not a literal alias.
        const layout = ['stdout_line_runs', 'stdout_path_lines', 'stdout_numbered_hits', 'stdout_git_rows']
          .find(key => hasOwn(projected, key) && !hasOwn(receipt.original, key));
        if (layout) {
          display.stdout = {encoded_by: 'terminal.' + layout};
          return display;
        }
      }
      // A polled command can also deliver all exact stdout at settlement.
      // Alias only when the literal terminal display is that entire stream;
      // split stdout, stderr, hidden fields and lossy displays keep their independent data.
      const transcript = descriptor(command.terminal, 'retained_output_complete')?.value === true
        ? 'retained_output' : 'output';
      const alias = 'terminal.' + transcript;
      const terminalOutput = descriptor(command.terminal, transcript);
      const terminalDisplay = get(command.terminal)?.projected?.[transcript];
      if (display.streams_complete === true &&
          typeof display.stdout === 'string' && display.stdout.length >= 64 &&
          display.stderr === '' &&
          terminalOutput?.enumerable && terminalOutput.value === display.stdout &&
          terminalDisplay === display.stdout) {
        display.stdout = {same_as: alias};
      } else if (display.streams_complete === true && terminalOutput?.enumerable &&
          typeof terminalOutput.value === 'string' &&
          terminalDisplay === terminalOutput.value) {
        // Same rule for a failure that wrote only stderr, and for pipes that
        // differ from the terminal text solely by Windows line endings.
        const name = display.stderr === '' ? 'stdout' : display.stdout === '' ? 'stderr' : undefined;
        const stream = name && display[name];
        if (typeof stream === 'string' && stream.length >= 64) {
          if (stream === terminalOutput.value) display[name] = {same_as: alias};
          else if (stringReplaceAll(stream, '\r\n', '\n') === terminalOutput.value &&
              stringReplaceAll(terminalOutput.value, '\n', '\r\n') === stream)
            display[name] = {same_as: alias, line_endings: 'crlf'};
        }
      }
      return display;
    }
    return undefined;
  }
  // Display-only: retain native errors in scripts, but never print opaque {}.
  function errorProjection(error, remaining = 16384, controlsFirst = true) {
    const seen = new Set();
    const failure = !isProxy(error) && descriptor(error, 'tool_failure')?.value;
    const nativeFailure = failure && typeof failure === 'object' && !isProxy(failure);
    const code = nativeFailure ? descriptor(failure, 'code')?.value : undefined;
    const message = nativeFailure ? descriptor(failure, 'message')?.value : undefined;
    const details = nativeFailure ? descriptor(failure, 'details')?.value : undefined;
    const plainDetails = details && typeof details === 'object' && !isProxy(details);
    // The shared display rules decide what a printed failure repeats. Give them
    // only the bounded message, never the whole failure.
    const shownFailure = part =>
      projectTool(stringify({tool_failure: part}), null, 'exec_command')?.tool_failure;
    const errorEvidenceUnavailable = '[error evidence unavailable]';
    const syntaxMessage = code === ToolFailureCode.InvalidSyntax && typeof message === 'string' &&
      message.length <= remaining && plainDetails &&
      descriptor(details, 'handler_refusal')?.value === 'powershell_syntax'
      ? shownFailure({code, message, details: {handler_refusal: 'powershell_syntax'}})?.message
      : undefined;
    function bounded(value, depth = 0, settledNodes = false) {
      if (remaining <= 0 || depth >= 8) return "[error details truncated]";
      if (typeof value === 'string') {
        const count = Math.min(4096, remaining);
        remaining -= Math.min(value.length, count);
        return value.length > count ? value.slice(0, count) + "[truncated]" : value;
      }
      if (value === null || typeof value !== 'object') return value;
      if (unmodifiedNativeEvidence(value)) return value;
      if (isProxy(value)) return errorEvidenceUnavailable;
      if (seen.has(value)) return "[circular error evidence]";
      seen.add(value);
      const nativeError = isNativeError(value);
      if (!nativeError) value = commandDisplay(value, true) ?? value;
      const array = Array.isArray(value);
      const result = Object.create(null);
      const fields = array ? (result.entries = Object.create(null)) : result;
      let names;
      try {
        if (array) result.original_length = descriptor(value, 'length')?.value;
        names = nativeError ? [...new Set(['name', 'message', 'cause', 'evidence', 'results',
          ...keys(value).filter(key => key !== 'stack')])] :
          keys(value).filter(key => !(array && key === 'length'));
      } catch { return errorEvidenceUnavailable; }
      if (controlsFirst) {
        const controls = ['tool_failure', 'code', 'effects', 'retry_safe', 'safe_next_actions', 'live_operations', 'field_errors',
          'status', 'artifact_id', 'session_id', 'recovery', 'continuation',
          'complete', 'execution_state', 'exit_code', 'process_exited', 'session_capabilities',
          'name', 'message', 'reason', 'step_id', 'terminal', 'value', 'initial', 'observations',
          'blocked_by'];
        names.sort((a, b) => (a === 'tool_failure' ? -1 : Number(!controls.includes(a))) -
          (b === 'tool_failure' ? -1 : Number(!controls.includes(b))));
      }
      const selectedNames = names.slice(0, 64);
      for (const [index, key] of selectedNames.entries()) {
        if (remaining <= 0) { result.details_omitted = true; break; }
        if (key.length > 512 || key.length + 8 > remaining) { result.details_omitted = true; continue; }
        remaining -= key.length + 8;
        // Diagnostic getters must not prevent successful siblings from printing.
        try {
          let field = descriptor(value, key);
          if (!field && nativeError && key === 'name') {
            const proto = prototype(value);
            if (proto !== null && !isProxy(proto)) field = descriptor(proto, key);
          }
          if (key === 'message' && field && 'value' in field &&
              repeatsToolFailure(value, field.value)) continue;
          if (field) {
            // Partition the budget of settled results instead of letting an
            // early body hide later statuses and live handles.
            const available = remaining;
            if (settledNodes) remaining = Math.floor(remaining / (selectedNames.length - index));
            const allowance = remaining;
            const displayValue = value === failure && key === 'message' && syntaxMessage !== undefined
              ? syntaxMessage : field.value;
            fields[key] = 'value' in field ? bounded(displayValue, depth + 1,
              nativeError && key === 'results') : accessorOmitted;
            if (settledNodes) remaining = available - (allowance - remaining);
          }
        } catch { fields[key] = errorEvidenceUnavailable; }
      }
      if (names.length > 64) result.details_omitted = true;
      // A complete list prints as a list; its length is stated only beside a cut or sparse one.
      if (array && !result.details_omitted && names.length === result.original_length &&
          names.every((name, index) => name === `${index}` && descriptor(fields, name)))
        return names.map(name => fields[name]);
      return result;
    }
    return bounded(error);
  }
  // Helper envelopes must remain actionable at their full legal size.
  // Do not let a diagnostic property/string budget become persisted evidence.
  // Ordinary errors still use bounded display; all originals remain untouched.
  Object.defineProperty(NativeError.prototype, 'toJSON', {
    value: function toJSON() {
      if (canonicalSerialization) return canonicalError(this);
      return descriptor(this, 'results') ? canonicalError(this, true) : errorProjection(this);
    },
    writable: true, configurable: true,
  });
  const errorSerializer = NativeError.prototype.toJSON;
  // Storage has already serialized ordinary errors through canonicalError.
  // They are opaque diagnostics, not native receipts. Never import provenance
  // from their projected fields or accept a caller-selected serializer.
  const errorPrototypes = new Set([TypeError.prototype, RangeError.prototype, SyntaxError.prototype,
    URIError.prototype, ReferenceError.prototype, EvalError.prototype, AggregateError.prototype]);
  function storedDiagnostic(value, proto) {
    const base = NativeError.prototype;
    return isNativeError(value) && !descriptor(value, 'toJSON') &&
      (proto === base || (errorPrototypes.has(proto) && prototype(proto) === base && !descriptor(proto, 'toJSON'))) &&
      prototype(base) === objectPrototype && descriptor(base, 'toJSON')?.value === errorSerializer;
  }
