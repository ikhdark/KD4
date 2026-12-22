(() => {
  "use strict";

  const isProxy = globalThis.__codex_is_proxy;
  const {getOwnPropertyDescriptor: descriptor, getPrototypeOf: prototype, hasOwn} = Object;
  const {ownKeys} = Reflect;
  const isArray = Array.isArray;
  const objectPrototype = Object.prototype;
  const arrayPrototype = Array.prototype;
  const errorPrototype = Error.prototype;
  const stringify = JSON.stringify;
  const encoder = new TextEncoder();
  const encode = encoder.encode.bind(encoder);
  const split = Function.prototype.call.bind(String.prototype.split);
  const push = Function.prototype.call.bind(Array.prototype.push);
  const maxRows = 256;
  const maxColumns = 64;
  const registerFormat = "string-registers-v1";

  function objectData(value) {
    return value !== null && typeof value === "object" && !isProxy(value);
  }

  function record(value) {
    if (!objectData(value) || isArray(value)) return false;
    const parent = prototype(value);
    return parent === objectPrototype || parent === null;
  }

  function arrayData(value) {
    if (!objectData(value) || !isArray(value)) return false;
    const parent = prototype(value);
    return parent === arrayPrototype || parent === null;
  }

  function field(value, key) {
    const entry = descriptor(value, key);
    return entry?.enumerable && hasOwn(entry, "value") ? entry : undefined;
  }

  function recordKeys(value) {
    if (!record(value)) return null;
    const keys = ownKeys(value);
    for (const key of keys) {
      if (typeof key !== "string" || !field(value, key)) return null;
    }
    return keys;
  }

  function denseArray(value) {
    if (!arrayData(value) || ownKeys(value).length !== value.length + 1) return false;
    for (let i = 0; i < value.length; i++) {
      if (!field(value, i)) return false;
    }
    return true;
  }

  function stringArray(value) {
    if (!denseArray(value)) return false;
    for (let i = 0; i < value.length; i++) {
      if (typeof field(value, i).value !== "string") return false;
    }
    return true;
  }

  // JSON would otherwise silently omit or change some JS values. Inspect data
  // descriptors before stringifying, and keep the original references in cells.
  function chargeProjection(budget, value) {
    if (!budget) return true;
    // Refuse large individual strings without materializing their JSON.
    if (typeof value === "string" && value.length > budget.bytes) return false;
    budget.bytes -= encode(stringify(value)).length;
    return budget.bytes >= 0;
  }

  function jsonData(value, active, depth = 0, budget) {
    if (budget && --budget.visits < 0) return false;
    if (value === null) return chargeProjection(budget, value);
    switch (typeof value) {
      case "string":
      case "boolean":
        return chargeProjection(budget, value);
      case "number":
        return Number.isFinite(value) && !Object.is(value, -0) && chargeProjection(budget, value);
      case "object":
        break;
      default:
        return false;
    }
    active ??= new Set();
    if (depth >= 128 || active.has(value)) return false;
    const array = arrayData(value);
    const keys = array ? null : recordKeys(value);
    if (array ? !denseArray(value) : !keys) return false;
    active.add(value);
    const length = array ? value.length : keys.length;
    if (budget && (length > budget.visits ||
        (budget.bytes -= 2 + Math.max(0, length - 1) + (array ? 0 : length)) < 0)) return false;
    for (let i = 0; i < length; i++) {
      const key = array ? i : keys[i];
      if ((!array && !chargeProjection(budget, key)) ||
          !jsonData(field(value, key).value, active, depth + 1, budget)) return false;
    }
    active.delete(value);
    return true;
  }

  function smaller(candidate, original, utf8) {
    // Even plain data can acquire a serialization hook via a shared prototype.
    if (descriptor(objectPrototype, "toJSON") || descriptor(arrayPrototype, "toJSON")) return original;
    try {
      const a = stringify(candidate);
      const b = stringify(original);
      const size = utf8 ? value => encode(value).length : value => value.length;
      return size(a) < size(b) ? candidate : original;
    } catch {
      return original;
    }
  }

  function failureDecision(failure) {
    // Accept the native descriptor itself or a caught Error with no separate
    // evidence. A resolved tool receipt or an Error carrying late results is
    // not interchangeable with its nested failure.
    let detail = failure;
    if (objectData(failure) && prototype(failure) === errorPrototype) {
      for (const key of ownKeys(failure)) {
        if (key !== "stack" && key !== "message" && key !== "tool_failure") return failure;
      }
      detail = field(failure, "tool_failure")?.value;
    }
    const keys = recordKeys(detail);
    if (!keys) return failure;
    // Unknown fields (including recovery details or dispatch evidence) may be
    // material. Do not compact them away. These flags are supplied by the
    // invocation owner; the compact result neither proves nor authorizes retry.
    for (const key of keys) {
      if (key !== "message" && key !== "code" && key !== "execution_state" && key !== "effects" &&
          key !== "retry_safe" && key !== "field_errors" && key !== "safe_next_actions" &&
          key !== "live_operations" && key !== "dispatch_state" && key !== "details") return failure;
    }
    const code = field(detail, "code")?.value;
    const execution_state = field(detail, "execution_state")?.value;
    const effects = field(detail, "effects")?.value;
    const retry_safe = field(detail, "retry_safe")?.value;
    const diagnostics = field(detail, "field_errors");
    const safe_next_actions = field(detail, "safe_next_actions")?.value;
    const live_operations = field(detail, "live_operations")?.value;
    const message = field(detail, "message");
    const dispatch = field(detail, "dispatch_state");
    const details = field(detail, "details");
    if (execution_state !== ToolExecutionState.NotStarted || effects !== ToolEffectsState.None ||
        typeof code !== "string" || !code || typeof retry_safe !== "boolean" ||
        (message && typeof message.value !== "string") ||
        (dispatch && dispatch.value !== ToolDispatchState.NotAdmitted) ||
        (details && !jsonData(details.value)) ||
        !arrayData(live_operations) || live_operations.length !== 0 || !denseArray(live_operations) ||
        !stringArray(safe_next_actions) ||
        (diagnostics && (!arrayData(diagnostics.value) || !jsonData(diagnostics.value)))) return failure;
    return {code, execution_state, effects, retry_safe,
      ...(dispatch ? {dispatch_state: dispatch.value} : {}),
      ...(diagnostics ? {field_errors: diagnostics.value} : {}),
      ...(details ? {details: details.value} : {}), safe_next_actions, live_operations};
  }

  const sha256 = value => typeof value === "string" && value.length === 64 && /^[0-9a-f]{64}$/.test(value);

  function lineWindow(value) {
    return recordKeys(value)?.length === 3 &&
      typeof field(value, "body")?.value === "string" && sha256(field(value, "sha")?.value) &&
      !!field(value, "scope");
  }

  function projectLines(base, expected, next) {
    // The caller binds complete selections and confirms the exact base the
    // consumer has. Keeping the base locally is not evidence of that custody.
    if (!sha256(expected) || !lineWindow(base) || !lineWindow(next) || base.sha !== expected ||
        base.scope !== next.scope || base.scope === "" || base.scope === null || !jsonData(base.scope) ||
        (base.sha === next.sha && base.body !== next.body)) return next;
    const a = split(base.body, "\n");
    const b = split(next.body, "\n");
    const shared = Math.min(a.length, b.length);
    let first = 0, tail = 0;
    while (first < shared && a[first] === b[first]) first++;
    while (tail < shared - first && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
    const insert = [];
    for (let i = first; i < b.length - tail; i++) push(insert, b[i]);
    return smaller({
      scope: next.scope, base: expected, sha: next.sha, first,
      remove: a.length - first - tail, insert,
    }, next, false);
  }

  // A null result tells the consumer it needs the complete current selection,
  // not that the window is empty. A full projection does not need a base.
  function applyLineProjection(base, expected, packet) {
    if (lineWindow(packet)) return packet;
    const keys = recordKeys(packet);
    if (keys?.length !== 6 || !lineWindow(base) || !sha256(expected) ||
        base.sha !== expected || field(packet, "base")?.value !== expected ||
        !sha256(field(packet, "sha")?.value) || !field(packet, "scope") ||
        packet.scope !== base.scope || base.scope === "" || base.scope === null ||
        !jsonData(base.scope))
      return null;
    const first = field(packet, "first")?.value;
    const remove = field(packet, "remove")?.value;
    const insert = field(packet, "insert")?.value;
    if (!Number.isSafeInteger(first) || first < 0 || !Number.isSafeInteger(remove) ||
        remove < 0 || !stringArray(insert))
      return null;
    const prior = split(base.body, "\n");
    if (first > prior.length || remove > prior.length - first) return null;
    const lines = [];
    for (let i = 0; i < first; i++) push(lines, prior[i]);
    for (let i = 0; i < insert.length; i++) {
      const line = field(insert, i).value;
      if (line.includes("\n")) return null;
      push(lines, line);
    }
    for (let i = first + remove; i < prior.length; i++) push(lines, prior[i]);
    if (!lines.length) return null;
    const body = lines.join("\n");
    return packet.sha === base.sha && body !== base.body ? null
      : {scope: packet.scope, sha: packet.sha, body};
  }

  function projectRows(rows) {
    // Callers must supply the complete JSON records for a consumer that knows
    // this format, not a tool receipt or a partial native selection.
    if (!arrayData(rows) || rows.length < 2 || rows.length > maxRows || !denseArray(rows)) return rows;
    const schema = recordKeys(field(rows, 0).value);
    if (!schema?.length || schema.length > maxColumns) return rows;
    // This is an optional projection; bound expanded work even when the
    // input is a small DAG. Repeated references consume budget at every use.
    const budget = {visits: 65536, bytes: 1024 * 1024};
    budget.bytes -= 2 + rows.length - 1;
    budget.bytes -= 25 + schema.length; // Candidate wrapper and schema separators.
    for (const key of schema) if (!chargeProjection(budget, key)) return rows;
    const table = [];
    for (let i = 0; i < rows.length; i++) {
      const row = field(rows, i).value;
      const keys = recordKeys(row);
      if (!keys || keys.length !== schema.length) return rows;
      const values = [];
      budget.bytes -= 1 + 2 * schema.length; // Original row braces, commas, and colons.
      for (let j = 0; j < schema.length; j++) {
        if (keys[j] !== schema[j]) return rows;
        const value = field(row, schema[j]).value;
        if (!chargeProjection(budget, schema[j]) ||
            !jsonData(value, undefined, 0, budget)) return rows;
        push(values, value);
      }
      push(table, values);
    }
    return smaller({schema, rows: table}, rows, true);
  }

  function unprojectRows(packet) {
    if (isArray(packet)) return packet;
    const keys = recordKeys(packet);
    const schema = keys && field(packet, "schema")?.value;
    const rows = keys && field(packet, "rows")?.value;
    if (keys?.length !== 2 || !arrayData(schema) || !schema.length ||
        schema.length > maxColumns || !stringArray(schema) ||
        !arrayData(rows) || rows.length < 2 || rows.length > maxRows || !denseArray(rows))
      throw new TypeError("invalid projected rows");
    const columns = [];
    const distinct = new Set();
    for (let i = 0; i < schema.length; i++) {
      const column = field(schema, i).value;
      if (distinct.has(column)) throw new TypeError("duplicate projected column");
      distinct.add(column);
      push(columns, column);
    }
    const result = [];
    for (let i = 0; i < rows.length; i++) {
      const row = field(rows, i).value;
      if (!arrayData(row) || row.length !== columns.length || !denseArray(row))
        throw new TypeError("invalid projected row");
      const entries = [];
      for (let j = 0; j < columns.length; j++) {
        const value = field(row, j).value;
        if (!jsonData(value)) throw new TypeError("invalid projected cell");
        push(entries, [columns[j], value]);
      }
      push(result, Object.fromEntries(entries));
    }
    return result;
  }

  function packEvidenceStrings(values) {
    // Completeness and agreement on the wire format are caller preconditions.
    if (!arrayData(values) || values.length < 2 || values.length > maxRows || !stringArray(values)) return values;
    const indexes = new Map();
    const strings = [];
    const ids = [];
    for (let i = 0; i < values.length; i++) {
      const value = field(values, i).value;
      if (!indexes.has(value)) {
        indexes.set(value, strings.length);
        push(strings, value);
      }
      push(ids, indexes.get(value));
    }
    return smaller({format: registerFormat, strings, ids}, values, true);
  }

  function unpackEvidenceStrings(packet) {
    if (isArray(packet)) return packet;
    const keys = recordKeys(packet);
    const strings = keys && field(packet, "strings")?.value;
    const ids = keys && field(packet, "ids")?.value;
    if (keys?.length !== 3 || field(packet, "format")?.value !== registerFormat ||
        !arrayData(strings) || strings.length > maxRows || !stringArray(strings) ||
        !arrayData(ids) || ids.length > maxRows) throw new TypeError("invalid string-register packet");
    const values = [];
    for (let i = 0; i < ids.length; i++) {
      const id = field(ids, i)?.value;
      if (!Number.isSafeInteger(id) || id < 0 || id >= strings.length)
        throw new RangeError("unallocated string register");
      push(values, field(strings, id).value);
    }
    if (ownKeys(ids).length !== ids.length + 1) throw new TypeError("invalid string-register packet");
    return values;
  }

  Object.defineProperties(globalThis, {
    failureDecision: {value: failureDecision},
    projectLines: {value: projectLines},
    applyLineProjection: {value: applyLineProjection},
    projectRows: {value: projectRows},
    unprojectRows: {value: unprojectRows},
    packEvidenceStrings: {value: packEvidenceStrings},
    unpackEvidenceStrings: {value: unpackEvidenceStrings},
  });
})();
