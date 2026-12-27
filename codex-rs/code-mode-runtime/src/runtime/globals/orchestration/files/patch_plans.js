// Normalize and serialize patch plans and guarded literal edits.
const EndpointState = Object.freeze({Present: "present", Absent: "absent"});
const patchChangeKinds = Object.freeze(Object.values(PatchChangeKind));
const EditStatus = Object.freeze({Unchanged: "unchanged", Verified: "verified", Compensated: "compensated"});
const publishedOutcome = outcome => outcome === PatchOutcome.Committed || outcome === PatchOutcome.Unchanged;
// A matching digest or ordinal alone cannot tie a hook-rewritten patch
// to the requested file, dependency guards, or cleanup authority.
const exactPublication = patch =>
  patch.success === true && patch.changes_exact === true && publishedOutcome(patch.outcome) &&
  Object.hasOwn(patch, "patch_input_unchanged") && patch.patch_input_unchanged === true;
const exactCommit = patch => exactPublication(patch) && patch.outcome === PatchOutcome.Committed;

// A value match alone does not prove that the observed file is still the
// single guarded update. Compare the full native source identity as well.
function matchesUpdatedSource(patch, before, after) {
  const change = patch.changes?.[0];
  return patch.changes?.length === 1 && change?.kind === PatchChangeKind.Update &&
    !!patch.environment_id && !!change.canonical_uri &&
    change.outcome === PatchOutcome.Committed && change.move_path === null &&
    before.environment_id === patch.environment_id && after.environment_id === patch.environment_id &&
    before.canonical_uri === change.canonical_uri && after.canonical_uri === change.canonical_uri &&
    typeof change.write_receipt?.sha256 === "string" && after.source_sha256 === change.write_receipt.sha256;
}

const endpointExpected = "expected a workspace endpoint URI";

function installPatchPlans({
  patchPath, patchHash, patchLimit, fileOptions, apply, exactTextAdd, checksum, acquirePatchSources,
  publishedPathKey,
}) {
  Object.defineProperty(globalThis, "apply_literal_edits", {
    value: async function apply_literal_edits(from, to, files) {
      if (typeof from !== "string" || !from || typeof to !== "string" ||
          !Array.isArray(files) || !files.length || files.length > patchLimit)
        throw new TypeError("expected a nonempty search literal, replacement text and 1–64 file selections");
      const search = JSON.stringify(from), replacement = JSON.stringify(to);
      const edits = Array.from(files, file => {
        const { path, source_sha256, count = 1 } = file ?? {};
        if (!patchPath(path) || (source_sha256 !== undefined && !patchHash(source_sha256)) ||
            !Number.isSafeInteger(count) || count < 0)
          throw new TypeError("expected a patch-safe path, optional full source hash and nonnegative count");
        return {path, source_sha256, count};
      });
      // Exact preimages don't require delivery of the rest of a generated
      // bundle. Acquire the original-byte guard through the native checksum
      // owner; the normal patch owner still checks scope, revision, and count.
      const paths = [...new Set(edits.filter(edit => edit.source_sha256 === undefined).map(edit => edit.path))];
      const sources = paths.length ? await acquirePatchSources(paths) : new Map();
      const body = edits.map(({path, source_sha256, count}) => {
        const source = sources.get(path);
        return "*** Update File: " + (source_sha256 === undefined ? source.path : path) +
          "\n@@ codex-replace " + count + " sha256:" + (source_sha256 ?? source.sha256) +
          "\n-" + search + "\n+" + replacement + "\n";
      }).join("");
      const patch = await apply(body);
      if (patch.success !== true) return patch;

      const unverified = readback => Object.assign(
        new Error("patch succeeded but readback was not verified; do not retry"),
        {evidence: {patch, readback}},
      );
      if (!exactPublication(patch) || !Array.isArray(patch.manifest) || typeof patch.environment_id !== "string")
        throw unverified(null);

      // Bind every requested hunk to the native final endpoint receipt. The
      // committed changes list omits no-ops and can contain intermediate writes.
      const covered = new Set();
      const readbackTargets = [];
      for (const entry of patch.manifest) {
        const ordinals = entry?.hunk_ordinals;
        const receipt = entry?.after;
        if (entry?.operation !== PatchChangeKind.Update || entry.role != null || entry.rolled_back !== false ||
            !publishedOutcome(entry.outcome) ||
            !Array.isArray(ordinals) || ordinals.length === 0 ||
            receipt?.state !== EndpointState.Present || !patchHash(receipt.sha256) ||
            !Number.isSafeInteger(receipt.bytes) || receipt.bytes < 0)
          throw unverified(null);
        for (const ordinal of ordinals) {
          if (!Number.isSafeInteger(ordinal) || ordinal < 1 || ordinal > edits.length || covered.has(ordinal))
            throw unverified(null);
          covered.add(ordinal);
        }
        const edit = edits[ordinals[0] - 1];
        const source = edit.source_sha256 === undefined ? sources.get(edit.path) : undefined;
        readbackTargets.push({path: source?.path ?? edit.path, source, receipt});
      }
      if (covered.size !== edits.length) throw unverified(null);
      const reads = await Promise.allSettled(readbackTargets.map(async ({path, source, receipt}) => {
        const readback = await checksum(path, receipt.sha256);
        const key = publishedPathKey(readback.path);
        if (key === undefined ||
            (source && (publishedPathKey(source.path) !== key || source.environment_id !== patch.environment_id)) ||
            readback.environment_id !== patch.environment_id ||
            readback.unchanged !== true || readback.sha256 !== receipt.sha256 ||
            readback.bytes_hashed !== receipt.bytes)
          throw Object.assign(new Error("readback differs from the native receipt"), {evidence: readback});
        return readback;
      }));
      if (reads.some(row => row.status !== BatchStatus.Fulfilled))
        throw unverified(reads.map((row, index) => ({path: readbackTargets[index].path, ...row})));
      return {...patch, readbacks: reads.map(row => row.value)};
    },
  });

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

  // One builder for staging and publication. Staging resolves fresh literals
  // once. Publishing the resulting tuples never refreshes their guards.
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
          throw new TypeError("expected a patch-safe path and exactly " + size + " tuple fields");
        return row;
      };
      // Capture the actual primitive values used to build the patch, not live
      // caller objects that may change during checksum acquisition or preflight.
      const draft = {guard: [], update: [], replace: [], add: [], remove: []};
      const plus = lines => lines.map(line => "+" + line + "\n").join("");
      const guardText = (path, hash, endpoint, object) => {
        const revision = hash === null ? "absent" : "sha256:" + hash;
        if (object !== undefined && (!endpoint || typeof object !== "string" ||
            !/^(?:[a-f0-9]{40}|[a-f0-9]{64})$/.test(object)))
          throw new TypeError("expected a native publication object");
        if (endpoint !== undefined && (typeof endpoint !== "string" || !endpoint || /[\r\n\0]/.test(endpoint)))
          throw new TypeError(endpointExpected);
        return "*** Guard File: " + path + "\n*** Expect: " + revision +
          (object ? " object:" + object : "") +
          (endpoint ? " endpoint:" + endpoint : "") + "\n";
      };
      const inverseGuard = (path, hash) => {
        const claim = claims.get(path);
        if (!claim || !claim[0] || !claim[1]) throw new Error("missing native publication identity");
        return guardText(path, hash, ...claim);
      };
      const guards = Array.from(guard, row => {
        const bound = row?.length === 3;
        const [path, hash, endpoint] = tuple(row, bound ? 3 : 2);
        if (bound && !endpoint) throw new TypeError(endpointExpected);
        if (!(bound && hash === null) && !patchHash(hash))
          throw new TypeError("expected a full dependency source hash");
        draft.guard.push(bound ? [path, hash, endpoint] : [path, hash]);
        return guardText(path, hash, endpoint);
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
        if (!patchHash(hash) || !Number.isSafeInteger(end) ||
            (start === "after" ? end < 0 : !Number.isSafeInteger(start) || start < 1 || end < start))
          throw new TypeError("expected a full source hash and an inclusive range or 'after' position");
        const lines = replacementLines(text, `update[${index}][4]`, start === "after");
        if (start === "after" && !lines.length)
          throw new TypeError("update[" + index + "][4] needs a line to insert; [] deletes an inclusive range only");
        addRange(path, hash, start, end, lines);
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
        if (fresh && preview) throw new TypeError("preview needs guarded literal tuples");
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
          const [row] = await read_files([path], {full:true, source_hashes:{[path]:hash}});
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
        draft?.remove.push([path, hash]);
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
      // Batch up to 32 paths; one read_files call admits 64 line ranges.
      const reads = [];
      if (!preview) for (const [path, removed] of deletions) {
        const edits = draft.update.filter(edit => edit[0] === path);
        const hash = edits[0][1];
        if (edits.every(edit => edit[1] === hash)) {
          for (const range of removed) {
            let read = reads.at(-1);
            if (!read || read.ranges === 64 || (read.paths.size === 32 && !read.paths.has(path)))
              reads.push(read = {ranges: 0, paths: new Map()});
            const selected = read.paths.get(path) ?? [];
            read.paths.set(path, selected);
            selected.push(range);
            ++read.ranges;
          }
          continue;
        }
        const [row] = await read_files([path], {full:true, source_hashes:{[path]:hash}});
        if (row.status === BatchStatus.Rejected) throw row.reason;
        const byEdit = new Map(removed.map(range => [range.edit, range]));
        rangeChain(path, edits, full_read_text(row), (edit, text) => bindDeletion(byEdit.get(edit), text));
      }
      for (const {paths} of reads) {
        const rows = await read_files([...paths.keys()], {
          intent: "exact",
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
