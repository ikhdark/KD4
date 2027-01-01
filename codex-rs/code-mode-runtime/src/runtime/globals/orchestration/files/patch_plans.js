// Normalize and serialize patch plans and guarded literal edits.
const EndpointState = Object.freeze({Present: "present", Absent: "absent"});
const patchChangeKinds = Object.freeze(Object.values(PatchChangeKind));
const publishedOutcome = outcome => outcome === PatchOutcome.Committed || outcome === PatchOutcome.Unchanged;
// A matching digest or ordinal alone cannot tie a hook-rewritten patch
// to the requested file, dependency guards, or cleanup authority.
const exactPublication = patch =>
  patch.success === true && patch.changes_exact === true && publishedOutcome(patch.outcome) &&
  Object.hasOwn(patch, "patch_input_unchanged") && patch.patch_input_unchanged === true;
const exactCommit = patch => exactPublication(patch) && patch.outcome === PatchOutcome.Committed;
const wroteNothing = patch => patch.success === false && patch.changes_exact === true && patch.changes?.length === 0;

function installPatchPlans({patchPath, patchHash, fileOptions, exactTextAdd, acquirePatchSources, publishedPathKey}) {
  // Resolve chained hunks from the guarded disk revision, not by asking
  // the filesystem for an intermediate hash that has not been published.
  function rangeChain(path, edits, original, deletion) {
    const check = (ok, message) => { if (!ok) throw new Error(message); };
    let text = original;
    for (let i = 0; i < edits.length;) {
      const hash = edits[i][1];
      check(text.isWellFormed() && snapshotBytes(text) === hash, "stale range revision: " + path);
      const offsets = sourceLineOffsets(text, 250000);
      check(offsets, "range chain line limit: " + path);
      const start = i;
      while (i < edits.length && edits[i][1] === hash) {
        const edit = edits[i++];
        if (!edit[4].length && deletion) {
          check(edit[3] < offsets.length, "deletion outside source: " + path);
          deletion(edit, text.slice(offsets[edit[2] - 1], offsets[edit[3]]));
        }
      }
      text = renderRangeUpdates(edits.slice(start, i), () => ({text, offsets}), check)[0].text;
    }
    return {path, source_sha256: edits[0][1], text};
  }

  // One builder for previews and publication. Fresh literals resolve once.
  // Publishing the resulting tuples never refreshes their guards.
  const planBuilder = {
    rangeChain,
    // `previewText(path, hash)` marks a preview: it supplies the caller's retained original.
    async prepare(options, previewText, claims) {
      const preview = previewText !== undefined;
      const { update = [], replace = [], add = [], remove = [], guard = [] } =
        fileOptions("apply_patch_plan", options, ["update", "replace", "add", "remove", "guard"]);
      if (![update, replace, add, remove, guard].every(Array.isArray))
        throw new TypeError("expected arrays of edit and guard rows");
      const count = update.length + replace.length + add.length + remove.length + guard.length;
      if (count > planRowLimit)
        throw new TypeError(`patch plan exceeds ${planRowLimit} rows by ${count - planRowLimit}; got ${count} ` +
          `(update=${update.length}, replace=${replace.length}, add=${add.length}, ` +
          `remove=${remove.length}, guard=${guard.length}); ` +
          "consolidate edits against each original without dropping guards; split only independent changes");
      if (!update.length && !replace.length && !add.length && !remove.length)
        throw new TypeError("expected at least one edit; guards alone cannot be published");
      const tuple = (row, size) => {
        if (!Array.isArray(row) || row.length !== size || !patchPath(row[0]))
          throw new TypeError("expected an array row of exactly " + size + " fields starting with a patch-safe path; got " +
            (Array.isArray(row) ? row.length + " fields starting with " + JSON.stringify(row[0]) : typeof row));
        return row;
      };
      // Capture the actual primitive values used to build the patch, not live
      // caller objects that may change during checksum acquisition or preflight.
      const draft = {guard: [], update: [], replace: [], add: [], remove: []};
      const plus = lines => lines.map(line => "+" + line + "\n").join("");
      const guardText = (path, hash, endpoint, object) => {
        if (object !== undefined && (!endpoint || typeof object !== "string" ||
            !/^(?:[a-f0-9]{40}|[a-f0-9]{64})$/.test(object)))
          throw new TypeError("expected a native publication object");
        if (endpoint !== undefined && (typeof endpoint !== "string" || !endpoint || /[\r\n\0]/.test(endpoint)))
          throw new TypeError("expected a workspace endpoint URI");
        return "*** Guard File: " + path + "\n*** Expect: sha256:" + hash +
          (object ? " object:" + object : "") +
          (endpoint ? " endpoint:" + endpoint : "") + "\n";
      };
      const inverseGuard = (path, hash) => {
        const claim = claims.get(path);
        if (!claim || !claim[0] || !claim[1]) throw new Error("missing native publication identity");
        return guardText(path, hash, ...claim);
      };
      const guards = Array.from(guard, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash))
          throw new TypeError("expected a full dependency source hash");
        draft.guard.push([path, hash]);
        return guardText(path, hash);
      });
      // Keep the caller's file order, but serialize each snapshot at its first
      // appearance. A new guard starts a new boundary even if an older hash
      // recurs later: ranges can chain, conflicting literal guards must fail.
      const updates = [];
      const latest = new Map();
      const updateOrdinals = new Map();
      const openHunk = edit => {
        const [path, hash] = edit;
        const key = publishedPathKey(path) ?? path;
        let group = latest.get(key);
        if (!group || group.hash !== hash) {
          group = {hash, ordinal:updates.length + 1, parts: ["*** Update File: " + path + "\n"]};
          latest.set(key, group);
          updates.push(group.parts);
        }
        updateOrdinals.set(edit, group.ordinal);
        return group.parts;
      };
      const ranges = [];
      const addRange = (path, hash, start, end, lines) => {
        const edit = [path, hash, start, end, lines];
        draft.update.push(edit);
        const header = "@@ codex-range " + start + ":" + end + " sha256:" + hash + "\n";
        ranges.push({edit, parts: openHunk(edit), chunk: header + plus(lines), deleting: !lines.length});
      };
      for (const [index, row] of update.entries()) {
        const [path, hash, start, end, text] = tuple(row, 5);
        // N+1:N is the empty range behind line N: the same place as "after" N.
        const inserting = start === "after" || (Number.isSafeInteger(start) && start === end + 1);
        if (!patchHash(hash) || !Number.isSafeInteger(end) ||
            (inserting ? end < 0 : !Number.isSafeInteger(start) || start < 1 || end < start))
          throw new TypeError(`update[${index}] for ${path}: expected [path, full 64-character source_sha256, start, end, lines] ` +
            `with an inclusive range, or [path, source_sha256, "after", N, lines]`);
        const lines = replacementLines(text, `update[${index}][4]`, start === "after");
        if (inserting && !lines.length)
          throw new TypeError("update[" + index + "][4] needs a line to insert; [] deletes an inclusive range only");
        addRange(path, hash, inserting ? "after" : start, end, lines);
      }
      // Do not reinterpret a missing or invalid tuple guard as a fresh edit.
      // Only the distinct object form asks for a checksum at plan execution.
      const acquire = new Set();
      let literals = Array.from(replace, (row, index) => {
        const fresh = !Array.isArray(row);
        const [path, hash, from, to, count = 1] = fresh
          ? (() => {
              const item = fileOptions("replace", row, ["path", "from", "to", "count"]);
              return [item.path, undefined, item.from, item.to, item.count];
            })()
          : tuple(row, row?.length === 5 ? 5 : 4);
        if (!patchPath(path) || (!fresh && !patchHash(hash)) || typeof from !== "string" || !from ||
            typeof to !== "string" || !Number.isSafeInteger(count) || count < 0)
          throw new TypeError("expected a patch path, guarded tuple or fresh literal object, and nonnegative count");
        if (fresh && preview)
          throw new TypeError(`replace[${index}] for ${path}: a preview or a plan with beforeRows needs [path, source_sha256, from, to, count?]; ` +
            "without a hash call apply_patch_plan(plan) with no beforeRows");
        if (fresh) acquire.add(path);
        return {path, hash, from, to, count, index};
      });
      // Native range and literal chunks cannot share a hunk or a revision. Where both edit one
      // original, publish the literals as ranges of it. A literal guarded by another revision
      // stays a literal: it can follow the ranges. Claimed inverses keep their exact form.
      const mixed = new Map();
      const sourceKey = path => publishedPathKey(path) ?? path;
      if (!claims) for (const literal of literals) {
        const key = sourceKey(literal.path);
        const own = mixed.get(key)?.own ??
          Array.from(draft.update.entries()).filter(([, edit]) => sourceKey(edit[0]) === key);
        if (!own.length || own.some(([, edit]) => edit[1] !== literal.hash)) continue;
        if (!mixed.has(key)) mixed.set(key, {own, rows: []});
        mixed.get(key).rows.push(literal);
      }
      for (const {own, rows} of mixed.values()) {
        const [path, hash] = own[0][1];
        let text;
        if (preview) text = previewText(path, hash);
        else {
          const [row] = await readFilesQuietly([path], {source_hashes:{[path]:hash}});
          if (row.status === BatchStatus.Rejected) throw row.reason;
          text = full_read_text(row);
        }
        const edits = own.map(([index, [, , start, end, lines]]) => ({index, start, end, lines}));
        for (const range of literalRanges(path, hash, text, rows, edits)) addRange(path, hash, ...range);
        literals = literals.filter(literal => !rows.includes(literal));
      }
      if (draft.update.length + literals.length + add.length + remove.length + guard.length > planRowLimit)
        throw new RangeError(`replace rows beside update rows need ${draft.update.length} ranges, above the ` +
          `${planRowLimit}-row plan limit; use one form per file`);
      latest.clear();
      const additions = Array.from(add, (row, index) => {
        const [path, content] = tuple(row, 2);
        const saved = typeof content === "string" ? content : replacementLines(content, `add[${index}][1]`);
        draft.add.push([path, saved]);
        return typeof content === "string"
          ? exactTextAdd(path, content)
          : "*** Add File: " + path + "\n" + plus(saved);
      });
      const removals = Array.from(remove, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash)) throw new TypeError("expected a full removal source hash");
        draft.remove.push([path, hash]);
        if (!draft.guard.some(([target, revision]) => target === path && revision === hash))
          guards.push(claims ? inverseGuard(path, hash) : guardText(path, hash));
        return "*** Delete File: " + path + "\n";
      });
      // Use the actual group selected by openHunk, including path spelling
      // aliases and guard changes. Reject before deletion reads or fresh guards.
      const order = rangeOrder(draft.update, edit => updateOrdinals.get(edit), () => ({
        ...draft,
        replace: literals.map(({path, hash, from, to, count}) =>
          hash === undefined ? {path, from, to, count} : [path, hash, from, to, count]),
      }));
      draft.update = order.map(index => draft.update[index]);
      const deletions = new Map();
      for (const index of order) {
        const {edit, parts, chunk, deleting} = ranges[index];
        parts.push(chunk);
        if (!deleting) continue;
        // Never send a bare header. Bind explicit '-' lines to the caller's
        // full guard; the patch owner checks both again at publication.
        const [path, , start, end] = edit;
        const removed = deletions.get(path) ?? [];
        deletions.set(path, removed);
        removed.push({edit, start, end, parts, position: parts.length - 1});
      }
      const bindDeletion = ({start, end, parts, position}, text) => {
        const old = text.replace(/\r?\n$/, "").split(/\r?\n/);
        if (start === 1) old[0] = old[0].replace(/^\uFEFF/, "");
        if (old.length !== end - start + 1 || old.some(line => /[\r\0]/.test(line)))
          throw new Error("invalid deletion preimage");
        parts[position] += old.map(line => "-" + line + "\n").join("");
      };
      // One read_files call takes 64 ranges per path and readFilePathLimit in total.
      const reads = [];
      if (!preview) for (const [path, removed] of deletions) {
        const edits = draft.update.filter(edit => edit[0] === path);
        const hash = edits[0][1];
        if (edits.every(edit => edit[1] === hash)) {
          for (const range of removed) {
            let read = reads.at(-1);
            if (!read || read.ranges === readFilePathLimit || read.paths.get(path)?.length === 64)
              reads.push(read = {ranges: 0, paths: new Map()});
            const selected = read.paths.get(path) ?? [];
            read.paths.set(path, selected);
            selected.push(range);
            ++read.ranges;
          }
          continue;
        }
        const [row] = await readFilesQuietly([path], {source_hashes:{[path]:hash}});
        if (row.status === BatchStatus.Rejected) throw row.reason;
        const byEdit = new Map(removed.map(range => [range.edit, range]));
        rangeChain(path, edits, full_read_text(row), (edit, text) => bindDeletion(byEdit.get(edit), text));
      }
      for (const {paths} of reads) {
        const rows = await read_files([...paths.keys()], {
          source_hashes: Object.fromEntries(Array.from(paths, ([path, [{edit}]]) => [path, edit[1]])),
          line_ranges: Object.fromEntries(Array.from(paths, ([path, selected]) =>
            [path, selected.map(({start, end}) => [start, end])])),
        });
        for (const row of rows) {
          if (row.status === BatchStatus.Rejected) throw row.reason;
          const selected = paths.get(row.path);
          if (!row.value.selection_complete || row.value.line_windows.length !== selected.length)
            throw new Error("incomplete deletion preimage: " + row.path);
          for (const [j, range] of selected.entries())
            bindDeletion(range, row.value.line_windows[j].text);
        }
      }
      const sources = acquire.size ? await acquirePatchSources([...acquire]) : new Map();
      for (let {path, hash, from, to, count} of literals) {
        // Bind matching fresh and guarded spellings to the same resolved path
        // in both the wire patch and the draft. Never refresh a supplied hash.
        const source = sources.get(path);
        if (source) {
          path = source.path;
          hash ??= source.sha256;
        }
        if (claims) guards.push(inverseGuard(path, hash));
        const edit = [path, hash, from, to, count];
        draft.replace.push(edit);
        openHunk(edit).push("@@ codex-replace " + count + " sha256:" + hash +
          "\n-" + JSON.stringify(from) + "\n+" + JSON.stringify(to) + "\n");
      }
      // Preview omits deletion reads. Never expose bare deletion headers
      // as a publishable body, even to the private reviewed-plan path.
      if (preview && deletions.size) return {draft};
      const body = [...guards, ...updates.map(parts => parts.join("")), ...additions, ...removals].join("");
      return {body, draft, updateOrdinals, fresh:acquire.size > 0};
    },
  };
  return planBuilder;
}
