  // Remembers which printed form belongs to which native result.
  const stringify = JSON.stringify;
  const parse = JSON.parse;
  const rawJSON = JSON.rawJSON;
  const isRawJSON = JSON.isRawJSON;
  const NativeString = String;
  const booleanValue = Function.prototype.call.bind(Boolean.prototype.valueOf);
  const isArray = Array.isArray;
  const charCodeAt = Function.prototype.call.bind(String.prototype.charCodeAt);
  const functionSource = Function.prototype.call.bind(Function.prototype.toString);
  const NativeError = Error;
  const isNativeError = Error.isError;
  const displayReplacer = (_key, item) =>
    typeof item === 'bigint' ? {$bigint: item.toString()} : item;
  const toBigInt = BigInt;
  const isSafeInteger = Number.isSafeInteger;
  // Check JSON value boundaries only after the cheap digit scan: long
  // runs in hashes or source text rarely need a whole-packet reviver.
  // A token-like substring inside a string still takes the exact path.
  const longDigits = RegExp.prototype.exec.bind(/[0-9]{16}/);
  const possibleUnsafeInteger = RegExp.prototype.exec.bind(/(?:^|[[:,\s])-?[0-9]{16,}(?:$|[\s,\]}])/);
  const integerLexeme = RegExp.prototype.exec.bind(/^-?[0-9]+$/);
  const parseExact = value =>
    longDigits(value) === null || possibleUnsafeInteger(value) === null ? parse(value) :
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
  const coversAllOutput = ({streams_complete, stream_ranges, output_reduced, represented_producer_bytes}) =>
    streams_complete === true && stream_ranges?.length === 2 &&
    (output_reduced === true || represented_producer_bytes === stream_ranges[0].end + stream_ranges[1].end);
  const registerCommandEvidence = (value, completed = false) => {
    const observations = value.observations;
    const output = () => {
      // The owner's complete transcript already holds every delta. The deltas
      // alone can miss what another reader or an automatic report collected.
      const terminal = value.terminal;
      if (terminal?.retained_output_complete === true && typeof terminal.retained_output === "string")
        return terminal.retained_output;
      // A poll after the end starts at the first byte again, so nothing joins it.
      if (typeof terminal?.output === "string" && terminal.output !== "" &&
          (terminal.completion_recovered === true || (observations.length > 1 && coversAllOutput(terminal))))
        return terminal.output;
      let joined = "";
      for (let index = 0; index < observations.length; ++index)
        joined += observations[index]?.output ?? "";
      return joined;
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
  // Check the original dispatch, not the catalog in the cell restoring a
  // receipt. Explicit external calls keep ordinary extraction provenance.
  registerCommandEvidence.nativeReceipt = (receipt, name, field) => {
    attributionRealmIntact();
    const source = sourceOf(receipt);
    if (!source?.nativeOwner || source.tool.namespace !== null || source.tool.name !== name)
      throw new Error("expected an unmodified native " + name + " receipt");
    return extractResult(receipt, {
      fields: [{name: field, pointer: "/" + field}], format: "text",
    }).provenance;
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
      if (!target.complete || compact.length < raw.length) {
        const original = parse(raw);
        // The clipped change projection already owns a private mutation
        // baseline for the entire overflow. Share it, not another body copy.
        defineProperty(original, name, {value:lookup(value)?.original ?? parse(stringify(value))});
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
      ...summary, remaining_change_count: remaining.length, bodies: 'file.changed.remaining',
    }});
  };
  // A structured selection may be printed without its receipt. Bind those
  // views by identity only, without exposing a new extraction or storage owner.
  const structuredParents = new WeakMap();
  const structuredParent = structuredParents.get.bind(structuredParents);
  const bindStructured = structuredParents.set.bind(structuredParents);
  function registerStructuredViews(root, row) {
    if (row.selector?.kind !== 'structured' || !selectorComplete(row) ||
        !isArray(row.value?.rows) || !sourceOf(root)?.nativeOwner) return;
    bindStructured(row.value, row);
    bindStructured(row.value.rows, row);
  }
  const structuredDisplayOnly = 'script: rows remain an array of {row,value}; indexes and columns are display only';
  function structuredView(value) {
    const row = structuredParent(value);
    if (!row) return;
    const entry = get(row);
    const page = entry?.original?.value;
    const display = entry?.projected?.value;
    if (!page || !isArray(display?.rows) || hasOwn(page, 'display_only')) return;
    // Reuse precisely the layout chosen by the protocol. Carry every added
    // header (including dictionaries and row numbering) before its data.
    const headers = keys(display).filter(key => !hasOwn(page, key));
    if (!headers.length) return;
    const rowsOnly = isArray(value);
    const original = rowsOnly ? page.rows : page;
    if (!same(value, original) || !same(entry.root, entry.rootOriginal)) return;
    const shown = {display_only: structuredDisplayOnly};
    for (const key of headers) shown[key] = display[key];
    if (page.rows_exhausted === false) {
      shown.rows_exhausted = false;
      if (entry.original.continuation && !hasOwn(page, 'continuation'))
        shown.continuation = entry.original.continuation;
    }
    if (!rowsOnly) {
      // Whole-receipt printing abbreviates defaults; a standalone page has
      // no surrounding selector to supply its coverage or exhaustion state.
      for (const key of keys(page)) if (key !== 'rows') shown[key] = page[key];
    }
    shown.rows = display.rows;
    return displaySize(shown, true) < displaySize(original, true) ? shown : undefined;
  }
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
