// Chooses what a printed value looks like.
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
      setSource(value, {serialized: original, tool: {namespace: projected, name: sourceFragments},
        callId: native?.callId, nativeOwner: native?.nativeOwner === true});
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
    if (arguments.length === 2 && original === 'function_source') return functionSource(value);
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
          records.push({path, extractionTool: source.tool, extractionCallId: source.callId,
            nativeOwner: source.nativeOwner});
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
            callId: record.extractionCallId, nativeOwner: hasOwn(record, 'nativeOwner') && record.nativeOwner === true});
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
              result[key] = field && 'value' in field ? exact(field.value, depth + 1) : accessorOmitted;
            }
            if (keys(item).some(key => body.has(key))) result.body_omitted = true;
            return result;
          } finally { active.delete(item); }
        };
        const names = value !== null && typeof value === 'object' ? keys(value) : [];
        const entries = names.filter(name => name !== 'length').slice(0, 256).map(name => {
          const field = descriptor(value, name);
          return {key: name.length > 512 ? '[node identity omitted]' : name,
            value: field && 'value' in field ? exact(field.value) : accessorOmitted};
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
            throw new RangeError(integerRangeError);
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
            registerStructuredViews(value, row);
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
    // Only a directly printed native page or rows array gets this layout.
    // Nested user packets (including explicit codecs) keep their own schema.
    const structured = stableRealm && structuredView(value);
    if (structured) return render(structured);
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
        // A read_files rejection repeats the settled miss in its message.
        // Fold only a visible, unchanged native receipt, never a script error.
        if (roots && item !== null && typeof item === 'object' && !isArray(item) &&
            descriptor(item, 'message')?.enumerable && typeof item.message === 'string') {
          const evidence = descriptor(item, 'evidence');
          const initial = evidence?.enumerable && evidence.value != null &&
            !isArray(evidence.value) && !get(evidence.value)
            ? descriptor(evidence.value, 'initial') : undefined;
          const receipt = initial?.enumerable && initial.value != null ? get(initial.value) : undefined;
          if (receipt?.projected?.read_mode === ReadMode.NotFound &&
              receipt.projected.results?.[0]?.text === item.message &&
              same(initial.value, receipt.original)) {
            const {message, ...shown} = item;
            return shown;
          }
        }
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
    let used = utf8Length(rendered) + 1;
    const outputFrames = [], sourceFrames = [];
    for (const [index, body] of texts.entries()) {
      const label = render({body: index + 1, ...body.source, same_as_body: body.same_as_body});
      const raw = body.same_as_body === undefined ? body.text : '';
      const framingBytes = 10 + utf8Length(label) + (index ? 1 : 0);
      // A raw body already exists. Check its lower bound before scanning it,
      // and the complete frame before allocating any concatenated copy.
      if (displayLimit !== undefined && used + framingBytes + raw.length > displayLimit)
        throw budgetExceeded;
      const labelStart = used + (index ? 1 : 0);
      const bodyStart = used + framingBytes;
      used = bodyStart + utf8Length(raw);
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
