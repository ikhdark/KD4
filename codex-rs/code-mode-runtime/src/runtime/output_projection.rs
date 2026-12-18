//! Model-only serialization of unmodified tool return objects. Weak keys avoid
//! retaining results after JavaScript releases them. Trusted display recipes
//! travel only with their values through the existing store/load path.
use codex_code_mode_protocol::OutputAttribution;
use serde_json::Value;

use super::RuntimeState;
use super::value::json_to_v8;

const PROJECTOR: &str = r#"((isProxy, boxedKind, projectTool, isNativeError) => {
  const stringify = JSON.stringify;
  const parse = JSON.parse;
  const rawJSON = JSON.rawJSON;
  const isRawJSON = JSON.isRawJSON;
  const NativeString = String;
  const booleanValue = Function.prototype.call.bind(Boolean.prototype.valueOf);
  const isArray = Array.isArray;
  const charCodeAt = Function.prototype.call.bind(String.prototype.charCodeAt);
  const NativeError = Error;
  const displayReplacer = (_key, item) =>
    typeof item === 'bigint' ? {$bigint: item.toString()} : item;
  const toBigInt = BigInt;
  const isSafeInteger = Number.isSafeInteger;
  // Unsafe integer JSON lexemes require at least 16 decimal digits. A cheap
  // conservative scan lets ordinary tool packets use native parsing without
  // visiting every property in a reviver. Digits inside strings only cause a
  // false positive and retain the exact-integer path.
  const possibleUnsafeInteger = RegExp.prototype.exec.bind(/[0-9]{16}/);
  const integerLexeme = RegExp.prototype.exec.bind(/^-?[0-9]+$/);
  const parseExact = value => possibleUnsafeInteger(value) === null ? parse(value) :
    parse(value, (_key, item, context) =>
      typeof item === 'number' && !isSafeInteger(item) &&
      integerLexeme(context.source) !== null ? toBigInt(context.source) : item);
  const keys = Object.getOwnPropertyNames;
  const descriptor = Object.getOwnPropertyDescriptor;
  const hasOwn = Object.hasOwn;
  const prototype = Object.getPrototypeOf;
  const objectPrototype = Object.prototype;
  const arrayPrototype = Array.prototype;
  // The display algorithm predates attribution and uses ordinary realm
  // intrinsics. Keep its behavior for customized realms, but do not type the
  // output of a traversal that can call replaced methods or prototype hooks.
  const ownKeys = Reflect.ownKeys;
  const global = globalThis;
  const globalNames = ['Object', 'Array', 'Map', 'Set', 'Math', 'Number'];
  const globalFields = globalNames.map(name => descriptor(global, name));
  const arrayIterator = prototype([][Symbol.iterator]());
  const displayIntrinsics = [
    objectPrototype, arrayPrototype, Function.prototype, Map.prototype,
    Set.prototype, RegExp.prototype, BigInt.prototype, String.prototype,
    arrayIterator, prototype(arrayIterator),
  ].map(object => {
    const names = ownKeys(object);
    return {object, parent: prototype(object), names, fields: names.map(name => descriptor(object, name))};
  });
  const displayStatics = [[Object, 'create'], [Object, 'defineProperty'],
    [Array, 'isArray'], [Array, Symbol.species], [Math, 'max'], [Number, 'MAX_SAFE_INTEGER']]
    .map(([object, name]) => ({object, name, field: descriptor(object, name)}));
  function sameField(actual, expected) {
    return actual && actual.enumerable === expected.enumerable &&
      actual.configurable === expected.configurable &&
      (hasOwn(expected, 'value')
        ? hasOwn(actual, 'value') && actual.writable === expected.writable && actual.value === expected.value
        : !hasOwn(actual, 'value') && actual.get === expected.get && actual.set === expected.set);
  }
  let attributionQuarantined = false;
  function originalDisplayRealm() {
    try {
      for (let i = 0; i < globalNames.length; ++i)
        if (!sameField(descriptor(global, globalNames[i]), globalFields[i])) return false;
      // Global lexical bindings can shadow a property on the global object.
      const bindings = [Object, Array, Map, Set, Math, Number];
      for (let i = 0; i < bindings.length; ++i)
        if (bindings[i] !== globalFields[i].value) return false;
      for (let i = 0; i < displayIntrinsics.length; ++i) {
        const {object, parent, names, fields} = displayIntrinsics[i];
        if (prototype(object) !== parent || ownKeys(object).length !== names.length) return false;
        for (let j = 0; j < names.length; ++j)
          if (!sameField(descriptor(object, names[j]), fields[j])) return false;
      }
      for (let i = 0; i < displayStatics.length; ++i) {
        const {object, name, field} = displayStatics[i];
        if (!sameField(descriptor(object, name), field)) return false;
      }
      return true;
    } catch { return false; }
  }
  function attributionRealmIntact() {
    // A replaced intrinsic could have retained a cached recipe. Restoring
    // prototypes does not re-authenticate data across that boundary.
    if (!attributionQuarantined && !originalDisplayRealm()) attributionQuarantined = true;
    return !attributionQuarantined;
  }
  const projections = new WeakMap();
  // Native response identity is independent of display eligibility. A clone or
  // caller-selected formatter must never manufacture extraction provenance.
  const sources = new WeakMap();
  const sourceOf = sources.get.bind(sources);
  const setSource = sources.set.bind(sources);
  // This registration closure is installed only in the built-in command
  // helper. Its two private convenience aliases are not wire evidence.
  const commandEvidence = new WeakMap();
  const commandEvidenceOf = commandEvidence.get.bind(commandEvidence);
  const setCommandEvidence = commandEvidence.set.bind(commandEvidence);
  const defineProperty = Object.defineProperty;
  const registerCommandEvidence = (value, completed = false) => {
    const observations = value.observations;
    const output = () => {
      let joined = "";
      for (let index = 0; index < observations.length; ++index)
        joined += observations[index]?.output ?? "";
      // A retained transcript is a fallback, not another display delta or
      // exact separate pipe data.
      const terminal = value.terminal;
      return !joined && terminal?.retained_output_complete === true &&
        typeof terminal.retained_output === "string" ? terminal.retained_output : joined;
    };
    defineProperty(value, 'output', {get: output, configurable: true});
    setCommandEvidence(value, {
      // Only fresh, settled collections (returned or rejected) can use the
      // display terminal/last-observation alias. Loading never confers it.
      terminal: completed ? value.terminal : undefined,
      observations: completed ? observations : undefined,
      count: completed ? observations.length : 0,
      outputObservations: observations,
      output,
      exitCode: descriptor(value, 'exit_code')?.value,
    });
  };
  // A diff preview deliberately hides oversized bodies from text(). Keep just
  // those bytes as optional, quota-charged history, never as source evidence.
  const histories = new WeakMap();
  const historyOf = histories.get.bind(histories);
  const keepHistory = histories.set.bind(histories);
  const historyRows = new WeakSet();
  const isHistoryRow = historyRows.has.bind(historyRows);
  const markRow = historyRows.add.bind(historyRows);
  let restoreHistory;
  registerCommandEvidence.installHistory = restore => {
    restoreHistory = restore;
    return (value, omitted) => {
      if (!attributionRealmIntact()) return;
      for (const file of value.files) markRow(file);
      keepHistory(value, {baseline: stringify(value), omitted});
    };
  };
  // Only helper-created views participate. Store hidden data before its nested
  // presentation records so native read provenance can bind on restore.
  const reviewViews = new WeakMap();
  const reviewField = reviewViews.get.bind(reviewViews);
  const markReview = reviewViews.set.bind(reviewViews);
  // A compact review is presentation only. Guard both the contextual
  // sections and the non-enumerable change-only evidence across store/load.
  let hasReviewDisplays = false;
  const reviewDisplays = new WeakMap();
  const lookupReview = reviewDisplays.get.bind(reviewDisplays);
  const keepReview = reviewDisplays.set.bind(reviewDisplays);
  const reviewDisplay = target => {
    const entry = lookupReview(target);
    return entry && same(target, entry.original) ? entry.display : undefined;
  };
  // Save only a recipe marker, never a second copy of the review bodies.
  let compactReview;
  registerCommandEvidence.installReviewDisplay = render => { compactReview = render; };
  registerCommandEvidence.reviewView = (target, name, value, compactable) => {
    defineProperty(target, name, {value});
    markReview(target, name);
    if (compactable && compactReview && attributionRealmIntact() && inert(target, new Set())) {
      const display = compactReview(target, value);
      if (!display) return target;
      const raw = stringify(target);
      const compact = stringify(display);
      if (compact.length < raw.length) {
        const original = parse(raw);
        defineProperty(original, name, {value:parse(stringify(value))});
        hasReviewDisplays = true;
        keepReview(target, {original, display:parse(compact)});
      }
    }
    return target;
  };
  // A command helper owns a private data copy of its launch receipt. Let that
  // copy print like the receipt. Only the display recipe is shared: no source,
  // trusted-frame or extraction identity, and get()/same() still compare the
  // copy with the native original, so any edit to it prints in full.
  registerCommandEvidence.copyDisplay = (copy, packet) => {
    const entry = packet !== null && typeof packet === 'object' ? lookup(packet) : undefined;
    if (!entry || entry.disabled || entry.root || entry.fragment || entry.sourceFragments) return;
    set(copy, {recipeRoot: entry.recipeRoot ?? entry, path: entry.path ?? []});
  };
  const isCommandOutput = (value, field) => typeof field?.get === 'function' &&
    field.get === commandEvidenceOf(value)?.output && !field.set && !field.enumerable;
  const sourceSnapshot = source => source.baseline?.original ??
    parseExact(source.baseline?.serialized ?? source.serialized);
  const lookup = projections.get.bind(projections);
  const set = projections.set.bind(projections);
  // The edit-only fallback contains the exact bodies omitted by the
  // shared review budget. Keep them addressable (and storable) without
  // silently appending them all to text(file.changed).
  registerCommandEvidence.boundReviewDisplay = view => {
    if (!attributionRealmIntact() || !inert(view, new Set())) return;
    const original = parse(stringify(view));
    const {remaining, ...summary} = original;
    if (remaining.length) set(view, {original, projected: {
      ...summary, remaining_changes: remaining.length, bodies: 'file.changed.remaining',
    }});
  };
  const preserveFragmentReceipts = entry => {
    if (entry.fragment && !entry.fragmentReceiptsRestored) {
      // Whole-envelope printing may abbreviate success and source bounds. A
      // separately selected row has no parent envelope to supply those facts.
      // Restore only native receipt fields, before the existing mutation guards.
      const restore = (display, original) => {
        if (!display || typeof display !== 'object' || !original ||
            typeof original !== 'object') return display;
        const result = {...display};
        for (const field of ['selector', 'status', 'complete', 'canonical_range']) {
          if (descriptor(original, field))
            result[field] = original[field];
        }
        return result;
      };
      entry.projected = entry.fragment === 'rows'
        ? entry.projected.map((row, index) => restore(row, entry.original[index]))
        : restore(entry.projected, entry.original);
      entry.fragmentReceiptsRestored = true;
    }
    return entry;
  };
  const get = value => {
    const entry = lookup(value);
    if (!entry || entry.disabled) return undefined;
    if (!entry.lazy && !entry.recipeRoot) return preserveFragmentReceipts(entry);
    const root = entry.recipeRoot || entry;
    if (root.lazy) {
      root.projected = projectTool(root.serialized, root.namespace, root.toolName, root.extractionSource);
      root.disabled = root.projected === undefined;
      if (!root.disabled || root.extractionSource) root.original = parseExact(root.serialized);
      root.lazy = false;
      delete root.serialized;
    }
    if (root.disabled) { entry.disabled = true; return undefined; }
    if (entry.recipeRoot) {
      let original = root.original, projected = root.projected;
      for (const key of entry.path) {
        original = original?.[key];
        projected = projected?.[key];
      }
      if (projected === undefined) { entry.disabled = true; return undefined; }
      entry.original = original;
      entry.projected = projected;
      entry.rootOriginal = root.original;
      delete entry.recipeRoot;
      delete entry.path;
    }
    return preserveFragmentReceipts(entry);
  };
  // Display cloning must not erase native receipt identity before the normal
  // projector sees it. Mutated values and custom serializers still opt out.
  function unmodifiedNativeEvidence(value) {
    const entry = get(value);
    return entry && inert(value, new Set()) && same(value, entry.original) &&
      (!entry.root || same(entry.root, entry.rootOriginal));
  }
  // Canonical helper evidence is not a diagnostic preview. Clone data
  // descriptors without invoking user code, retaining every node and control
  // field. Storage's existing byte admission rejects an oversized snapshot
  // before changing a key; display overflow uses canonical cell-output custody.
  // Only uncaught-graph recovery supplies an omission counter. Ordinary
  // canonical transport/storage remains strict and never silently drops data.
  let cloneWork;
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
      // graph's complete node/value map while keeping those diagnostics bounded.
      // Canonical transport/storage never accepts this lossy fallback.
      if (display && depth > 0 && isError && !descriptor(value, 'results')) {
        const projected = errorProjection(value);
        completed.set(value, projected);
        return projected;
      }
      // Nested graph errors share this clone's active/depth guards. Restarting
      // canonicalError here allowed mutually nested graphs to recurse forever.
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
  // Uncaught graphs need failure isolation, not the global body-stripping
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
              if (!(key === 'status' || (key === 'value' && status === 'fulfilled') ||
                    (key === 'reason' && status === 'rejected'))) continue;
              part.reason = typeof field.value === 'function' || typeof field.value === 'symbol'
                ? 'unsupported_value' : 'json_undefined';
            }
            if (fields.length) take(1);
            if (part.field !== undefined) {
              take(utf8Size(part.field));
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
            take(utf8Size(part.field));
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
      // bounded control recovery. Don't silently claim a partial graph.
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
  function commandDisplay(item) {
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
      // A polled command can also deliver all exact stdout at settlement.
      // Alias only when the literal terminal display is that entire stream;
      // split stdout, stderr, hidden fields and lossy displays keep their independent data.
      const terminalOutput = descriptor(command.terminal, 'output');
      if (display.streams_complete === true &&
          typeof display.stdout === 'string' && display.stdout.length >= 64 &&
          display.stderr === '' &&
          terminalOutput?.enumerable && terminalOutput.value === display.stdout &&
          get(command.terminal)?.projected?.output === display.stdout) {
        display.stdout = {same_as: 'terminal.output'};
      } else if (display.streams_complete === true && terminalOutput?.enumerable &&
          typeof terminalOutput.value === 'string' &&
          get(command.terminal)?.projected?.output === terminalOutput.value) {
        // Same rule for a failure that wrote only stderr, and for pipes that
        // differ from the terminal text solely by Windows line endings.
        const name = display.stderr === '' ? 'stdout' : display.stdout === '' ? 'stderr' : undefined;
        const stream = name && display[name];
        if (typeof stream === 'string' && stream.length >= 64) {
          if (stream === terminalOutput.value) display[name] = {same_as: 'terminal.output'};
          else if (stringReplaceAll(stream, '\r\n', '\n') === terminalOutput.value)
            display[name] = {same_as: 'terminal.output', line_endings: 'crlf'};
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
    // Caught errors are projected here rather than as native tool results. Use
    // the same verified duplicate-reason rule on just the bounded message, not
    // on the original failure or its recovery fields.
    const syntaxMessage = code === 'invalid_syntax' && typeof message === 'string' &&
      message.length <= remaining && details && typeof details === 'object' &&
      !isProxy(details) && descriptor(details, 'handler_refusal')?.value === 'powershell_syntax'
      ? projectTool(stringify({tool_failure: {code, message, details: {handler_refusal: 'powershell_syntax'}}}),
          null, 'exec_command')?.tool_failure?.message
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
      if (isProxy(value)) return '[error evidence unavailable]';
      if (seen.has(value)) return "[circular error evidence]";
      seen.add(value);
      const nativeError = isNativeError(value);
      if (!nativeError) value = commandDisplay(value) ?? value;
      const array = Array.isArray(value);
      const result = Object.create(null);
      const fields = array ? (result.entries = Object.create(null)) : result;
      let names;
      try {
        if (array) result.original_length = descriptor(value, 'length')?.value;
        names = nativeError ? [...new Set(['name', 'message', 'cause', 'evidence', 'results',
          ...keys(value).filter(key => key !== 'stack')])] :
          keys(value).filter(key => !(array && key === 'length'));
      } catch { return '[error evidence unavailable]'; }
      if (controlsFirst) {
        const controls = ['tool_failure', 'code', 'effects', 'retry_safe', 'safe_next_actions', 'live_operations', 'field_errors',
          'status', 'artifact_id', 'session_id', 'recovery', 'continuation',
          'complete', 'execution_state', 'exit_code', 'process_exited', 'session_capabilities',
          'name', 'message', 'reason', 'step_id', 'terminal', 'value', 'initial', 'observations',
          'blocked_by', 'missing_capabilities', 'omitted_capabilities'];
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
            // A caught graph Error goes through toJSON before the replacer.
            // Partition its existing budget instead of letting an early body
            // hide later settled statuses and live handles.
            const available = remaining;
            if (settledNodes) remaining = Math.floor(remaining / (selectedNames.length - index));
            const allowance = remaining;
            const displayValue = value === failure && key === 'message' && syntaxMessage !== undefined
              ? syntaxMessage : field.value;
            fields[key] = 'value' in field ? bounded(displayValue, depth + 1,
              nativeError && key === 'results') : '[accessor omitted]';
            if (settledNodes) remaining = available - (allowance - remaining);
          }
        } catch { fields[key] = '[error evidence unavailable]'; }
      }
      if (names.length > 64) result.details_omitted = true;
      return result;
    }
    return bounded(error);
  }
  // Helper envelopes must remain actionable at the full legal graph capacity.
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
  function same(value, original, depth = 0) {
    if (value === original) return true;
    if (depth >= 128 || value === null || original === null ||
        typeof value !== 'object' || typeof original !== 'object') return false;
    // Descriptor equality cannot prove serialization equivalence for a Proxy.
    // Check before any prototype/descriptor operation could invoke its traps.
    if (isProxy(value) || isProxy(original)) return false;
    if (prototype(value) !== prototype(original)) return false;
    const names = keys(original);
    if (keys(value).length !== names.length) return false;
    for (const name of names) {
      const field = descriptor(value, name);
      const source = descriptor(original, name);
      // Never evaluate accessors a second time or replace a changed result.
      if (!field || !('value' in field) || field.enumerable !== source.enumerable ||
          !same(field.value, source.value, depth + 1)) return false;
    }
    return true;
  }
  // Root memoization is safe only if this serialization cannot execute user
  // code between rows. Inspect data descriptors without calling getters or
  // proxy traps, including roots referenced only by selected fragments.
  function inert(value, seen, depth = 0, storing = false) {
    if (typeof value === 'function') return false;
    if (value === null || typeof value !== 'object') return true;
    if (depth >= 128 || isProxy(value)) return false;
    if (seen.has(value)) return true;
    seen.add(value);
    const proto = prototype(value);
    if (proto !== null && proto !== objectPrototype && proto !== arrayPrototype)
      return storing && storedDiagnostic(value, proto);
    if (prototype(objectPrototype) !== null || prototype(arrayPrototype) !== objectPrototype ||
        descriptor(objectPrototype, 'toJSON') || descriptor(arrayPrototype, 'toJSON')) return false;
    for (const name of keys(value)) {
      const field = descriptor(value, name);
      // Derived views are non-enumerable and never part of stored JSON.
      if (storing && field && !field.enumerable &&
          ((name === 'changed' && isHistoryRow(value)) ||
           ((name === 'snapshot' || name === 'all_files') && historyOf(value)))) continue;
      if (storing && name === 'output' && isCommandOutput(value, field)) continue;
      if (!field || !('value' in field) || !inert(field.value, seen, depth + 1, storing)) return false;
    }
    const entry = get(value);
    return !entry?.root || inert(entry.root, seen, depth + 1, storing);
  }
  // Native escaping won a narrow ASCII probe; this predicate instead avoids
  // allocating that full escaped copy. Match JSON's lone-surrogate rules.
  const escapes = text => {
    for (let i = 0; i < text.length; ++i) {
      const cp = charCodeAt(text, i);
      if (cp < 32 || cp === 34 || cp === 92) return true;
      if (cp >= 0xd800 && cp <= 0xdfff) {
        const next = charCodeAt(text, i + 1);
        if (cp > 0xdbff || !(next >= 0xdc00 && next <= 0xdfff)) return true;
        ++i;
      }
    }
    return false;
  };
  const stringIndexOf = Function.prototype.call.bind(String.prototype.indexOf);
  const stringSlice = Function.prototype.call.bind(String.prototype.slice);
  const stringCodePointAt = Function.prototype.call.bind(String.prototype.codePointAt);
  const stringReplaceAll = Function.prototype.call.bind(String.prototype.replaceAll);
  const lineCount = text => {
    let count = 1, offset = -1;
    while ((offset = stringIndexOf(text, '\n', offset + 1)) !== -1) ++count;
    return count;
  };
  const utf8Size = text => {
    let size = 0;
    for (let i = 0; i < text.length; ++i) {
      const cp = stringCodePointAt(text, i);
      size += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
      if (cp > 0xffff) ++i;
    }
    return size;
  };
  // Labels print source_sha256 as `source_sha256 || canonical_sha256`. Name an
  // equal decoded identity once, as the native protocol projection does;
  // readers resolve canonical_sha256 ?? source_sha256. Native results, script
  // provenance and capture records keep both fields.
  const distinctCanonical = source =>
    source.canonical_sha256 === (source.source_sha256 || source.canonical_sha256)
      ? undefined : source.canonical_sha256;
  function displaySize(value, utf8 = false) {
    let stringSize = 0;
    // Keep native traversal, user serializers and BigInt display conversion.
    // Count primitive string contents, leaving only empty strings in the
    // temporary JSON skeleton instead of materializing escaped source bodies.
    const skeleton = stringify(value, (key, item) => {
      item = displayReplacer(key, item);
      if (typeof item !== 'string') return item;
      for (let i = 0; i < item.length; ++i) {
        const cp = charCodeAt(item, i);
        if (cp === 34 || cp === 92) stringSize += 2;
        else if (cp < 32)
          stringSize += cp === 8 || cp === 9 || cp === 10 || cp === 12 || cp === 13 ? 2 : 6;
        else if (cp >= 0xd800 && cp <= 0xdfff) {
          const next = charCodeAt(item, i + 1);
          if (cp <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
            stringSize += utf8 ? 4 : 2;
            ++i;
          } else stringSize += 6;
        } else stringSize += utf8 ? cp < 0x80 ? 1 : cp < 0x800 ? 2 : 3 : 1;
      }
      return '';
    });
    return stringSize + (utf8 ? utf8Size(skeleton) : skeleton.length);
  }
  // Shared hydration is scoped to its parent response. A selected row may not
  // contain the earlier body, so resolve it from the retained immutable parent.
  function standaloneFragment(fragment, source, cache) {
    const bodies = value => {
      if (Array.isArray(value)) return value.flatMap(bodies);
      if (!value || typeof value !== 'object') return [];
      if (value.canonical_range && (typeof value.text === 'string' || value.data_base64)) return [value];
      if (Array.isArray(value.results)) return bodies(value.results);
      return value.selector?.kind === 'search' && value.status === 'ok'
        ? bodies(value.value?.hydrated_ranges || []) : [];
    };
    const local = bodies(fragment);
    let cached = cache?.get(source);
    if (cache && !cached) {
      cached = {bodies: bodies(source), ranges: new Map(), positions: new Map()};
      cache.set(source, cached);
    }
    const retained = cached?.bodies || bodies(source);
    const covers = (body, range) => body.canonical_range.start <= range.start && body.canonical_range.end >= range.end;
    const resolve = item => {
      if (Array.isArray(item)) return item.map(resolve);
      if (!item || typeof item !== 'object') return item;
      if (item.shared === true && item.canonical_range) {
        const range = item.canonical_range;
        if (local.some(body => covers(body, range))) return item;
        const key = range.start + ':' + range.end;
        if (cached?.ranges.has(key)) {
          const {shared, ...rest} = item;
          return {...rest, text: cached.ranges.get(key)};
        }
        const body = retained.find(body => covers(body, range));
        if (body && typeof body.text === 'string') {
          // Sparse UTF-8 checkpoints belong only to this immutable parent and
          // serialization. Distinct tail ranges must not rescan its full prefix.
          let index = cached?.positions.get(body);
          if (!index) {
            index = {points: [[0, body.canonical_range.start]], chars: 0,
              bytes: body.canonical_range.start};
            cached?.positions.set(body, index);
          }
          const width = cp => cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
          while (index.bytes < range.end && index.chars < body.text.length) {
            const cp = stringCodePointAt(body.text, index.chars);
            index.bytes += width(cp);
            index.chars += cp > 0xffff ? 2 : 1;
            if (index.chars - index.points[index.points.length - 1][0] >= 1024)
              index.points.push([index.chars, index.bytes]);
          }
          let low = 0, high = index.points.length;
          while (low + 1 < high) {
            const mid = (low + high) >>> 1;
            if (index.points[mid][1] <= range.start) low = mid;
            else high = mid;
          }
          let [chars, offset] = index.points[low], start;
          while (offset <= range.end && chars <= body.text.length) {
            if (offset === range.start) start = chars;
            if (offset === range.end && start !== undefined) {
              const text = stringSlice(body.text, start, chars);
              cached?.ranges.set(key, text);
              const {shared, ...rest} = item;
              return {...rest, text};
            }
            if (chars === body.text.length || (offset > range.start && start === undefined)) break;
            const cp = stringCodePointAt(body.text, chars);
            offset += width(cp);
            chars += cp > 0xffff ? 2 : 1;
          }
        }
        return {...item, recovery: {tool: 'read_tool_output',
          source_sha256: source.source_sha256 || source.canonical_sha256,
          canonical_sha256: distinctCanonical(source), source_encoding: source.source_encoding,
          selector_encoding: source.selector_encoding, selector_coordinate_space: source.selector_coordinate_space,
          arguments: {artifact_id: source.artifact_id,
            selectors: [{kind: 'bytes', start: range.start, end: range.end}]}}};
      }
      if (item.selector?.kind === 'search' && item.status === 'ok' && item.value?.hydrated_ranges)
        return {...item, value: {...item.value, hydrated_ranges: resolve(item.value.hydrated_ranges)}};
      return item;
    };
    return resolve(fragment);
  }
  // Registered results, including ones inside batches, keep their JSON shape
  // in a one-line envelope. Counted text bodies follow in traversal order.
  // Only tool-owned text slots qualify, never arbitrary user JSON strings.
  function smallerFrame(projected, raw) {
    // Include all attribution and conservative batch body-index overhead. Raw
    // bodies contribute the same UTF-8 bytes in both forms; escaped JSON and
    // added framing differ only in their surrounding representation.
    const framedLength = displaySize(raw.envelope, true) + raw.texts.reduce((size, body) =>
      size + displaySize({body: Number.MAX_SAFE_INTEGER, ...body.source}, true) + 11 + utf8Size(body.text), 0);
    return framedLength < displaySize(projected, true) ? raw : undefined;
  }
  function sourceDisplay(projected, original) {
    if (!Array.isArray(projected.results) || !Array.isArray(original.results)) return projected;
    const hash = original.canonical_sha256 || original.source_sha256;
    if (typeof hash !== 'string' || hash.length !== 64) return projected;
    let eligible = false;
    const restore = (row, native) => {
      const range = native?.canonical_range;
      if (typeof row?.text !== 'string' || native?.complete === false ||
          !isSafeInteger(range?.start) || !isSafeInteger(range?.end) ||
          range.end - range.start < 256) return row;
      eligible = true;
      return {...row, canonical_range: range};
    };
    const results = projected.results.map((row, index) => {
      const native = original.results[index];
      if (row?.selector?.kind === 'search' && Array.isArray(row.value?.hydrated_ranges))
        return {...row, value: {...row.value, hydrated_ranges: row.value.hydrated_ranges.map((range, index) =>
          restore(range, native?.value?.hydrated_ranges?.[index]))}};
      return restore(row, native);
    });
    if (!eligible) return projected;
    const display = {...projected, results};
    for (const field of ['source_sha256', 'canonical_sha256'])
      if (original[field] !== undefined) display[field] = original[field];
    if (original.source_sha256 !== undefined && display.canonical_sha256 === original.source_sha256)
      delete display.canonical_sha256;
    return display;
  }
  function rawText(projected, fragment, source = projected, original = projected, standalone = false) {
    if (fragment) {
      const raw = rawText({results: fragment === 'rows' ? projected : [projected]}, undefined, source,
        {results: fragment === 'rows' ? original : [original]}, true);
      if (!raw) return undefined;
      const rows = fragment === 'rows' ? projected : [projected];
      const unframed = rows.some(row => typeof row?.text !== 'string' &&
        !(row?.selector?.kind === 'search' && row.value?.hydrated_ranges?.some(range => typeof range?.text === 'string')));
      const selected = fragment === 'rows' ? raw.envelope.results : raw.envelope.results[0];
      // All labels in a native results array have the same registered parent.
      // The request reader already binds body IDs to an enclosing source.
      // Do not change the representation of individual or mixed-origin rows.
      if (fragment === 'rows' && raw.texts.length > 1 && raw.texts.length === rows.length
          && typeof source.path === 'string' && source.path.length > 0
          && typeof source.environment_id === 'string' && typeof source.artifact_id === 'string'
          && typeof source.source_sha256 === 'string' && /^[0-9a-f]{64}$/.test(source.source_sha256)
          && original.every(row => row.selector?.kind === 'lines' && row.status === 'ok'
            && row.complete === true && row.canonical_range && !row.continuation)) {
        const {selector, canonical_range, complete, text_lines, ...scope} = raw.texts[0].source;
        for (const {source: label} of raw.texts)
          for (const field of keys(scope)) delete label[field];
        return {envelope: {...scope, results: selected}, texts: raw.texts};
      }
      // Non-text rows have no source body label. Preserve their trusted parent
      // identity in presentation only, after the existing mutation guards.
      const envelope = unframed ? {source: {
        path: source.path, artifact_id: source.artifact_id,
        source_sha256: source.source_sha256 || source.canonical_sha256,
        canonical_sha256: distinctCanonical(source), source_encoding: source.source_encoding,
        selector_encoding: source.selector_encoding, selector_coordinate_space: source.selector_coordinate_space,
        environment_id: source.environment_id,
        canonical_uri: source.path === undefined ? source.canonical_uri : undefined,
      }, [fragment === 'rows' ? 'results' : 'result']: selected} : selected;
      return {envelope, texts: raw.texts};
    }
    if (projected === null || typeof projected !== 'object' || Array.isArray(projected)) {
      return undefined;
    }
    if (typeof projected.output === 'string' && !('results' in projected)) {
      const {output, ...envelope} = projected;
      if (!escapes(output)) return undefined;
      const text_lines = lineCount(output);
      envelope.output_lines = text_lines;
      return smallerFrame(projected, {envelope, texts: [{text: output, source: {
        path: source.path, artifact_id: source.artifact_id,
        session_id: source.session_id, chunk_id: source.chunk_id, field: 'output',
        text_lines,
      }}]});
    }
    if (Array.isArray(projected.results) && !('output' in projected)) {
      const texts = [];
      const frame = (item, native = item) => {
        if (item === null || typeof item !== 'object' || typeof item.text !== 'string') {
          return item;
        }
        const {text, ...rest} = item;
        const text_lines = lineCount(text);
        // Coordinates and body boundaries live once, in the counted label.
        // The envelope keeps a stable body index plus all independent metadata.
        // Unknown caller fields retain the legacy representation unchanged.
        let header;
        if (!('body' in rest) && !('text_lines' in rest)) {
          const {selector, canonical_range, ...fields} = rest;
          header = {...fields, body: Number.MAX_SAFE_INTEGER};
        }
        // A whole result's envelope already shows its path and artifact; a
        // selected fragment prints without one, so only its label names them.
        // Only an incomplete body needs its completeness repeated here.
        texts.push({text, header, source: {
          ...(standalone ? {path: source.path, artifact_id: source.artifact_id,
            source_sha256: source.source_sha256 || source.canonical_sha256,
            canonical_sha256: distinctCanonical(source), source_encoding: source.source_encoding,
            selector_encoding: source.selector_encoding, selector_coordinate_space: source.selector_coordinate_space,
            environment_id: source.environment_id, canonical_uri: source.canonical_uri} : {}),
          // Compact display may omit native coordinates. Keep them once in the
          // body label, bound to the same unmodified native row as its text.
          selector: item.selector ?? native?.selector,
          canonical_range: item.canonical_range ?? native?.canonical_range,
          complete: (item.complete ?? native?.complete) === true ? undefined : (item.complete ?? native?.complete),
          text_lines}});
        return header || {...rest, text_lines};
      };
      const results = projected.results.map((result, index) => {
        const native = original.results?.[index];
        const framed = frame(result, native);
        if (result?.selector?.kind === 'search' &&
            Array.isArray(result.value?.hydrated_ranges)) {
          return {...framed, value: {...result.value,
            hydrated_ranges: result.value.hydrated_ranges.map((range, index) =>
              frame(range, native?.value?.hydrated_ranges?.[index]))}};
        }
        return framed;
      });
      // Standalone registered rows have no parent envelope. Even a short or
      // empty body needs its trusted source label, not just its text/range.
      if (!texts.some(body => escapes(body.text)) && !standalone) return undefined;
      const raw = {envelope: {...projected, results}, texts};
      return standalone ? raw : smallerFrame(projected, raw);
    }
    if (Array.isArray(projected.content)) {
      const texts = [];
      const content = projected.content.map((item, index) => {
        if (item?.type !== 'text' || typeof item.text !== 'string' || 'text_lines' in item) return item;
        const {text, ...rest} = item;
        const text_lines = lineCount(text);
        texts.push({text, source: {field: `content[${index}].text`, text_lines}});
        return {...rest, text_lines};
      });
      if (!texts.some(body => escapes(body.text))) return undefined;
      const envelope = {...projected, content};
      // Short MCP messages should not grow just to acquire a frame. Budget
      // conservatively for body indices when this result is nested in a batch.
      const framedLength = displaySize(envelope) + texts.reduce((size, body) =>
        size + displaySize({body: Number.MAX_SAFE_INTEGER, ...body.source}) + 11 + body.text.length, 0);
      if (framedLength >= displaySize(projected)) return undefined;
      return {envelope, texts};
    }
    return undefined;
  }
  const budgetExceeded = new NativeError('Canonical JSON byte budget exceeded');
  const cloneWorkExceeded = new NativeError('Error evidence exceeds the bounded clone work allowance');
  function takeCloneWork(units = 1) {
    if (cloneWork !== undefined && (cloneWork -= units) < 0) throw cloneWorkExceeded;
  }
  function withCloneWork(limit, render) {
    const previous = cloneWork;
    // A descriptor or object consumes at least one work unit, independent
    // of how often its completed clone is later visited by JSON.stringify.
    // Allow minimum diagnostic overhead for very small output limits.
    cloneWork = Math.max(128, limit);
    try { return render(); }
    finally { cloneWork = previous; }
  }
  function jsonStringBytes(text, quoted, allowance) {
    let bytes = quoted ? 2 : 0;
    if (bytes + text.length > allowance) throw budgetExceeded;
    for (let i = 0; i < text.length; ++i) {
      const cp = charCodeAt(text, i);
      if (quoted && (cp === 34 || cp === 92)) bytes += 2;
      else if (quoted && cp < 32)
        bytes += (cp === 8 || cp === 9 || cp === 10 || cp === 12 || cp === 13) ? 2 : 6;
      else if (cp < 128) ++bytes;
      else if (cp < 2048) bytes += 2;
      else if (cp >= 0xd800 && cp <= 0xdfff) {
        const next = charCodeAt(text, i + 1);
        if (cp <= 0xdbff && next >= 0xdc00 && next <= 0xdfff) {
          bytes += 4; ++i;
        } else bytes += quoted ? 6 : 3;
      } else bytes += 3;
      if (bytes > allowance) throw budgetExceeded;
    }
    return bytes;
  }
  function canonicalReplacer(maxBytes) {
    let remaining = maxBytes, root = true;
    const parents = [];
    // A batch can reference the same immutable body repeatedly. Cache only
    // successfully counted strings, within this traversal and a small bound;
    // every occurrence still spends its full encoded byte cost.
    let stringCosts;
    let cachedChars = 0;
    const take = bytes => {
      if (bytes > remaining) throw budgetExceeded;
      remaining -= bytes;
    };
    const stringBytes = (text, quoted) => {
      // Don't hash a huge string for the cache before rejecting its lower bound.
      if (text.length + (quoted ? 2 : 0) > remaining) throw budgetExceeded;
      const cached = quoted && text.length >= 512 ? stringCosts?.get(text) : undefined;
      if (cached !== undefined) { take(cached); return; }
      const bytes = jsonStringBytes(text, quoted, remaining);
      take(bytes);
      if (quoted && text.length >= 512 && (stringCosts?.size || 0) < 256 &&
          cachedChars + text.length <= 4 * 1024 * 1024) {
        (stringCosts ??= new Map()).set(text, bytes);
        cachedChars += text.length;
      }
    };
    return function bounded(key, item) {
      if (typeof item === 'bigint') {
        if (item < -9223372036854775808n || item > 18446744073709551615n)
          throw new RangeError('BigInt exceeds the exact JSON integer transport range');
        item = rawJSON(item.toString());
      }
      // JSON unboxes these after its replacer. Do that once at the same point,
      // so custom coercions are neither repeated nor omitted by accounting.
      if (item !== null && typeof item === 'object') {
        // Native brand checks neither invoke proxy traps nor depend on a
        // wrapper retaining its original prototype.
        const kind = boxedKind(item);
        if (kind === 1) item = +item;
        else if (kind === 2) item = NativeString(item);
        else if (kind === 3) item = booleanValue(item);
      }
      while (parents.length && parents[parents.length - 1].value !== this) parents.pop();
      const parent = parents[parents.length - 1];
      const omitted = item === undefined || typeof item === 'function' || typeof item === 'symbol';
      if (omitted && !parent?.array) { root = false; return item; }
      if (!root && parent) {
        if (parent.count++) take(1);
        if (!parent.array) { stringBytes(key, true); take(1); }
      }
      root = false;
      if (omitted || item === null) take(4);
      else if (typeof item === 'string') stringBytes(item, true);
      else if (typeof item === 'number' || typeof item === 'boolean') take(stringify(item).length);
      else if (isRawJSON(item)) stringBytes(item.rawJSON, false);
      else {
        take(2);
        parents.push({value: item, array: isArray(item), count: 0});
      }
      return item;
    };
  }
  function extractResult(value, options) {
    const fail = message => { throw new TypeError('extract_result: ' + message); };
    const source = value && typeof value === 'object' && !isProxy(value) ? sourceOf(value) : undefined;
    if (!source || !inert(value, new Set())) fail('requires an unmodified native tool result');
    const snapshot = sourceSnapshot(source);
    if (!same(value, snapshot)) fail('native tool result was modified');
    if (!inert(options, new Set())) fail('options must contain inert data');
    const encode = item => {
      try { return stringify(item, canonicalReplacer(1024 * 1024)); }
      catch (error) { if (error === budgetExceeded) fail('formatted result exceeds 1 MiB'); throw error; }
    };
    encode(options);
    const shape = (object, required, optional = []) => {
      if (!object || typeof object !== 'object' || isArray(object) ||
          keys(object).some(key => !descriptor(object, key).enumerable ||
            (!required.includes(key) && !optional.includes(key))) ||
          required.some(key => !descriptor(object, key))) fail('invalid declaration fields');
    };
    // JSON object equality is independent of member order and whether the
    // caller used a null prototype; mutation guards intentionally are not.
    const equal = (left, right, depth = 0) => {
      if (left === right) return true;
      if (depth >= 128 || left === null || right === null ||
          typeof left !== 'object' || typeof right !== 'object' || isArray(left) !== isArray(right)) return false;
      const names = keys(left);
      return names.length === keys(right).length && names.every(key => {
        const field = descriptor(right, key);
        return field && equal(descriptor(left, key).value, field.value, depth + 1);
      });
    };
    const pointer = path => {
      if (typeof path !== 'string' || (path !== '' && !path.startsWith('/')) ||
          /~(?:[^01]|$)/.test(path)) fail('requires exact RFC 6901 pointers');
      return path === '' ? [] : path.slice(1).split('/').map(key => key.replace(/~1/g, '/').replace(/~0/g, '~'));
    };
    const at = (object, path) => {
      for (const key of pointer(path)) {
        if (object === null || typeof object !== 'object' ||
            (isArray(object) && !/^(0|[1-9][0-9]*)$/.test(key))) fail('missing value at ' + path);
        const field = descriptor(object, key);
        if (!field || !('value' in field)) fail('missing value at ' + path);
        object = field.value;
      }
      return object;
    };
    shape(options, ['fields', 'format'], ['row']);
    const {fields, format} = options;
    if (!isArray(fields) || fields.length < 1 || fields.length > 64 ||
        !['json', 'text', 'csv', 'tsv'].includes(format)) fail('requires 1..64 fields and an explicit json/text/csv/tsv format');
    let selected = snapshot, prefix = '';
    const rowField = descriptor(options, 'row');
    if (rowField) {
      const row = rowField.value;
      shape(row, ['pointer', 'where']);
      const rows = at(snapshot, row.pointer);
      if (!isArray(rows) || !isArray(row.where) || row.where.length < 1 || row.where.length > 64)
        fail('row requires an array pointer and 1..64 equality predicates');
      for (const filter of row.where) {
        shape(filter, ['pointer', 'value']);
        pointer(filter.pointer);
      }
      let found = -1;
      for (let index = 0; index < rows.length; ++index) {
        // A missing predicate field is not an equal value, even for null.
        const matches = row.where.every(filter => {
          let field = rows[index];
          for (const key of pointer(filter.pointer)) {
            if (!field || typeof field !== 'object' ||
                (isArray(field) && !/^(0|[1-9][0-9]*)$/.test(key))) return false;
            const member = descriptor(field, key);
            if (!member || !('value' in member)) return false;
            field = member.value;
          }
          return equal(field, filter.value);
        });
        if (!matches) continue;
        if (found !== -1) fail('ambiguous row: more than one match');
        found = index;
      }
      if (found === -1) fail('missing row: no match');
      selected = rows[found];
      prefix = row.pointer + '/' + found;
    }
    const values = Object.create(null), pointers = Object.create(null), seen = new Set();
    for (const field of fields) {
      shape(field, ['name', 'pointer']);
      if (typeof field.name !== 'string' || field.name.length === 0 || seen.has(field.name))
        fail('field names must be nonempty and unique');
      seen.add(field.name);
      values[field.name] = at(selected, field.pointer);
      pointers[field.name] = prefix + field.pointer;
    }
    // Bound selected data before allocating delimited or textual copies.
    const json = encode(values);
    const scalar = item => {
      if (item === null || !['string', 'number', 'boolean', 'bigint'].includes(typeof item))
        fail('text/csv/tsv require non-null scalar values');
      return NativeString(item);
    };
    let text;
    if (format === 'json') text = json;
    else if (format === 'text') {
      if (fields.length !== 1) fail('text requires exactly one field');
      text = scalar(values[fields[0].name]);
    } else {
      const delimiter = format === 'csv' ? ',' : '\t';
      const quote = item => {
        const text = scalar(item);
        return text.includes(delimiter) || /["\r\n]/.test(text) ? '"' + text.replace(/"/g, '""') + '"' : text;
      };
      text = fields.map(field => quote(field.name)).join(delimiter) + '\r\n' +
        fields.map(field => quote(values[field.name])).join(delimiter) + '\r\n';
    }
    const identity = Object.create(null);
    for (const key of ['path', 'artifact_id', 'source_thread_id', 'source_sha256', 'canonical_sha256',
      'source_encoding', 'selector_encoding', 'selector_coordinate_space', 'environment_id', 'canonical_uri',
      'git_source', '_meta', 'session_id', 'session_capabilities', 'raw_output_artifact_id',
      'complete', 'file_complete', 'retained_artifact_complete', 'coverage_complete']) {
      const field = descriptor(snapshot, key);
      if (field) identity[key] = field.value;
    }
    // Clone through the captured exact codec. Scripts may edit the return
    // value without changing native source identity or the selection recipe.
    return parseExact(encode({text, values, provenance: {tool: source.tool, runtime_tool_call_id: source.callId,
      source: identity, selection: options, pointers}}));
  }
  function registerSourceRows(value, root, results) {
    const trustedFrame = attributionRealmIntact();
    const rows = (values, path) => {
      set(values, {recipeRoot: root, path, fragment: 'rows', root: value, trustedFrame});
      values.forEach((row, i) => {
        if (row === null || typeof row !== 'object') return;
        const rowPath = [...path, i];
        set(row, {recipeRoot: root, path: rowPath, fragment: 'row', root: value, trustedFrame});
        if (row.selector?.kind === 'search' && isArray(row.value?.hydrated_ranges))
          rows(row.value.hydrated_ranges, [...rowPath, 'value', 'hydrated_ranges']);
      });
    };
    rows(results, ['results']);
  }
  // Search transformations consume structured rows, never final [source ...]
  // frames. Leave unchanged children at their original identities so the
  // normal display traversal can still attribute and frame their bodies.
  function registerSearchDisplay(value, original, context) {
    if (!isArray(original?.files) || !inert(value, new Set()) || !same(value, original)) return;
    const paged = hasOwn(original, 'pagination');
    const multipattern = isArray(original.pattern);
    const files = value.files.map(file => {
      if (file === null || typeof file !== 'object' || isArray(file)) return file;
      const display = {...file};
      let changed = false;
      if (paged && isSafeInteger(context) && context >= 0 &&
          file.hydration?.complete === true && file.source?.complete === true &&
          file.source.delivered_selection_complete === true) {
        const source = projectPageSource(file, context);
        if (source !== undefined) { display.source = source; changed = true; }
      }
      if (multipattern && isArray(file.pattern_counts)) {
        display.pattern_counts = file.pattern_counts.map(item => {
          if (!item || typeof item !== 'object' || !hasOwn(item, 'pattern')) return item;
          const {pattern, ...count} = item;
          changed = true;
          return count;
        });
      }
      if (original.complete === true) {
        const ranges = projectSearchLineRanges(display);
        changed ||= ranges;
        if (!paged) {
          if (multipattern && projectSparseFileCounts(display, original.pattern_counts))
            changed = true;
          if (file.source) {
            if (projectVerifiedPreviews(display, file)) changed = true;
          } else if (projectUniformSearchPreviews(display, ranges) ||
                     (multipattern && projectMixedSearchCounts(display))) {
            changed = true;
          }
        }
      }
      return changed ? display : file;
    });
    const paths = original.complete === true && !paged && !hasOwn(value, 'file_paths')
      ? projectSearchPaths(files) : undefined;
    if (paths || files.some((file, index) => file !== value.files[index])) {
      const projected = paths ? {file_paths: paths.file_paths, ...value, files: paths.files} : {...value, files};
      set(value, {original, projected, searchContext: context});
    }
  }
  function projectSearchPaths(files) {
    // Factor only literal directory prefixes; keep mixed Windows separators
    // and case. Never change a native source locator or a paginated path.
    if (files.length < 4 || !files.every(file => typeof file?.path === 'string' &&
        !hasOwn(file, 'path_suffix') && !hasOwn(file, 'source') && !hasOwn(file, 'hydration'))) return;
    let prefix = files[0].path;
    for (const file of files) {
      let end = 0;
      while (end < prefix.length && prefix[end] === file.path[end]) ++end;
      if (!end) return;
      prefix = prefix.slice(0, end);
    }
    prefix = prefix.slice(0, Math.max(prefix.lastIndexOf('/'), prefix.lastIndexOf('\\')) + 1);
    if (!prefix || files.some(file => file.path.length === prefix.length)) return;
    const file_paths = {prefix, rule: 'path = prefix + path_suffix (literal)'};
    // JSON escapes each prefix identically. Compare just the added header,
    // renamed keys and removed prefixes, without serializing hit bodies.
    const removed = (displaySize(prefix, true) - 2) * files.length;
    if (removed <= displaySize({file_paths}, true) - 1 + '_suffix'.length * files.length) return;
    return {file_paths, files: files.map(({path, ...row}) =>
      ({path_suffix: path.slice(prefix.length), ...row}))};
  }
  function projectSparseFileCounts(file, totals) {
    // Unlisted IDs have explicit zero pairs, not unknown counts. Preserve
    // the order of the root ID list and decline extended or partial rows.
    const counts = file.pattern_counts;
    if (!isArray(counts) || !isArray(totals) || counts.length !== totals.length ||
        counts.length < 4 || !counts.every((item, index) => typeof item?.id === 'string' &&
          item.id === totals[index]?.id && keys(item).length === 3 &&
          isSafeInteger(item.occurrences) && isSafeInteger(item.matching_lines))) return false;
    const nonzero = counts.filter(item => item.occurrences !== 0 || item.matching_lines !== 0);
    if (counts.length - nonzero.length < 2) return false;
    const compact = {order: 'root.pattern_counts', nonzero,
      unlisted_ids: {occurrences: 0, matching_lines: 0}};
    if (displaySize(compact, true) >= displaySize(counts, true)) return false;
    file.pattern_counts = compact;
    return true;
  }
  function projectPageSource(file, context) {
    if (!isArray(file.lines) || !file.lines.length) return undefined;
    const hits = file.lines.map(row => row?.line);
    if (!hits.every(line => isSafeInteger(line) && line > 0)) return undefined;
    const source = file.source;
    const entry = get(source);
    const native = entry && entry.sourceFragments && same(source, entry.original);
    const baseline = native ? entry.original : source;
    const display = native ? sourceDisplay(entry.projected, baseline) : source;
    const rows = display.results;
    // Do not trim errors, mixed selectors, or references to other bodies.
    if (!isArray(rows) || !isArray(baseline.results) || rows.length !== baseline.results.length ||
        !rows.every(row => row && typeof row.text === 'string' && !hasOwn(row, 'shared') &&
          (!hasOwn(row, 'status') || row.status === 'ok') &&
          (!hasOwn(row, 'complete') || row.complete === true) &&
          row.selector?.kind === 'lines' && isSafeInteger(row.selector.start) &&
          isSafeInteger(row.selector.end))) return undefined;
    const selectors = rows.map(row => row.selector);
    if (hits.some(hit => !selectors.some(({start, end}) => start <= hit && hit <= end)))
      return undefined;
    const retained = [];
    for (const [index, {start, end}] of selectors.entries()) {
      if (hits.some(hit => start - hit <= context && hit - end <= context))
        retained.push(index);
    }
    if (retained.length === rows.length) return undefined;
    const trimmed = {...display, results: retained.map(index => rows[index]),
      display_omitted_search_context_rows: rows.length - retained.length};
    if (native) {
      // This private view has no extraction identity. Pair each retained row
      // with its own native coordinates; never reinterpret renumbered rows.
      const frameOriginal = {...baseline, results: retained.map(index => baseline.results[index])};
      set(trimmed, {original: trimmed, projected: trimmed, sourceFragments: true, frameOriginal});
    }
    return trimmed;
  }
  function projectSearchLineRanges(file) {
    if (hasOwn(file, 'line_ranges') || !isArray(file.lines) || file.lines.length < 16) return false;
    const ranges = [];
    for (const row of file.lines) {
      const line = row?.line;
      if (!isSafeInteger(line) || line <= 0) return false;
      const last = ranges[ranges.length - 1];
      if (last) {
        if (line <= last[1]) return false;
        if (line === last[1] + 1) { last[1] = line; continue; }
      }
      ranges.push([line, line]);
      if (ranges.length > Math.floor(file.lines.length / 4)) return false;
    }
    file.lines = file.lines.map(({line, ...row}) => row);
    file.line_ranges = ranges;
    return true;
  }
  function projectUniformSearchPreviews(file, ranges) {
    if (!isArray(file.lines) || file.lines.length < 4 ||
        ['source', 'hydration', 'line_texts', 'line_pattern_counts'].some(key => hasOwn(file, key)))
      return false;
    const counts = file.lines[0]?.pattern_counts;
    if (!isArray(counts) || !counts.length || !file.lines.every(row =>
        keys(row).length === (ranges ? 2 : 3) && (ranges || isSafeInteger(row.line)) &&
        typeof row.text === 'string' && same(row.pattern_counts, counts))) return false;
    const lines = file.lines;
    delete file.lines;
    // Show the shared counts before the rows that rely on them, even
    // when a large result has to be delivered in several pieces.
    file.line_pattern_counts = counts;
    if (ranges) file.line_texts = lines.map(row => row.text);
    else file.lines = lines.map(({line, text}) => ({line, text}));
    return true;
  }
  function projectMixedSearchCounts(file) {
    if (!isArray(file.lines) || file.lines.length < 8 || hasOwn(file, 'line_count_sets') ||
        hasOwn(file, 'hydration')) return false;
    // Intern ordered pairs, not just IDs. Bound the dictionary, and compare
    // only the fields that change; previews can be much larger than counts.
    const index = new Map(), sets = [], indices = [];
    let saved = 0;
    for (const hit of file.lines) {
      const counts = hit.pattern_counts;
      if (hasOwn(hit, 'count_set_index') || !isArray(counts) ||
          !counts.every(p => typeof p?.id === 'string' &&
            isSafeInteger(p.occurrences) && keys(p).length === 2)) return false;
      const key = stringify(counts);
      if (!index.has(key)) {
        if (sets.length === 64) return false;
        index.set(key, sets.length);
        sets.push(counts);
      }
      const id = index.get(key);
      indices.push(id);
      saved += 'pattern_counts'.length + utf8Size(key) - 'count_set_index'.length - NativeString(id).length;
    }
    if (sets.length < 2 || saved <= displaySize({line_count_sets: sets}, true) - 1) return false;
    const lines = file.lines;
    delete file.lines;
    file.line_count_sets = sets;
    file.lines = lines.map(({pattern_counts, ...row}, i) => ({...row, count_set_index: indices[i]}));
    return true;
  }
  function projectVerifiedPreviews(display, file) {
    // Share only exact previews at verified line coordinates. Keep the
    // original source object so framing and extraction retain its identity.
    const source = file.source;
    if (!isArray(file.lines) || !file.lines.length || file.lines.length > 32 ||
        file.matches_verified !== file.lines.length || file.hydration?.complete !== true ||
        source.complete !== true || source.delivered_selection_complete !== true ||
        !isArray(source.results) || hasOwn(file, 'line_text_from')) return false;
    const byLine = new Map();
    for (const row of source.results) {
      if (row.selector?.kind !== 'lines' || row.status !== 'ok' || row.complete !== true ||
          typeof row.text !== 'string' || hasOwn(row, 'shared')) return false;
      const lines = row.text.split(/\r?\n/);
      for (let i = 0; i < lines.length && row.selector.start + i <= row.selector.end; i++)
        byLine.set(row.selector.start + i, lines[i]);
    }
    if (!file.lines.every(hit => !hit.truncated && typeof hit.text === 'string' &&
        byLine.get(hit.line) === hit.text)) return false;
    const shared = {line_text_from: 'source.results at each hit line',
      lines: display.lines.map(({text, ...hit}) => hit)};
    if (displaySize(shared, true) >= displaySize({lines: display.lines}, true)) return false;
    display.line_text_from = shared.line_text_from;
    display.lines = shared.lines;
    return true;
  }
  // This shape is a real read-file search selector, not the script-visible
  // search_files helper's reassembled object. Keep the original match count
  // even when the native display recipe packs the hit coordinates.
  function wholeNativeSearch(entry, value, rendered) {
    if (entry?.extractionSource !== true || entry.namespace !== null ||
        entry.toolName !== 'read_file' || !same(value, entry.original)) return undefined;
    const {path, results} = entry.original;
    if (typeof path !== 'string' || !path.length || path.length > 1024 ||
        utf8Size(path) > 1024 || !isArray(results) || results.length !== 1) return undefined;
    const row = results[0], search = row?.value;
    if (row?.selector?.kind !== 'search' || row.selector.start_byte > 0 ||
        row.status !== 'ok' || row.complete !== true || !search ||
        search.coverage_complete !== true || search.search_exhausted !== true ||
        search.remaining_match_count !== 0 || !isArray(search.matches) ||
        search.total_matches !== search.matches_returned ||
        search.matches.length !== search.matches_returned || !search.matches.length) return undefined;
    return {start: 0, end: utf8Size(rendered), path, hits: search.matches.length};
  }
  return function project(value, original, projected, sourceFragments) {
    if (arguments.length === 0) return registerCommandEvidence;
    if (arguments.length === 4 && original === 'search_display') {
      attributionRealmIntact();
      registerSearchDisplay(value, projected, sourceFragments);
      return;
    }
    if (arguments.length === 3 && original === 'native_failure_message') {
      registerNativeFailureMessage(value, projected);
      return;
    }
    if (arguments.length === 3 && original === 'native_file_results') {
      const root = lookup(value);
      if (root?.sourceFragments && isArray(projected)) registerSourceRows(value, root, projected);
      return;
    }
    if (arguments.length === 5 || arguments.length === 6) {
      const native = arguments[5];
      setSource(value, {serialized: original, tool: {namespace: projected, name: sourceFragments}, callId: native?.callId});
      if (native && !native.presentation) return;
      // Retain the transport string as an immutable mutation baseline. The
      // extra object graphs and display projection exist only when observed.
      const root = {lazy: true, serialized: original, namespace: projected,
        toolName: sourceFragments, sourceFragments: arguments[4], extractionSource: true};
      // Share the existing mutation baseline instead of retaining a second
      // transport body or reparsing it during extraction and storage capture.
      const source = sourceOf(value);
      source.baseline = root;
      delete source.serialized;
      set(value, root);
      if (root.sourceFragments && !native?.lazyFileResults && isArray(value.results))
        registerSourceRows(value, root, value.results);
      return;
    }
    // Only the native store/load callbacks can export/import this metadata.
    // Keep a small edit recipe, not a second copy of source text. Arbitrary
    // lookalike JSON never gains tool provenance.
    if (arguments.length === 2 && original === 'capture_presentation') {
      attributionRealmIntact();
      if (!inert(value, new Set(), 0, true)) return [[], false];
      const records = [];
      let required = false;
      const delta = (before, after, path = [], edits = []) => {
        if (same(before, after)) return edits;
        if (Array.isArray(before) && Array.isArray(after) && before.length === after.length) {
          for (let index = 0; index < after.length; index++) delta(before[index], after[index], [...path, String(index)], edits);
        } else if (before && after && typeof before === 'object' && typeof after === 'object' &&
            !Array.isArray(before) && !Array.isArray(after)) {
          for (const key of keys(before)) if (!descriptor(after, key)) edits.push({path: [...path, key], remove: true});
          for (const key of keys(after)) delta(descriptor(before, key)?.value, after[key], [...path, key], edits);
        } else edits.push({path, value: after});
        return edits;
      };
      const visit = (item, path, depth) => {
        if (!item || typeof item !== 'object' || depth >= 128) return;
        // canonicalError replaces this subtree with data. Continue visiting
        // its siblings, including intact read receipts in a mixed batch.
        if (isNativeError(item)) return;
        const review = reviewField(item);
        if (review) {
          const hidden = descriptor(item, review).value;
          required = true;
          const record = {path, review, hidden};
          if (hasReviewDisplays && reviewDisplay(item)) record.compactReview = true;
          records.push(record);
          visit(hidden, [...path, review], depth + 1);
        }
        const history = historyOf(item);
        if (history && attributionRealmIntact()) {
          // Only compare after the inert traversal above. A caller may
          // replace plain fields (including with BigInts) before storing.
          try {
            if (stringify(item) === history.baseline)
              records.push({path, diffHistory: history.omitted});
          } catch { /* optional history cannot prevent storing the preview */ }
          return;
        }
        const command = commandEvidenceOf(item);
        if (command && isCommandOutput(item, descriptor(item, 'output'))) {
          const observations = descriptor(item, 'observations');
          if (observations?.value === command.outputObservations && observations.enumerable &&
              descriptor(item, 'terminal')?.enumerable)
            records.push({path, commandOutput: true});
          // Persist only the alias recipe. Do not duplicate the presentation
          // of packets reached through both terminal and observations.
          return;
        }
        const source = sourceOf(item);
        if (source && same(item, sourceSnapshot(source)))
          records.push({path, extractionTool: source.tool, extractionCallId: source.callId});
        const entry = get(item);
        const unchanged = entry && same(item, entry.original) && (!entry.root || same(entry.root, entry.rootOriginal));
        if (unchanged && hasOwn(entry, 'searchContext')) {
          // Restore this recipe after its children. Storing the whole projected
          // envelope here would lose the identities of its native sources.
          records.push({path, searchContext: entry.searchContext});
        } else if (unchanged) {
          const display = entry.fragment ? standaloneFragment(entry.projected, entry.rootOriginal) : entry.projected;
          const source = entry.rootOriginal;
          records.push({path, edits: delta(item, display), fragment: entry.fragment,
            sourceFragments: entry.sourceFragments,
            source: source && {path: source.path, artifact_id: source.artifact_id,
              source_sha256: source.source_sha256, canonical_sha256: source.canonical_sha256,
              source_encoding: source.source_encoding, selector_encoding: source.selector_encoding,
              selector_coordinate_space: source.selector_coordinate_space,
              environment_id: source.environment_id, canonical_uri: source.canonical_uri}});
          return;
        }
        for (const key of keys(item)) {
          const field = descriptor(item, key);
          if (field.enumerable) visit(field.value, [...path, key], depth + 1);
        }
      };
      visit(value, [], 0);
      return [records, required];
    }
    if (arguments.length === 3 && original === 'restore_presentation') {
      attributionRealmIntact();
      const clone = item => project(project(item, 'serialize'), 'parse');
      const searches = [];
      for (const record of projected) {
        let target = value;
        for (const key of record.path) target = descriptor(target, key)?.value;
        if (!target || typeof target !== 'object') continue;
        if (hasOwn(record, 'searchContext')) {
          searches.push([target, record.searchContext]);
          continue;
        }
        if (hasOwn(record, 'review')) {
          if ((record.review === 'readbacks' || record.review === 'changed') &&
              !hasOwn(target, record.review))
            registerCommandEvidence.reviewView(target, record.review, record.hidden, record.compactReview);
          continue;
        }
        if (hasOwn(record, 'diffHistory')) {
          if (restoreHistory && attributionRealmIntact()) restoreHistory(target, record.diffHistory);
          continue;
        }
        if (record.commandOutput) {
          if (isArray(descriptor(target, 'observations')?.value) &&
              descriptor(target, 'terminal') && !descriptor(target, 'output'))
            registerCommandEvidence(target);
          continue;
        }
        if (record.extractionTool) {
          setSource(target, {serialized: project(target, 'serialize'), tool: record.extractionTool,
            callId: record.extractionCallId});
          continue;
        }
        let display = clone(target);
        for (const edit of record.edits) {
          if (!edit.path.length) { display = edit.value; continue; }
          let parent = display;
          for (const key of edit.path.slice(0, -1)) parent = descriptor(parent, key)?.value;
          const key = edit.path[edit.path.length - 1];
          if (edit.remove) delete parent[key];
          else Object.defineProperty(parent, key, {value: edit.value, enumerable: true, writable: true, configurable: true});
        }
        if (record.fragment) {
          // Reuse native source registration, including selectable descendants.
          // The private envelope also guards mutations of the restored parent.
          const root = {...record.source, results: record.fragment === 'rows' ? target : [target]};
          const shown = {...record.source, results: record.fragment === 'rows' ? display : [display]};
          project(root, clone(root), shown, true);
        } else project(target, clone(target), display, record.sourceFragments);
      }
      for (const [target, context] of searches.reverse())
        registerSearchDisplay(target, clone(target), context);
      return;
    }
    if (arguments.length === 3 && original === 'extract_result') {
      attributionRealmIntact();
      return extractResult(value, projected);
    }
    // The transport codec shares this cell-owned, captured serializer, not
    // script-overridable JSON methods. BigInt never silently becomes Number.
    if (arguments.length === 3 && original === 'graph_evidence') {
      return graphEvidence(value, projected, (item, key, allowance) => {
        // Preserve toJSON's original property-key argument while isolating
        // fields. This private wrapper cannot invoke a prototype serializer.
        const wrapper = Object.create(null);
        wrapper[key] = item;
        return project(wrapper, 'canonical', allowance + 2); // Private braces
      });
    }
    if (arguments.length === 2 ||
        (arguments.length === 3 && (original === 'canonical' || original === 'helper_evidence'))) {
      if (original === 'helper_evidence') {
        // Reserve exact controls globally, recursively, before optional body
        // previews. A coordinating node must not divide its leaves' allowance.
        const limit = projected ?? 1024 * 1024;
        let remaining = Math.min(1024 * 1024, limit), items = 0;
        const active = new Set();
        const body = new Set(['output', 'stdout', 'stderr', 'text', 'content', 'body', 'stack']);
        const controls = new Set(['status', 'results', 'reason', 'value', 'evidence',
          'receipt', 'recovery', 'continuation', 'artifact_id', 'session_id',
          'session_capabilities', 'incarnation', 'terminal', 'observations']);
        const exact = (item, depth = 0) => {
          if (++items > 16384 || depth >= 64 || remaining < 32) return {details_omitted:true};
          if (item === null || typeof item !== 'object') {
            let size = 32;
            if (typeof item === 'string') {
              try { size = jsonStringBytes(item, true, remaining); }
              catch (error) {
                if (error === budgetExceeded) return {details_omitted:true};
                throw error;
              }
            }
            if (size > remaining) return {details_omitted:true};
            remaining -= size;
            return typeof item === 'bigint' ? {$bigint:item.toString()} : item;
          }
          if (isProxy(item) || active.has(item)) return {details_omitted:true};
          active.add(item);
          try {
            const result = Object.create(null);
            const names = keys(item).filter(key => key !== 'length' && !body.has(key));
            names.sort((a,b) => Number(!controls.has(a)) - Number(!controls.has(b)));
            for (const key of names) {
              if (key.length > 512 || remaining < key.length * 6 + 32) { result.details_omitted = true; continue; }
              remaining -= key.length * 6 + 8;
              const field = descriptor(item, key);
              result[key] = field && 'value' in field ? exact(field.value, depth + 1) : '[accessor omitted]';
            }
            if (keys(item).some(key => body.has(key))) result.body_omitted = true;
            return result;
          } finally { active.delete(item); }
        };
        const names = value !== null && typeof value === 'object' ? keys(value) : [];
        const entries = names.filter(name => name !== 'length').slice(0, 256).map(name => {
          const field = descriptor(value, name);
          return {key: name.length > 512 ? '[node identity omitted]' : name,
            value: field && 'value' in field ? exact(field.value) : '[accessor omitted]'};
        });
        const preview = {bounded_helper_evidence: true, entries,
          omitted_entries: Math.max(0, names.filter(name => name !== 'length').length - entries.length)};
        const charge = canonicalReplacer(limit);
        try {
          return stringify(preview, function(key, item) {
            return charge.call(this, key, displayReplacer(key, item));
          });
        } catch (error) {
          if (error === budgetExceeded) return null;
          throw error;
        }
      }
      if (original === 'parse') {
        return parseExact(value);
      }
      const previous = canonicalSerialization;
      if (original === 'canonical') canonicalSerialization = true;
      try {
        if (arguments.length === 3 && original === 'canonical') {
          try {
            return withCloneWork(projected, () => stringify(value, canonicalReplacer(projected)));
          } catch (error) {
            if (error === budgetExceeded) return null;
            throw error;
          }
        }
        return stringify(value, (_key, item) => {
          if (typeof item !== 'bigint') return item;
          if (item < -9223372036854775808n || item > 18446744073709551615n)
            throw new RangeError('BigInt exceeds the exact JSON integer transport range');
          return rawJSON(item.toString());
        });
      } finally { canonicalSerialization = previous; }
    }
    if (arguments.length === 4) {
      set(value, {original, projected, sourceFragments});
      // Selected native source rows should not need the entire envelope just
      // to avoid JSON-escaping their text. Keep identity and mutation guards;
      // arbitrary JSON and unregistered clones remain untouched.
      if (sourceFragments && Array.isArray(value.results) && Array.isArray(projected.results)) {
        const rows = (values, originals, displays) => {
          set(values, {original: originals, projected: displays, fragment: 'rows', root: value, rootOriginal: original});
          values.forEach((row, i) => {
            if (row === null || typeof row !== 'object' || !displays[i]) return;
            set(row, {original: originals[i], projected: displays[i], fragment: 'row', root: value, rootOriginal: original});
            if (row.selector?.kind === 'search' && Array.isArray(row.value?.hydrated_ranges)) {
              rows(row.value.hydrated_ranges, originals[i].value.hydrated_ranges, displays[i].value.hydrated_ranges);
            }
          });
        };
        rows(value.results, original.results, projected.results);
      }
      return;
    }
    // Display uses its own budget while retaining its projection/framing
    // semantics. Charge within the same native traversal: never replay getters
    // or toJSON merely to estimate the eventual representation's size.
    const wantAttribution = arguments.length === 3 && original === 'display_attributed';
    const displayLimit = arguments.length === 3 && (original === 'display' || wantAttribution)
      ? projected : undefined;
    const render = (item, replace = displayReplacer) => {
      if (displayLimit === undefined) return stringify(item, replace);
      const charge = canonicalReplacer(displayLimit);
      return withCloneWork(displayLimit, () => stringify(item, function(key, value) {
        return charge.call(this, key, replace(key, value));
      }));
    };
    try {
    const stableRealm = wantAttribution && attributionRealmIntact();
    // A small unchanged command has no source body to frame or share.
    const direct = value !== null && typeof value === 'object' ? get(value) : undefined;
    if (direct && !direct.root && typeof direct.projected?.output === 'string' &&
        !escapes(direct.projected.output) && inert(value, new Set()) && same(value, direct.original)) {
      return render(direct.projected);
    }
    const texts = [];
    // Both caches die with this serialization. No cross-call provenance,
    // freshness, or mutation decisions are cached.
    let fragmentCache, framedBodies;
    const equalBodies = new Map();
    let internedChars = 0;
    const append = (raw, owner, trustedFrame) => {
      if (raw.texts.every(body => body.text.length < 512)) {
        for (const body of raw.texts) {
          if (body.header) body.header.body = texts.length + 1;
          if (trustedFrame && trustedBodies.size < 256) trustedBodies.add(texts.length);
          texts.push(body);
        }
        return;
      }
      framedBodies ??= new Map();
      let previous = framedBodies.get(owner);
      if (!previous) framedBodies.set(owner, previous = []);
      raw.texts.forEach((body, index) => {
        if (body.header) body.header.body = texts.length + 1;
        const first = previous[index] ?? (roots ? equalBodies.get(body.text) : undefined);
        // Exact string-key equality shares rendering, never source identity.
        // Content interning is restricted to inert packets and bounded below;
        // all source labels and the existing mutation opt-outs remain intact.
        if (trustedFrame && trustedBodies.size < 256) trustedBodies.add(texts.length);
        if (first !== undefined && body.text.length >= 512 && texts[first].text === body.text) {
          texts.push({...body, same_as_body: first + 1});
        } else {
          previous[index] = texts.length;
          if (roots && body.text.length >= 512 && equalBodies.size < 1024 &&
              internedChars + body.text.length <= 4 * 1024 * 1024 &&
              !equalBodies.has(body.text)) {
            equalBodies.set(body.text, texts.length);
            internedChars += body.text.length;
          }
          texts.push(body);
        }
      });
    };
    const roots = inert(value, new Set()) ? new Map() : undefined;
    // No attribution is shared across renders, even when a getter, proxy or
    // other serializer invokes a different display before this one finishes.
    const attribute = wantAttribution && stableRealm && roots !== undefined;
    const trustedBodies = attribute ? new Set() : undefined;
    // No getters, proxies or user serializers can run in an inert batch.
    // Repeated registered objects therefore share framing within this call only.
    const frames = roots ? new Map() : undefined;
    const unchangedRoot = entry => {
      if (!entry.root) return true;
      if (!roots) return same(entry.root, entry.rootOriginal);
      if (!roots.has(entry.root)) roots.set(entry.root, same(entry.root, entry.rootOriginal));
      return roots.get(entry.root);
    };
    const rendered = render(value, (_key, item) => {
      if (typeof item === 'bigint') return displayReplacer(_key, item);
      if (isNativeError(item)) return errorProjection(item);
      const command = commandDisplay(item);
      if (command) return command;
      if (hasReviewDisplays && roots && reviewField(item) === 'changed' && attributionRealmIntact()) {
        const compact = reviewDisplay(item);
        if (compact) return compact;
      }
      const entry = item !== null && typeof item === 'object' ? get(item) : undefined;
      if (!entry) {
        // read_files repeats its receipt's hash beside that receipt for scripts.
        // Print it once, in the receipt. Only inert batches: no getter can run.
        const hash = roots && item !== null && typeof item === 'object'
          ? descriptor(item, 'source_sha256')?.value : undefined;
        if (typeof hash !== 'string') return item;
        const initial = descriptor(item, 'initial')?.value;
        if (initial === null || typeof initial !== 'object' ||
            descriptor(initial, 'source_sha256')?.value !== hash ||
            get(initial)?.projected?.source_sha256 !== hash) return item;
        const {source_sha256, ...shown} = item;
        return shown;
      }
      // With custom callbacks in this traversal, even a later sibling can
      // expose cached recipes to replaced prototype methods.
      if (!roots) attributionQuarantined = true;
      const trustedFrame = attribute && (entry.extractionSource === true || entry.trustedFrame === true);
      if (frames?.has(item)) {
        const {raw, display} = frames.get(item);
        if (raw === undefined) return display;
        append(raw, entry.original, trustedFrame);
        return raw.envelope;
      }
      if (!same(item, entry.original)) {
        // Helpers annotate wrappers. For caller-added command metadata, keep
        // the command projection only if every original field is unchanged.
        // Accessors, proxies, custom serialization and evidence edits opt out.
        if (entry.root || typeof entry.original.output !== 'string' ||
            !inert(item, new Set()) || prototype(item) !== prototype(entry.original)) return item;
        const extras = keys(item).filter(name => !descriptor(entry.original, name));
        // Never overwrite caller additions with synthesized display fields.
        if (extras.some(name => descriptor(entry.projected, name) || name === 'output_lines')) return item;
        if (!extras.length || !keys(entry.original).every(name => {
          const field = descriptor(item, name), source = descriptor(entry.original, name);
          return field && 'value' in field && field.enumerable === source.enumerable && same(field.value, source.value);
        })) return item;
        const annotated = {...entry.projected};
        for (const name of extras) {
          const field = descriptor(item, name);
          if (field.enumerable) Object.defineProperty(annotated, name, field);
        }
        const raw = rawText(annotated);
        if (!raw) return annotated;
        append(raw, entry.original);
        return raw.envelope;
      }
      if (!unchangedRoot(entry)) return item;
      const frameOriginal = entry.frameOriginal || entry.original;
      const display = entry.fragment ? standaloneFragment(entry.projected, entry.rootOriginal,
        fragmentCache ??= new Map()) : entry.sourceFragments
          ? sourceDisplay(entry.projected, frameOriginal) : entry.projected;
      const raw = rawText(display, entry.fragment, entry.rootOriginal || frameOriginal, frameOriginal);
      frames?.set(item, {raw, display});
      if (raw === undefined) return display;
      append(raw, entry.original, trustedFrame);
      return raw.envelope;
    });
    let search;
    if (attribute && !attributionQuarantined && typeof rendered === 'string')
      search = wholeNativeSearch(direct, value, rendered);
    const finish = (text, source_frames) => {
      if ((!source_frames.length && !search) || !attributionRealmIntact()) return text;
      // This private return value is consumed only by the native display
      // callback. User output can be a string, never this tuple.
      return [text, stringify({source_frames, search_records: search ? [search] : []})];
    };
    if (!texts.length) return search ? finish(rendered, []) : rendered;
    let used = utf8Size(rendered) + 1;
    const outputFrames = [], sourceFrames = [];
    for (const [index, body] of texts.entries()) {
      const label = render({body: index + 1, ...body.source, same_as_body: body.same_as_body});
      const raw = body.same_as_body === undefined ? body.text : '';
      const framingBytes = 10 + utf8Size(label) + (index ? 1 : 0);
      // A raw body already exists. Check its lower bound before scanning it,
      // and the complete frame before allocating any concatenated copy.
      if (displayLimit !== undefined && used + framingBytes + raw.length > displayLimit)
        throw budgetExceeded;
      const labelStart = used + (index ? 1 : 0);
      const bodyStart = used + framingBytes;
      used = bodyStart + utf8Size(raw);
      if (displayLimit !== undefined && used > displayLimit) throw budgetExceeded;
      if (!attributionQuarantined && trustedBodies?.has(index))
        sourceFrames.push({label_start: labelStart, body_start: bodyStart, body_end: used});
      outputFrames.push('[source ' + label + ']\n' + raw);
    }
    return finish(rendered + '\n' + outputFrames.join('\n'), sourceFrames);
    } catch (error) {
      if (displayLimit !== undefined && error === budgetExceeded) return null;
      throw error;
    }
  };
})"#;

fn project_tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let serialized = args.get(0).to_rust_string_lossy(scope);
    let raw = match serde_json::from_str::<Value>(&serialized) {
        Ok(raw) => raw,
        Err(error) if error.is_syntax() => {
            // This private callback receives JSON already serialized by the
            // host or by the projector itself. Its original value is usable
            // even when the optional serde projection cannot reparse it
            // (for example, a structured selection plus its result envelope
            // exceeds serde's nesting limit). Undefined selects raw display.
            return;
        }
        Err(error) => {
            super::value::throw_type_error(scope, &format!("invalid projection source: {error}"));
            return;
        }
    };
    let namespace = (!args.get(1).is_null_or_undefined())
        .then(|| args.get(1).to_rust_string_lossy(scope));
    let name = args.get(2).to_rust_string_lossy(scope);
    let tool = codex_protocol::ToolName::new(namespace, name);
    if let Some(mut projected) = codex_code_mode_protocol::printed_tool_result(&tool, &raw) {
        if args.get(3).is_true() && tool.namespace.is_none() && tool.name == "exec_command"
            && let Some(printed) = projected.as_object_mut()
        {
            compact_retained_stdout(&raw, printed);
        }
        match json_to_v8(scope, &projected) {
            Some(projected) => retval.set(projected),
            None => super::value::throw_type_error(scope, "failed to materialize output projection"),
        }
    }
}

/// Compact only the whole presentation of an exact retained command result.
fn compact_retained_stdout(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    let (Some(stdout), Some(stderr), Some(display)) =
        (raw["stdout"].as_str(), raw["stderr"].as_str(), raw["output"].as_str())
    else {
        return;
    };
    let bytes = stdout.len().saturating_add(stderr.len());
    if !(512..=128 * 1024).contains(&bytes)
        || raw["exit_code"] != 0
        || raw["execution_state"] != "exited"
        || !raw["session_id"].is_null()
        || !raw["error"].is_null()
        || !raw["tool_failure"].is_null()
        || !raw["output_decoding_notice"].is_null()
        || !raw["raw_output_artifact_error"].is_null()
        || !raw["recovery"].is_null()
        || !raw.pointer("/session_capabilities/shutdown").is_none_or(Value::is_null)
        || raw["process_exited"] != true
        || raw["output_drained"] != true
        || raw["output_complete"] != true
        || raw["output_reduced"] != false
        || raw["streams_complete"] != true
        || raw["stream_chunks_complete"] != true
        || raw["retained_artifact_complete"] != true
        || raw["raw_output_artifact_retention_limit_hit"] != false
        || printed.get("output").and_then(Value::as_str) != Some(display)
        || printed.contains_key("stdout_line_runs")
    {
        return;
    }
    // Bind the compact presentation to the producer's exact complete capture.
    let Some(artifact_id) = raw["raw_output_artifact_id"].as_str().filter(|id| !id.is_empty())
    else {
        return;
    };
    let bytes = bytes as u64;
    let reference = &raw["output_reference"];
    if raw["raw_output_artifact_bytes"] != bytes
        || reference["artifact_id"] != artifact_id
        || reference["capture_complete"] != true
        || reference["retained_bytes"] != bytes
        || reference["missing_bytes"] != 0
        || reference["retrieval_availability"] != "available"
        || reference.pointer("/recovery/arguments/artifact_id").and_then(Value::as_str)
            != Some(artifact_id)
    {
        return;
    }
    if !stderr.is_empty() || display != stdout {
        // Exact merged displays and Windows LF views use a separate codec.
        // Never pass normalized bytes to the exact-stdout layouts below.
        let warnings = !stderr.is_empty();
        if display.len() > 128 * 1024 || display.contains(['\0', '\x1b'])
            || printed.contains_key("retained_output")
            || printed.contains_key("raw_output_artifact_id")
            || printed.contains_key("output_in_order_with_git_warnings")
            || printed.contains_key("output_in_order_with_numbered_lines")
            || (warnings && !stderr.contains("warning: in the working copy of '"))
            || (!warnings && stdout.replace("\r\n", "\n") != display)
        {
            return;
        }
        if let Some(candidate) = compact_display_runs(display, warnings) {
            // This layout factors every repeated label in a run. The surrounding
            // literal spans are not redundant; require the complete replacement
            // (including its artifact route) to shrink as well.
            let plain = serde_json::json!({"output": display}).to_string();
            select_command_layout(
                printed, display, artifact_id, &plain, plain.len() - 1, std::iter::once(candidate),
            );
        }
        return;
    }
    let mut runs: Vec<(usize, &str)> = Vec::new();
    for line in stdout.split_inclusive('\n') {
        if let Some((count, previous)) = runs.last_mut()
            && *previous == line
        {
            *count += 1;
        } else {
            runs.push((1, line));
        }
    }
    let runs = serde_json::json!({"stdout_line_runs": runs});
    // Every layout but line runs starts from the same regular-line split, so
    // it is made once. Layouts are built in the same preference order, each
    // only when its turn comes, so a rejected one is dropped before the next.
    let regular = stdout_regular_lines(stdout);
    let regular = regular.as_ref().map(|(ending, lines)| (*ending, lines.as_slice()));
    let candidates = std::iter::once_with(|| Some(runs))
        .chain(std::iter::once_with(|| {
            regular.and_then(|(ending, lines)| compact_stdout_line_paths(ending, lines))
        }))
        .chain(std::iter::once_with(|| {
            regular.and_then(|(ending, lines)| compact_stdout_search_hits(ending, lines))
        }))
        .chain(
            [GitStdoutLayout::ShortStatus, GitStdoutLayout::NameStatus, GitStdoutLayout::Numstat]
                .into_iter()
                .map(|layout| {
                    regular.and_then(|(ending, lines)| compact_stdout_git_rows(ending, lines, layout))
                }),
        );
    // Exact stdout layouts still require a quarter of the whole encoding saved.
    let plain = serde_json::json!({"output": stdout}).to_string();
    select_command_layout(
        printed, stdout, artifact_id, &plain, plain.len() * 3 / 4, candidates.flatten(),
    );
}

// Preserve literal nonmatches and exact separators. These layouts describe the
// displayed text only: line numbers and offsets are not retained-log selectors.
fn compact_display_runs(display: &str, warnings: bool) -> Option<Value> {
    const PREFIX: &str = "warning: in the working copy of '";
    const ENDINGS: [&str; 2] = [
        "', LF will be replaced by CRLF the next time Git touches it\n",
        "', CRLF will be replaced by LF the next time Git touches it\n",
    ];

    // Key by exact warning direction or by exact path including the separator.
    fn split(line: &str, warnings: bool) -> Option<(&str, &str)> {
        if warnings {
            let body = line.strip_prefix(PREFIX)?;
            let suffix = ENDINGS.into_iter().find(|suffix| body.ends_with(suffix))?;
            let path = body.strip_suffix(suffix)?;
            return (!path.is_empty() && !path.contains('\r')).then_some((suffix, path));
        }
        let drive = line.as_bytes().first()?.is_ascii_alphabetic()
            && line.as_bytes().get(1) == Some(&b':');
        let offset = if drive { 2 } else { 0 };
        let separator = offset + line.get(offset..)?.find(':')?;
        let (prefix, body) = line.split_at(separator + 1);
        let (digits, _) = body.split_once(':')?;
        (prefix.contains(['/', '\\']) && !prefix.contains(['\t', '\r', '\n'])
            && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then_some((prefix, body))
    }
    let mut lines = display.split_inclusive('\n').peekable();
    let mut chunks = Vec::new();
    let mut plain = String::new();
    while let Some(first) = lines.next() {
        let Some((key, value)) = split(first, warnings) else {
            plain.push_str(first);
            continue;
        };
        let mut values = vec![value];
        while let Some((next, value)) = lines.peek().and_then(|line| split(line, warnings)) {
            if next != key {
                break;
            }
            values.push(value);
            lines.next();
        }
        if values.len() == 1 {
            plain.push_str(first);
            continue;
        }
        if !plain.is_empty() {
            chunks.push(Value::String(std::mem::take(&mut plain)));
        }
        chunks.push(if warnings {
            serde_json::json!({"before_path": PREFIX, "paths": values, "after_each_path": key})
        } else {
            serde_json::json!({"prefix_each_line": key, "numbered_lines": values})
        });
    }
    if chunks.is_empty() {
        return None;
    }
    if !plain.is_empty() {
        chunks.push(Value::String(plain));
    }
    Some(if warnings {
        serde_json::json!({"output_in_order_with_git_warnings": chunks})
    } else {
        serde_json::json!({"output_in_order_with_numbered_lines": chunks})
    })
}

fn select_command_layout(
    printed: &mut serde_json::Map<String, Value>,
    display: &str,
    artifact_id: &str,
    plain: &str,
    max_encoded_bytes: usize,
    candidates: impl Iterator<Item = Value>,
) {
    let mut plain_tokens = None;
    let mut best = None;
    for mut candidate in candidates {
        candidate["raw_output_artifact_id"] = Value::from(artifact_id);
        let serialized = candidate.to_string();
        let bytes = serialized.len();
        if bytes > max_encoded_bytes {
            continue;
        }
        use codex_utils_output_truncation::model_token_count;
        let tokens = model_token_count(&serialized);
        let plain_tokens = *plain_tokens.get_or_insert_with(|| model_token_count(plain));
        if tokens.saturating_add(8) <= plain_tokens
            && best.as_ref().is_none_or(|(previous, _)| (tokens, bytes) < *previous)
        {
            best = Some(((tokens, bytes), candidate));
        }
    }
    if let Some((_, Value::Object(replacement))) = best {
        printed.shift_remove("output");
        if printed.get("retained_output").and_then(Value::as_str) == Some(display) {
            printed.shift_remove("retained_output");
        }
        printed.extend(replacement);
    }
}

fn stdout_regular_lines(stdout: &str) -> Option<(&'static str, Vec<&str>)> {
    let ending = if stdout.contains("\r\n") { "\r\n" } else { "\n" };
    let body = stdout.strip_suffix(ending)?;
    let lines: Vec<_> = body.split(ending).take(2049).collect();
    if !(8..=2048).contains(&lines.len()) || lines.iter().any(|line| {
        line.is_empty() || line.contains(['\r', '\n', '\u{0}', '\u{1b}'])
    }) {
        return None;
    }
    Some((ending, lines))
}

// The string is kept verbatim in native data. This merely factors a common
// directory prefix out of a complete, newline-delimited path listing.
fn compact_stdout_line_paths(ending: &'static str, lines: &[&str]) -> Option<Value> {
    fn parts(line: &str) -> Option<(&str, &str)> {
        let at = line.rfind(['/', '\\'])?;
        let (dir, name) = line.split_at(at + 1);
        if name.is_empty() || !name.contains('.') || name.contains([':', '\t']) {
            return None;
        }
        // Avoid classifying diagnostic prose or grep hits as file names.
        let path = if line.as_bytes().get(1) == Some(&b':') { &line[2..] } else { line };
        (!path.contains([':', '\t'])).then_some((dir, name))
    }
    let mut parents = Vec::new();
    let mut dictionary = std::collections::HashMap::new();
    let mut entries = Vec::with_capacity(lines.len());
    for &line in lines {
        let (parent, name) = parts(line)?;
        let index = *dictionary.entry(parent).or_insert_with(|| {
            let index = parents.len();
            parents.push(parent);
            index
        });
        entries.push((index, name));
    }
    Some(serde_json::json!({"stdout_path_lines":{
        "line_ending": ending, "ends_with_line_ending": true,
        "directory_prefixes": parents, "directory_index_and_basename": entries,
    }}))
}

// Match only complete path:decimal:text rows. Keep every delimiter, the
// exact decimal spelling, line order and text after the second colon.
fn compact_stdout_search_hits(ending: &'static str, lines: &[&str]) -> Option<Value> {
    let mut paths = Vec::new();
    let mut dictionary = std::collections::HashMap::new();
    let mut rows = Vec::with_capacity(lines.len());
    for &line in lines {
        // A leading Windows drive colon cannot delimit a line number.
        let offset = if line.as_bytes().get(1) == Some(&b':') { 2 } else { 0 };
        let separator = offset + line[offset..].find(':')?;
        let path = &line[..separator];
        let (number, text) = line[separator + 1..].split_once(':')?;
        if !path.contains(['/', '\\']) || path.contains('\t')
            || number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let index = *dictionary.entry(path).or_insert_with(|| {
            let index = paths.len();
            paths.push(path);
            index
        });
        rows.push((index, number, text));
    }
    Some(serde_json::json!({"stdout_numbered_hits":{
        "line_ending": ending, "ends_with_line_ending": true,
        "paths": paths, "path_index_line_number_and_text": rows,
    }}))
}

// These are display codecs for complete Git row shapes, not claims about
// which executable ran. Ambiguous/multiline paths and partial output keep
// their ordinary presentation.
enum GitStdoutLayout {
    ShortStatus,
    NameStatus,
    Numstat,
}

impl GitStdoutLayout {
    fn columns<'a>(&self, line: &'a str) -> Option<(&'a str, &'a str)> {
        let status = |byte| b" MADRCUT?!XB".contains(&byte);
        let decimal = |s: &str| !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit());
        let path_start = match self {
            Self::ShortStatus => {
                let [a, b, b' ', ..] = line.as_bytes() else { return None; };
                if !status(*a) || !status(*b) || (*a == b' ' && *b == b' ') { return None; }
                3
            }
            Self::NameStatus => {
                let (tag, _) = line.split_once('\t')?;
                let (first, suffix) = tag.as_bytes().split_first()?;
                if !b"MADRCUTXB".contains(first)
                    || (!suffix.is_empty() && (!b"RCM".contains(first) || !suffix.iter().all(u8::is_ascii_digit)))
                {
                    return None;
                }
                tag.len() + 1
            }
            Self::Numstat => {
                let (added, rest) = line.split_once('\t')?;
                let (removed, _) = rest.split_once('\t')?;
                if !(decimal(added) && decimal(removed) || added == "-" && removed == "-") {
                    return None;
                }
                added.len() + removed.len() + 2
            }
        };
        let (prefix, path) = line.split_at(path_start);
        (!path.is_empty() && !path.contains('\t') && !path.contains(" -> ")).then_some((prefix, path))
    }

    fn label(&self) -> &'static str {
        match self {
            Self::ShortStatus => "short_status",
            Self::NameStatus => "name_status",
            Self::Numstat => "numstat",
        }
    }
}

fn compact_stdout_git_rows(
    ending: &'static str,
    lines: &[&str],
    layout: GitStdoutLayout,
) -> Option<Value> {
    fn intern<'a>(
        key: &'a str,
        lookup: &mut std::collections::HashMap<&'a str, usize>,
        values: &mut Vec<&'a str>,
    ) -> usize {
        *lookup.entry(key).or_insert_with(|| {
            let index = values.len();
            values.push(key);
            index
        })
    }
    let (mut prefix_indices, mut dir_indices) = (std::collections::HashMap::new(), std::collections::HashMap::new());
    let (mut prefixes, mut directories) = (Vec::new(), Vec::new());
    let mut rows = Vec::with_capacity(lines.len());
    for &line in lines {
        let (prefix, path) = layout.columns(line)?;
        let name_start = path.rfind(['/', '\\']).map_or(0, |offset| offset + 1);
        let (directory, basename) = path.split_at(name_start);
        if basename.is_empty() { return None; }
        let prefix_index = intern(prefix, &mut prefix_indices, &mut prefixes);
        let directory_index = intern(directory, &mut dir_indices, &mut directories);
        rows.push((prefix_index, directory_index, basename));
    }
    Some(serde_json::json!({"stdout_git_rows":{
        "layout": layout.label(), "line_ending": ending, "ends_with_line_ending": true,
        "row_prefixes": prefixes, "directory_prefixes": directories,
        "prefix_index_directory_index_and_basename": rows,
    }}))
}

pub(super) fn extract_result_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector));
    let Some(function) = function else {
        super::value::throw_type_error(scope, "result extractor unavailable");
        return;
    };
    let Some(mode) = v8::String::new(scope, "extract_result") else {
        super::value::throw_type_error(scope, "failed to allocate result extraction mode");
        return;
    };
    let receiver = v8::undefined(scope).into();
    if let Some(value) = function.call(scope, receiver, &[args.get(0), mode.into(), args.get(1)]) {
        retval.set(value);
    }
}

fn is_proxy_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    retval.set_bool(args.get(0).is_proxy());
}

fn is_native_error_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue,
) {
    retval.set_bool(args.get(0).is_native_error());
}

fn boxed_value_kind_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = args.get(0);
    let kind = if value.is_number_object() {
        1
    } else if value.is_string_object() {
        2
    } else if value.is_boolean_object() {
        3
    } else {
        0
    };
    retval.set_int32(kind);
}

// Every one-use isolate compiles the projector. Later isolates take the first
// one's compilation from the bootstrap scripts' process-wide code cache.
static PROJECTOR_SCRIPT: super::globals::BootstrapScript =
    super::globals::BootstrapScript::new(PROJECTOR, "output projector");

pub(super) fn prepare(
    scope: &mut v8::PinScope<'_, '_>,
) -> Result<v8::Global<v8::Function>, String> {
    let factory = PROJECTOR_SCRIPT
        .prepare(scope)?
        .run(scope)
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok())
        .ok_or_else(|| "failed to install output projector".to_string())?;
    let is_proxy = v8::Function::new(scope, is_proxy_callback)
        .ok_or_else(|| "failed to install proxy guard".to_string())?;
    let boxed_kind = v8::Function::new(scope, boxed_value_kind_callback)
        .ok_or_else(|| "failed to install JSON wrapper brand checks".to_string())?;
    let project_tool = v8::Function::new(scope, project_tool_callback)
        .ok_or_else(|| "failed to install lazy output projection".to_string())?;
    let is_native_error = v8::Function::new(scope, is_native_error_callback)
        .ok_or_else(|| "failed to install error brand check".to_string())?;
    let receiver = v8::undefined(scope).into();
    let function = factory
        .call(
            scope,
            receiver,
            &[
                is_proxy.into(),
                boxed_kind.into(),
                project_tool.into(),
                is_native_error.into(),
            ],
        )
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok())
        .ok_or_else(|| "failed to initialize output projector".to_string())?;
    Ok(v8::Global::new(scope, function))
}

// A successful file envelope may be used only for its current source hash.
// Keep the original serialization as the immutable baseline, but parse its
// selected rows only when the script actually observes the results property.
fn defer_file_results(raw: &Value, tool: &codex_protocol::ToolName) -> bool {
    tool.namespace.is_none()
        && tool.name == "read_file"
        && raw["complete"] == true
        && raw["results"].as_array().is_some_and(|rows| {
            rows.iter()
                .filter_map(|row| row.get("text").and_then(Value::as_str))
                .map(str::len)
                .sum::<usize>() >= 4 * 1024
        })
}

fn file_results_callback(
    scope: &mut v8::PinScope<'_, '_>,
    key: v8::Local<'_, v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let materialized = (|| {
        let original = json_codec(scope, args.data(), "parse")?;
        let original = v8::Local::<v8::Object>::try_from(original).ok()?;
        let results = original.get(scope, key.into())?;
        let function = scope.get_slot::<RuntimeState>()
            .map(|state| v8::Local::new(scope, &state.output_projector))?;
        let operation = v8::String::new(scope, "native_file_results")?;
        let receiver = v8::undefined(scope).into();
        function.call(scope, receiver, &[args.holder().into(), operation.into(), results])?;
        Some(results)
    })();
    match materialized {
        Some(results) => retval.set(results),
        None => super::value::throw_type_error(scope, "failed to materialize native file selection"),
    }
}

pub(super) fn tool_result_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    raw: &Value,
    tool: &codex_protocol::ToolName,
    runtime_tool_call_id: &str,
) -> Result<v8::Local<'s, v8::Value>, String> {
    let serialized = serde_json::to_string(raw).map_err(|error| error.to_string())?;
    let json = v8::String::new(scope, &serialized)
        .ok_or_else(|| "failed to allocate tool response".to_string())?;
    let lazy_file_results = defer_file_results(raw, tool);
    let header;
    let wire = if lazy_file_results {
        // Preserve key order: replace the results value in place, not the
        // property. Serialize borrowed fields instead of cloning source text.
        let fields = raw.as_object().ok_or("expected file result object")?;
        let mut map = serde_json::Serializer::new(Vec::new());
        let mut output = serde::Serializer::serialize_map(&mut map, Some(fields.len()))
            .map_err(|error| error.to_string())?;
        for (key, value) in fields {
            serde::ser::SerializeMap::serialize_entry(
                &mut output, key, if key == "results" { &Value::Null } else { value },
            ).map_err(|error| error.to_string())?;
        }
        serde::ser::SerializeMap::end(output).map_err(|error| error.to_string())?;
        header = v8::String::new_from_utf8(scope, &map.into_inner(), v8::NewStringType::Normal)
            .ok_or_else(|| "failed to allocate native file result metadata".to_string())?;
        header
    } else {
        json
    };
    let value = json_codec(scope, wire.into(), "parse")
        .ok_or_else(|| "failed to parse tool response".to_string())?;
    if lazy_file_results {
        let object = v8::Local::<v8::Object>::try_from(value)
            .map_err(|_| "native file result metadata is not an object".to_string())?;
        let key = v8::String::new(scope, "results")
            .ok_or_else(|| "failed to allocate native file result key".to_string())?;
        if object.set_lazy_data_property_with_data(
            scope, key.into(), file_results_callback, json.into(), v8::PropertyAttribute::NONE,
            v8::SideEffectType::HasSideEffect, v8::SideEffectType::HasSideEffect,
        ) != Some(true) {
            return Err("failed to defer native file selection".into());
        }
    }
    if !raw.is_object() && !raw.is_array() {
        return Ok(value);
    }
    // All structured native results retain extraction identity; only the
    // existing eligible envelopes acquire lazy display recipes.
    let presentation = raw.is_object()
        && (tool.namespace.is_some() || tool.name.starts_with("mcp__")
            || matches!(tool.name.as_str(), "update_plan" | "apply_patch" | "read_file"
                | "read_tool_output" | "exec_command" | "write_stdin" | "inspect_files" | "list_files"
                | "get_agent_task" | "submit_agent_receipt" | "mcp_resources" | "list_mcp_resources"
| "read_mcp_resource"));
    let native = json_to_v8(scope, &serde_json::json!({
        "presentation": presentation,
        "callId": runtime_tool_call_id,
        "lazyFileResults": lazy_file_results,
    })).ok_or_else(|| "failed to allocate native result identity".to_string())?;
    let namespace: v8::Local<v8::Value> = match tool.namespace.as_deref() {
        Some(namespace) => v8::String::new(scope, namespace)
            .ok_or_else(|| "failed to allocate projection namespace".to_string())?.into(),
        None => v8::null(scope).into(),
    };
    let name = v8::String::new(scope, &tool.name)
        .ok_or_else(|| "failed to allocate projection tool name".to_string())?;
    let fragments = v8::Boolean::new(scope, tool.namespace.is_none()
        && matches!(tool.name.as_str(), "read_file" | "read_tool_output"));
    let function = scope.get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| "output projector unavailable".to_string())?;
    let receiver = v8::undefined(scope).into();
    function.call(scope, receiver, &[value, json.into(), namespace, name.into(), fragments.into(), native])
        .ok_or_else(|| "failed to register lazy output projection".to_string())?;
    Ok(value)
}

// Invoked only by the private, owned search helper after it constructs a
// search result. Never attach native extraction provenance.
pub(super) fn register_search_projection_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let value = args.get(0);
    let Ok(Some(raw)) = super::value::v8_value_to_json(scope, value) else { return };
    let Some(original) = json_to_v8(scope, &raw) else { return };
    let Some(operation) = v8::String::new(scope, "search_display") else { return };
    let context = match args.get(1).uint32_value(scope) {
        Some(context) => v8::Integer::new_from_unsigned(scope, context).into(),
        None => v8::null(scope).into(),
    };
    let Some(function) = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
    else {
        return;
    };
    let receiver = v8::undefined(scope).into();
    let _ = function.call(scope, receiver, &[value, operation.into(), original, context]);
}

pub(super) fn register(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    raw: &Value,
    projected: &Value,
    source_fragments: bool,
) -> Result<(), String> {
    let original = json_to_v8(scope, raw)
        .ok_or_else(|| "failed to serialize projection source".to_string())?;
    let projected = json_to_v8(scope, projected)
        .ok_or_else(|| "failed to serialize output projection".to_string())?;
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
        .ok_or_else(|| "output projector unavailable".to_string())?;
    let receiver = v8::undefined(scope).into();
    let source_fragments = v8::Boolean::new(scope, source_fragments).into();
    function
        .call(
            scope,
            receiver,
            &[value, original, projected, source_fragments],
        )
        .ok_or_else(|| "failed to register output projection".to_string())?;
    Ok(())
}

pub(super) fn stringify<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::String>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    function
        .call(scope, receiver, &[value])
        .and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
}

pub(super) fn stringify_with_limit<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<v8::Local<'s, v8::String>>, String> {
    let value = bounded_json_codec_mode(scope, value, max_bytes, "display");
    if value.is_some_and(|value| value.is_null()) {
        return Err(format!("payload exceeds its limit of {max_bytes} bytes"));
    }
    Ok(value.and_then(|value| v8::Local::<v8::String>::try_from(value).ok()))
}

pub(super) fn stringify_attributed_with_limit<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<(v8::Local<'s, v8::String>, OutputAttribution)>, String> {
    let Some(rendered) = bounded_json_codec_mode(scope, value, max_bytes, "display_attributed") else {
        return Ok(None);
    };
    if rendered.is_null() {
        return Err(format!("payload exceeds its limit of {max_bytes} bytes"));
    }
    if let Ok(text) = v8::Local::<v8::String>::try_from(rendered) {
        return Ok(Some((text, OutputAttribution::default())));
    }
    Ok((|| {
        let packet = v8::Local::<v8::Array>::try_from(rendered).ok()?;
        let text = v8::Local::<v8::String>::try_from(packet.get_index(scope, 0)?).ok()?;
        let attribution = packet.get_index(scope, 1)
            .and_then(|json| v8::Local::<v8::String>::try_from(json).ok())
            .filter(|json| json.utf8_length(scope) <= 24 * 1024)
            .and_then(|json| serde_json::from_str(&json.to_rust_string_lossy(scope)).ok())
            .unwrap_or_default();
        Some((text, attribution))
    })())
}

pub(super) fn json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    function.call(scope, receiver, &[value, mode.into()])
}

pub(super) fn bounded_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "canonical")
}

pub(super) fn bounded_helper_evidence_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "helper_evidence")
}

pub(super) fn register_native_failure_message(
    scope: &mut v8::PinScope<'_, '_>,
    error: v8::Local<'_, v8::Value>,
    message: v8::Local<'_, v8::String>,
) {
    let Some(function) = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))
    else {
        return;
    };
    let Some(operation) = v8::String::new(scope, "native_failure_message") else {
        return;
    };
    let receiver = v8::undefined(scope).into();
    let _ = function.call(scope, receiver, &[error, operation.into(), message.into()]);
}

pub(super) fn bounded_graph_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "graph_evidence")
}

fn bounded_json_codec_mode<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    let limit = v8::Number::new(scope, max_bytes as f64);
    function.call(scope, receiver, &[value, mode.into(), limit.into()])
}

pub(super) fn capture_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<(Option<Value>, bool)> {
    let packet = json_codec(scope, value, "capture_presentation")?;
    let packet = v8::Local::<v8::Array>::try_from(packet).ok()?;
    let metadata = packet.get_index(scope, 0)?;
    let required = packet.get_index(scope, 1)?.is_true();
    let records = super::value::v8_value_to_json(scope, metadata)
        .ok()
        .flatten()
        .filter(|value| value.as_array().is_some_and(|entries| !entries.is_empty()));
    Some((records, required))
}

pub(super) fn restore_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    metadata: &Value,
) -> Option<()> {
    let metadata = json_to_v8(scope, metadata)?;
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, "restore_presentation")?;
    function.call(scope, receiver, &[value, mode.into(), metadata])?;
    Some(())
}
