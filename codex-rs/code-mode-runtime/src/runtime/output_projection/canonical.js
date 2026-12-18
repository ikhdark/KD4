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
