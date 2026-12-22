function installScratchFiles({patchHash}) {
  // Scratch files stay inside the ordinary guarded patch and mutation ledger.
  // Only this cell's confirmed creates may be removed, never a discovered file.
  const scratch = new Map();
  const scratchPath = name => {
    if (typeof name !== "string" || name.length > 200 ||
        name.split(/[\\/]/).some(part => !/^[a-zA-Z0-9_-][a-zA-Z0-9._-]*$/.test(part) ||
          part.endsWith(".") || /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)/i.test(part)))
      throw new TypeError("expected a relative scratch filename without traversal or device names");
    return ".local/scratch/" + name.replaceAll("\\", "/");
  };
  const writeScratch = async files => {
    if (!Array.isArray(files) || !files.length || files.length > 32)
      throw new TypeError("expected 1–32 scratch files");
    const add = files.map(({path, content}) => {
      if (typeof content !== "string" || !content.isWellFormed()) throw new TypeError("expected UTF-8 content");
      return [scratchPath(path), content];
    });
    const hashes = add.map(([,content]) => snapshotBytes(content));
    if (hashes.some(hash => !patchHash(hash)) || new Set(add.map(([p]) => p.toLowerCase())).size !== add.length)
      throw new Error("oversized or duplicate scratch file");
    const patch = await apply_patch_plan({add});
    if (!patch.success || !patch.changes_exact || patch.outcome !== PatchOutcome.Committed ||
        patch.changes.length !== add.length || patch.changes.some((change,i) =>
          change.kind !== PatchChangeKind.Add || change.write_receipt?.sha256 !== hashes[i]))
      throw Object.assign(new Error("scratch creation unverified; reconcile receipt, do not replay"), {evidence:patch});
    add.forEach(([path],i) => scratch.set(path, hashes[i]));
    return patch;
  };
  const removeScratch = async names => {
    const targets = names === undefined ? [...scratch.keys()] : names.map(scratchPath);
    if (!targets.length) return;
    const remove = targets.map(path => {
      if (!scratch.has(path)) throw new Error("not a scratch create owned by this cell: " + path);
      return [path, scratch.get(path)];
    });
    const patch = await apply_patch_plan({remove});
    if (!patch.success || !patch.changes_exact || patch.outcome !== PatchOutcome.Committed ||
        patch.changes.length !== remove.length || patch.changes.some(change => change.kind !== PatchChangeKind.Delete))
      throw Object.assign(new Error("scratch cleanup unverified; reconcile changed paths"), {evidence:patch});
    targets.forEach(path => scratch.delete(path));
    return patch;
  };
  Object.defineProperty(globalThis, "write_scratch_files", {value:writeScratch});
  Object.defineProperty(globalThis, "remove_scratch_files", {value:removeScratch});
  Object.defineProperty(globalThis, "with_scratch_files", {
    value: async (files, work) => {
      if (typeof work !== "function") throw new TypeError("expected a scratch consumer");
      const batch = files.map(({path,content}) => ({path,content}));
      const names = batch.map(file => file.path);
      await writeScratch(batch);
      const [result] = await Promise.allSettled([Promise.resolve().then(() => work(".local/scratch"))]);
      try { await removeScratch(names); }
      catch (error) {
        throw Object.assign(new Error("scratch cleanup failed; do not replay work", {cause:error}),
          {evidence:{result, cleanup:error.evidence}});
      }
      if (result.status === BatchStatus.Rejected) throw result.reason;
      return result.value;
    },
  });
}
