  // Shows source text raw below a counted label instead of escaped in JSON.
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
      return value.selector?.kind === 'search' && value.status === SelectorStatus.Ok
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
      if (item.selector?.kind === 'search' && item.status === SelectorStatus.Ok && item.value?.hydrated_ranges)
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
          && original.every(row => row.selector?.kind === 'lines' && row.status === SelectorStatus.Ok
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
        // An item whose own fields have these names is printed unchanged.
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
