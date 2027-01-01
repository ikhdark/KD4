  // Writes exact JSON within a byte budget, and selects fields of a result.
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
  // Measured: from here on, escaping and counting natively is about six times
  // faster in a fresh cell and no slower than the optimized loop.
  const nativeEscapeUnits = 64;
  function jsonStringBytes(text, quoted, allowance) {
    let bytes = quoted ? 2 : 0;
    if (bytes + text.length > allowance) throw budgetExceeded;
    if (quoted && text.length >= nativeEscapeUnits) {
      bytes = utf8Length(stringify(text));
      if (bytes > allowance) throw budgetExceeded;
      return bytes;
    }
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
  const integerRangeError = 'BigInt exceeds the exact JSON integer transport range';
  function canonicalReplacer(maxBytes) {
    let remaining = maxBytes, root = true;
    const parents = [];
    // Cache only successfully counted shared strings within this traversal and
    // a small bound. Every occurrence still spends its full encoded byte cost.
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
          throw new RangeError(integerRangeError);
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
    const shape = (object, required) => {
      if (!object || typeof object !== 'object' || isArray(object) ||
          keys(object).some(key => !descriptor(object, key).enumerable || !required.includes(key)) ||
          required.some(key => !descriptor(object, key))) fail('invalid declaration fields');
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
    shape(options, ['fields', 'format']);
    const {fields, format} = options;
    if (!isArray(fields) || fields.length < 1 || fields.length > 64 ||
        !['json', 'text'].includes(format)) fail('requires 1..64 fields and an explicit json/text format');
    const values = Object.create(null), pointers = Object.create(null), seen = new Set();
    for (const field of fields) {
      shape(field, ['name', 'pointer']);
      if (typeof field.name !== 'string' || field.name.length === 0 || seen.has(field.name))
        fail('field names must be nonempty and unique');
      seen.add(field.name);
      values[field.name] = at(snapshot, field.pointer);
      pointers[field.name] = field.pointer;
    }
    // Bound selected data before allocating a textual copy.
    let text = encode(values);
    if (format === 'text') {
      if (fields.length !== 1) fail('text requires exactly one field');
      const item = values[fields[0].name];
      if (item === null || !['string', 'number', 'boolean', 'bigint'].includes(typeof item))
        fail('text requires a non-null scalar value');
      text = NativeString(item);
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
