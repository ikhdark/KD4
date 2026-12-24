function installScratchFiles({patchHash}, applyInverse) {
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
    if (!exactCommit(patch) || patch.changes?.length !== add.length || patch.changes.some((change,i) =>
          change.kind !== PatchChangeKind.Add || change.write_receipt?.sha256 !== hashes[i] ||
          !change.write_receipt.publication))
      throw Object.assign(new Error("scratch creation unverified; reconcile receipt, do not replay"), {evidence:patch});
    add.forEach(([path],i) => {
      const [endpoint, object] = patch.changes[i].write_receipt.publication;
      scratch.set(path, [path, hashes[i], endpoint, object]);
    });
    return patch;
  };
  const removeScratch = async names => {
    const targets = names === undefined ? [...scratch.keys()] : names.map(scratchPath);
    if (!targets.length) return;
    const guard = targets.map(path => {
      if (!scratch.has(path)) throw new Error("not a scratch create owned by this cell: " + path);
      return scratch.get(path);
    });
    // Consume claims before dispatch. A rewritten or interrupted cleanup
    // may already have removed the files; the names cannot be replayed.
    targets.forEach(path => scratch.delete(path));
    const remove = guard.map(([path, hash]) => [path, hash]);
    const patch = await applyInverse({remove}, new Map(guard.map(([path,,endpoint,object]) => [path, [endpoint, object]])));
    if (!exactCommit(patch) || patch.changes?.length !== remove.length ||
        patch.changes.some(change => change.kind !== PatchChangeKind.Delete))
      throw Object.assign(new Error("scratch cleanup unverified; reconcile changed paths, do not replay"), {evidence:patch});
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
