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
      if (!["committed", "unchanged"].includes(patch.outcome) || patch.changes_exact !== true ||
          !Array.isArray(patch.manifest) || typeof patch.environment_id !== "string")
        throw unverified(null);

      // Bind every requested hunk to the native final endpoint receipt. The
      // committed changes list omits no-ops and can contain intermediate writes.
      const covered = new Set();
      const readbackTargets = [];
      for (const entry of patch.manifest) {
        const ordinals = entry?.hunk_ordinals;
        const receipt = entry?.after;
        if (entry?.operation !== "update" || entry.role != null || entry.rolled_back !== false ||
            !["committed", "unchanged"].includes(entry.outcome) ||
            !Array.isArray(ordinals) || ordinals.length === 0 ||
            receipt?.state !== "present" || !patchHash(receipt.sha256) ||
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
      if (reads.some(row => row.status !== "fulfilled"))
        throw unverified(reads.map((row, index) => ({path: readbackTargets[index].path, ...row})));
      return {...patch, readbacks: reads.map(row => row.value)};
    },
  });

  // One builder for staging and publication. Staging resolves fresh literals
  // once. Publishing the resulting tuples never refreshes their guards.
  const planBuilder = {
    async prepare(options, preview = false) {
      const { update = [], replace = [], add = [], remove = [], guard = [] } =
        fileOptions("apply_patch_plan", options, ["update", "replace", "add", "remove", "guard"]);
      if (![update, replace, add, remove, guard].every(Array.isArray) ||
          (!update.length && !replace.length && !add.length && !remove.length) ||
          update.length + replace.length + add.length + 2 * remove.length + guard.length > patchLimit)
        throw new TypeError("expected 1–64 total edit and guard rows, including an edit");
      const tuple = (row, size) => {
        if (!Array.isArray(row) || row.length !== size || !patchPath(row[0]))
          throw new TypeError("expected a patch-safe path and exactly " + size + " tuple fields");
        return row;
      };
      // Capture the actual primitive values used to build the patch, not live
      // caller objects that may change during checksum acquisition or preflight.
      const draft = {guard: [], update: [], replace: [], add: [], remove: []};
      const plus = (lines, allowEmpty, saved) => {
        if (!Array.isArray(lines) || (!allowEmpty && !lines.length))
          throw new TypeError("expected replacement lines");
        return Array.from(lines, line => {
          if (typeof line !== "string" || /[\r\n\0]/.test(line))
            throw new TypeError("expected newline-free text lines");
          saved?.push(line);
          return "+" + line + "\n";
        }).join("");
      };
      const guards = Array.from(guard, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash)) throw new TypeError("expected a full dependency source hash");
        draft?.guard.push([path, hash]);
        return "*** Guard File: " + path + "\n*** Expect: sha256:" + hash + "\n";
      });
      // Keep the caller's draft order, but serialize each snapshot at its first
      // appearance. A new guard starts a new boundary even if an older hash
      // recurs later: ranges can chain, conflicting literal guards must fail.
      const updates = [];
      const latest = new Map();
      const updateOrdinals = new Map();
      const appendChunk = (edit, chunk) => {
        const [path, hash] = edit;
        const key = publishedPathKey(path) ?? path;
        let group = latest.get(key);
        if (!group || group.hash !== hash) {
          group = {hash, ordinal:updates.length + 1, parts: ["*** Update File: " + path + "\n"]};
          latest.set(key, group);
          updates.push(group.parts);
        }
        updateOrdinals.set(edit, group.ordinal);
        group.parts.push(chunk);
        return group.parts;
      };
      const deletions = new Map();
      for (const [index, row] of update.entries()) {
        const [path, hash, start, end, lines] = tuple(row, 5);
        if (!patchHash(hash) || !Number.isSafeInteger(end) ||
            (start === "after" ? end < 0 : !Number.isSafeInteger(start) || start < 1 || end < start))
          throw new TypeError("expected a full source hash and an inclusive range or 'after' position");
        const saved = [];
        const edit = [path, hash, start, end, saved];
        draft.update.push(edit);
        const header = "@@ codex-range " + start + ":" + end + " sha256:" + hash + "\n";
        if (!Array.isArray(lines) || (start === "after" && !lines.length))
          throw new TypeError("update[" + index + "][4] requires a line array; [] deletes an inclusive range only");
        const deleting = lines.length === 0;
        const body = plus(lines, deleting, saved);
        if (!body && !deleting) throw new TypeError("range deletion requires explicit []");
        const parts = appendChunk(edit, header + body);
        if (!body) {
          // Never send a bare header. Bind explicit '-' lines to the caller's
          // full guard; the patch owner checks both again at publication.
          const group = deletions.get(path) ?? {hash, ranges: []};
          if (group.hash !== hash) throw new TypeError("deletions require one original revision per file");
          deletions.set(path, group);
          group.ranges.push({start, end, parts, position: parts.length - 1});
        }
      }
      // Native range and literal chunks cannot share a hunk.
      latest.clear();
      // Do not reinterpret a missing or invalid tuple guard as a fresh edit.
      // Only the distinct object form asks for a checksum at plan execution.
      const acquire = new Set();
      const literals = Array.from(replace, row => {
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
        return {path, hash, from, to, count};
      });
      const additions = Array.from(add, row => {
        const [path, content] = tuple(row, 2);
        const saved = typeof content === "string" ? content : draft && [];
        draft?.add.push([path, saved]);
        return typeof content === "string"
          ? exactTextAdd(path, content)
          : "*** Add File: " + path + "\n" + plus(content, true, saved);
      });
      const removals = Array.from(remove, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash)) throw new TypeError("expected a full removal source hash");
        draft?.remove.push([path, hash]);
        guards.push("*** Guard File: " + path + "\n*** Expect: sha256:" + hash + "\n");
        return "*** Delete File: " + path + "\n";
      });
      const paths = preview ? [] : [...deletions.keys()];
      for (let i = 0; i < paths.length; i += 32) {
        const batch = paths.slice(i, i + 32);
        const rows = await read_files(batch, {
          intent: "exact",
          source_hashes: Object.fromEntries(batch.map(path => [path, deletions.get(path).hash])),
          line_ranges: Object.fromEntries(batch.map(path =>
            [path, deletions.get(path).ranges.map(({start, end}) => [start, end])])),
        });
        for (const row of rows) {
          if (row.status === "rejected") throw row.reason;
          const {ranges} = deletions.get(row.path);
          if (!row.value.selection_complete || row.value.line_windows.length !== ranges.length)
            throw new Error("incomplete deletion preimage: " + row.path);
          for (const [j, {start, end, parts, position}] of ranges.entries()) {
            const old = row.value.line_windows[j].text.replace(/\r?\n$/, "").split(/\r?\n/);
            // Generated deletion lines are logical preimages, not an
            // explicit request to remove the file's UTF-8 signature.
            if (start === 1) old[0] = old[0].replace(/^\uFEFF/, "");
            if (old.length !== end - start + 1 || old.some(line => /[\r\0]/.test(line)))
              throw new Error("invalid deletion preimage: " + row.path);
            parts[position] += old.map(line => "-" + line + "\n").join("");
          }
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
        const edit = [path, hash, from, to, count];
        draft.replace.push(edit);
        appendChunk(edit, "@@ codex-replace " + count + " sha256:" + hash +
          "\n-" + JSON.stringify(from) + "\n+" + JSON.stringify(to) + "\n");
      }
      const body = [...guards, ...updates.map(parts => parts.join("")), ...additions, ...removals].join("");
      return {body, draft, updateOrdinals};
    },
  };
  return planBuilder;
}
