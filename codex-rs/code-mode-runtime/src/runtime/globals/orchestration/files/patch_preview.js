const previewLimitMessage = "preview exceeds 8 Mi UTF-16 units";
function installPatchPreview({patchPath, patchHash, patchLimit, publishedPathKey, originals}, planBuilder) {
  // As in native counted replacements, locate every site in one original, even if a replacement contains another term.
  const previewReplacements = (before, edits) => {
    if (!Array.isArray(before) || !before.length || before.length > 32 ||
        !Array.isArray(edits) || !edits.length || edits.length > patchLimit)
      throw new TypeError("expected 1–32 originals and 1–64 replacements");
    const files = new Map(), endpoints = new Set();
    for (const row of before) {
      const { path } = row;
      const original = full_read_text(row);
      const r = row.value.initial;
      const key = publishedPathKey(r.path);
      if (!key || !patchPath(path) || files.has(path) || endpoints.has(key) || r.git_source || r.module_resolution ||
          !patchHash(r.source_sha256) || !hasOriginalUtf8(r, r.source_sha256))
        throw new TypeError("expected distinct live original UTF-8 files");
      endpoints.add(key);
      files.set(path, { original, key, hash: r.source_sha256, sites: [] });
    }
    let remainingSites = 100000, remainingChars = 8 * 1024 * 1024;
    const replace = Array.from(edits, (item, index) => {
      if (!Array.isArray(item) || (item.length !== 3 && item.length !== 4))
        throw new TypeError("expected [path,from,to,count=1]");
      const [path, from, to, count = 1] = item;
      const file = files.get(path);
      const where = "preview_replacements edits[" + index + "] for " + path + ": ";
      if (!file)
        throw new TypeError(where + "path does not match any original row.path");
      if (typeof from !== "string" || !from || !from.isWellFormed())
        throw new TypeError(where + "from must be a nonempty well-formed string");
      if (typeof to !== "string" || !to.isWellFormed())
        throw new TypeError(where + "to must be a well-formed string");
      if (from === to)
        throw new TypeError(where + "from and to are identical; omit this no-op or supply changed text");
      if (!Number.isSafeInteger(count) || count < 1)
        throw new TypeError(where + "count must be a positive safe integer");
      const { original, sites } = file;
      let found = 0;
      for (let at = original.indexOf(from); at >= 0; at = original.indexOf(from, at + from.length)) {
        if (--remainingSites < 0) throw new RangeError("too many replacement sites");
        sites.push({ at, end: at + from.length, to });
        ++found;
      }
      if (found !== count) throw new Error("literal count mismatch in " + path + ": expected " + count + ", found " + found);
      return [path, file.hash, from, to, count];
    });
    const guard = [];
    for (const [path, file] of files) {
      if (file.sites.length) continue;
      guard.push([path, file.hash]);
      files.delete(path);
    }
    if (guard.length + replace.length > patchLimit) throw new RangeError("too many edits and guards");
    const expected = Array.from(files, ([path, { original, hash, key, sites }]) => {
      const parts = [];
      let offset = 0;
      for (const { at, end, to } of sites.sort((a, b) => a.at - b.at)) {
        if (at < offset) throw new Error("overlapping replacements: " + path);
        remainingChars -= at - offset + to.length;
        if (remainingChars < 0) throw new RangeError(previewLimitMessage);
        parts.push(original.slice(offset, at), to);
        offset = end;
      }
      remainingChars -= original.length - offset;
      if (remainingChars < 0) throw new RangeError(previewLimitMessage);
      parts.push(original.slice(offset));
      const text = parts.join("");
      if (text === original) throw new Error("unchanged original: " + path);
      return { path, key, source_sha256: hash, text };
    });
    return { plan: { replace, ...(guard.length && {guard}) }, expected };
  };
  Object.defineProperty(globalThis, "preview_replacements", { value: previewReplacements });

  // Validate the same tuples as publication. No fresh guards, reads or
  // filesystem assertions: creates and dependencies still require admission.
  Object.defineProperty(globalThis, "preview_patch_plan", {
    value: async function preview_patch_plan(plan, before) {
      const {draft} = await planBuilder.prepare(plan, true);
      if (before === undefined) {
        const sources = new Map(["guard","remove","replace","update"].flatMap(kind =>
          draft[kind].slice().reverse().map(([path, hash]) => [path, hash])));
        const creates = new Set(draft.add.map(([path]) => path));
        before = Array.from(originals.values(), v => v.row).filter(row =>
          creates.has(row.path) || (sources.has(row.path) &&
            sources.get(row.path) === row.value?.initial?.source_sha256));
      }
      const rows = new Map(), endpoints = new Set(), kinds = new Map();
      for (const row of before) {
        if (rows.has(row.path)) throw new Error("ambiguous original: " + row.path);
        rows.set(row.path, row);
      }
      const claim = (kind, path, hash) => {
        const row = rows.get(path), initial = row?.value?.initial;
        if (kind !== "add" && (!initial || initial.git_source || initial.module_resolution ||
            initial.source_sha256 !== hash || snapshotBytes(full_read_text(row)) !== hash))
          throw new Error("missing or stale original: " + path);
        if (!kinds.has(path)) {
          const key = (initial?.path ?? path).replaceAll("\\", "/").toLowerCase();
          if (endpoints.has(key)) throw new Error("aliased endpoint: " + path);
          endpoints.add(key);
          kinds.set(path, kind);
        } else if (kinds.get(path) !== kind || !["replace","update"].includes(kind))
          throw new Error("conflicting plan rows: " + path);
        return row;
      };
      const chains = new Map();
      for (const edit of draft.update) {
        const edits = chains.get(edit[0]) ?? [];
        edits.push(edit);
        chains.set(edit[0], edits);
      }
      for (const kind of ["guard","remove","replace","update","add"])
        for (const [path, hash] of draft[kind])
          claim(kind, path, kind === "update" ? chains.get(path)[0][1] : hash);
      const selected = kind => Array.from(kinds).filter(([,k]) => k === kind).map(([p]) => rows.get(p));
      const expected = [];
      const ordinary = [];
      for (const [path, edits] of chains) {
        if (edits.every(edit => edit[1] === edits[0][1])) ordinary.push(...edits);
        else expected.push(planBuilder.rangeChain(path, edits, full_read_text(rows.get(path))));
      }
      if (ordinary.length) expected.push(...source_batch(selected("update")).previewRanges(
        ordinary.map(([p,,...rest]) => [p,...rest])).expected);
      if (draft.replace.length) expected.push(...previewReplacements(selected("replace"),
        draft.replace.map(([p,,...rest]) => [p,...rest])).expected);
      for (const [path, content] of draft.add) {
        if (rows.has(path) && !rows.get(path)?.missing) throw new Error("create target exists: " + path);
        expected.push({path, text:typeof content === "string" ? content : content.map(line => line + "\n").join("")});
      }
      for (const [path, source_sha256] of draft.remove) expected.push({path, source_sha256, text:null});
      const files = expected.map(({path, source_sha256, text}) => {
        const preview_sha256 = text === null ? null : snapshotBytes(text);
        if (text !== null && (!text.isWellFormed() || !preview_sha256)) throw new Error("invalid or oversized preview: " + path);
        return {path, kind:kinds.get(path), before_sha256:source_sha256 ?? null, preview_sha256};
      });
      return {ok:true, plan:draft, expected, files};
    },
  });

  Object.defineProperty(globalThis, "review_replacements", {
    value: async function review_replacements(patch, before, edits) {
      // Regenerate the expected bytes, never trust a caller-edited preview.
      let review;
      try {
        const { expected } = previewReplacements(before, edits);
        review = await review_patch(patch, before);
        const targets = new Map(expected.map(file => [file.key, file]));
        if (review.readbacks.length !== targets.size) throw new Error("incomplete change inventory");
        for (const row of review.readbacks) {
          const key = publishedPathKey(row.value.initial.path);
          const target = targets.get(key);
          if (!target || full_read_text(row) !== target.text)
            throw new Error("unexpected postimage: " + row.path);
          targets.delete(key);
        }
        return { review, exact_postimages: true };
      } catch (cause) {
        throw Object.assign(new Error("replacement review unverified; do not replay the write: " + cause.message,
          { cause }), { evidence: { patch, before, review, failure: cause.evidence } });
      }
    },
  });
}
