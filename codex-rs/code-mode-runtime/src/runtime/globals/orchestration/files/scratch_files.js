// Create, replace and remove the session's own disposable files under .local/scratch.
function installScratchFiles({patchHash, publishPlan}, applyInverse) {
  // Scratch files stay inside the ordinary guarded patch and mutation ledger.
  // Only this session's confirmed creates may be replaced or removed, never a discovered
  // file. A claim binds the written digest, native endpoint and object; losing it only
  // means the file is treated as someone else's.
  const claimKey = path => JSON.stringify(["scratch", path.toLowerCase()]);
  const claimOf = path => {
    const claim = sessionFact(claimKey(path));
    return claim && JSON.parse(claim);
  };
  const claim = (path, value) => {
    sessionFact(claimKey(path), value);
    const names = new Set(JSON.parse(sessionFact(claimKey("")) ?? "[]"));
    if (value === null) names.delete(path);
    else names.add(path);
    sessionFact(claimKey(""), JSON.stringify([...names]));
  };
  const claimed = () => JSON.parse(sessionFact(claimKey("")) ?? "[]").filter(claimOf);
  const scratchPath = name => {
    // The directory may come along, as in every other use of the file.
    const spelling = typeof name === "string" ? name.replaceAll("\\", "/").replace(/^(\.\/)+/, "") : "";
    const inside = spelling.toLowerCase().startsWith(scratchDir.replaceAll("\\", "/").toLowerCase() + "/")
      ? spelling.slice(scratchDir.length + 1) : spelling;
    if (!inside || inside.length > 200 ||
        inside.split("/").some(part => !/^\.?[a-zA-Z0-9_-][a-zA-Z0-9._-]*$/.test(part) ||
          part.endsWith(".") || /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)/i.test(part)))
      throw new TypeError("expected a relative scratch filename without traversal or device names");
    return scratchDir + "/" + inside;
  };
  const writeScratch = async (files, replacing = true) => {
    if (!Array.isArray(files) || !files.length || files.length > 32)
      throw new TypeError("expected 1–32 scratch files");
    const add = files.map(({path, content}) => {
      if (typeof content !== "string" || !content.isWellFormed()) throw new TypeError("expected UTF-8 content");
      return [scratchPath(path), content];
    });
    const hashes = add.map(([,content]) => snapshotBytes(content));
    if (hashes.some(hash => !patchHash(hash)) || new Set(add.map(([p]) => p.toLowerCase())).size !== add.length)
      throw new Error("oversized or duplicate scratch file");
    const claims = new Map(replacing ? add.map(([path]) => [path, claimOf(path)]).filter(([, claim]) => claim) : []);
    const replace = claims.size ? await ownTexts(add, claims) : [];
    const patch = replace.length ? await applyInverse({replace, add:add.filter(([path]) => !claims.has(path))},
      new Map(replace.map(([path]) => [path, claims.get(path).slice(2)]))) : await publishPlan({add});
    if (wroteNothing(patch))
      throw Object.assign(new Error("nothing was written: " + patch.text), {evidence:patch});
    // A file that already holds the requested text is an unchanged endpoint, not a change.
    const pending = add.map(([path], i) => [path, i]).filter(([path, i]) => claims.get(path)?.[1] !== hashes[i]);
    const kind = path => claims.has(path) ? PatchChangeKind.Update : PatchChangeKind.Add;
    const published = pending.map(([path, i]) => patch.changes?.find(change =>
      change.kind === kind(path) && change.write_receipt?.sha256 === hashes[i] && change.write_receipt.publication &&
      publishedAt(change.path, path)));
    if (!(pending.length ? exactCommit(patch) : exactPublication(patch)) ||
        patch.changes?.length !== pending.length || published.some(change => !change))
      throw Object.assign(new Error("scratch creation unverified; reconcile receipt, do not replay"), {evidence:patch});
    for (const [n, [path, i]] of pending.entries())
      claim(path, JSON.stringify([path, hashes[i], ...published[n].write_receipt.publication]));
    return patch;
  };
  const publishedAt = (published, path) => {
    const spelling = published.replaceAll("\\", "/").toLowerCase();
    const expected = path.replaceAll("\\", "/").toLowerCase();
    return spelling === expected || spelling.endsWith("/" + expected);
  };
  // The current text must still be what this session wrote. The guarded patch checks
  // digest, endpoint and object once more when it publishes.
  const ownTexts = async (add, claims) => {
    const replace = [];
    for (const row of await readFilesQuietly([...claims.keys()])) {
      const {path} = row, own = claims.get(path);
      // A file that is gone needs an ordinary create.
      if (row.missing) { claims.delete(path); continue; }
      if (row.value?.initial?.source_sha256 !== own[1])
        throw Object.assign(new Error("scratch file is no longer what this session wrote; nothing was replaced: " + path), {evidence:row});
      const before = full_read_text(row);
      // A literal edit needs text to replace. An empty file is created again.
      if (!before) { await removeScratch([path]); claims.delete(path); continue; }
      replace.push([path, own[1], before, add.find(([target]) => target === path)[1]]);
    }
    return replace;
  };
  // Every file of this session that still holds what was written to it. Another one is no longer only its own.
  const unchangedClaims = async () => {
    const paths = claimed().slice(0, readFilePathLimit);
    const rows = paths.length ? await readFilesQuietly(paths) : [];
    return rows.filter(row => row.value?.initial?.source_sha256 === claimOf(row.path)[1]).map(row => row.path);
  };
  const removeScratch = async names => {
    const targets = names === undefined ? await unchangedClaims() : names.map(scratchPath);
    if (!targets.length) return;
    const guard = targets.map(path => {
      const own = claimOf(path);
      if (!own) throw new Error("not a scratch file created by this session: " + path);
      return [path, ...own.slice(1)];
    });
    // Consume claims before dispatch. A rewritten or interrupted cleanup
    // may already have removed the files; the names cannot be replayed.
    targets.forEach(path => claim(path, null));
    const remove = guard.map(([path, hash]) => [path, hash]);
    const patch = await applyInverse({remove}, new Map(guard.map(([path,,endpoint,object]) => [path, [endpoint, object]])));
    if (!exactCommit(patch) || patch.changes?.length !== remove.length ||
        patch.changes.some(change => change.kind !== PatchChangeKind.Delete))
      throw Object.assign(new Error("scratch cleanup unverified; reconcile changed paths, do not replay"), {evidence:patch});
    return patch;
  };
  Object.defineProperty(globalThis, "write_scratch_files", {
    value:function write_scratch_files(files) { return writeScratch(files); },
  });
  Object.defineProperty(globalThis, "remove_scratch_files", {value:removeScratch});
  Object.defineProperty(globalThis, "with_scratch_files", {
    value: async (files, work) => {
      if (typeof work !== "function") throw new TypeError("expected a scratch consumer");
      const batch = files.map(({path,content}) => ({path,content}));
      const names = batch.map(file => file.path);
      // The files are removed afterwards, so this never takes over an existing one.
      await writeScratch(batch, false);
      const [result] = await Promise.allSettled([Promise.resolve().then(() => work(scratchDir))]);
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
