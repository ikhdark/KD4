const previewLimitMessage = "preview exceeds 8 Mi UTF-16 units";
function staleOriginal(path) {
  return "stale original: " + path;
}
function staleGuardedOriginal(path) {
  return staleOriginal(path) + "; reconcile the guarded revision before preview";
}
function installPatchPreview({patchPath, patchHash, publishedPathKey, originals}, planBuilder) {
  const checkOriginal = (text, hash, path) => {
    if (!text.isWellFormed() || snapshotBytes(text) !== hash)
      throw new Error(staleGuardedOriginal(path));
  };
  // Never let a large or unavailable line index hide the count/overlap error.
  const locations = (before, path, offsets) => {
    if (!offsets.length) return "";
    try {
      const sites = source_batch(before).locate(offsets.map(offset => [path, offset]));
      return "; original line:column (1-based): " + sites.map(s => s.line + ":" + s.column).join(", ");
    } catch {
      return ""; // The original UTF-16 offsets remain authoritative.
    }
  };
  // As in native counted replacements, locate every site in one original, even if a replacement contains another term.
  const previewReplacements = (before, edits) => {
    if (!Array.isArray(before) || !before.length || before.length > 32 ||
        !Array.isArray(edits) || !edits.length || edits.length > planRowLimit)
      throw new TypeError(`expected 1–32 originals and 1–${planRowLimit} replacements`);
    const files = new Map(), endpoints = new Set();
    for (const row of before) {
      const { path } = row;
      const original = full_read_text(row);
      const r = row.value.initial;
      const key = publishedPathKey(r.path);
      if (!key || !patchPath(path) || files.has(path) || endpoints.has(key) || r.git_source || r.module_resolution ||
          !patchHash(r.source_sha256) || !hasOriginalUtf8(r, r.source_sha256))
        throw new TypeError("expected distinct live original UTF-8 files");
      const hash = r.source_sha256;
      checkOriginal(original, hash, path);
      endpoints.add(key);
      files.set(path, { original, key, hash, sites: [] });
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
        sites.push({ at, end: at + from.length, index });
        ++found;
      }
      if (found !== count) {
        // These sites are still in tuple order; report only this edit's matches.
        const first = sites.length - found;
        const offsets = sites.slice(first, first + 8).map(site => site.at);
        const crlf = from.replace(/\r?\n/g, "\r\n");
        const lineEndings = !found && crlf !== from && original.includes(crlf)
          ? "; the source uses CRLF here and from would match with its LF converted to CRLF" : "";
        throw new Error(where + "literal count mismatch: expected " + count + ", found " + found +
          lineEndings + (found ? "; original UTF-16 offsets: " + offsets.join(", ") + (found > offsets.length ? ", ..." : "") : "") +
          locations(before, path, offsets));
      }
      return [path, file.hash, from, to, count];
    });
    const guard = [];
    for (const [path, file] of files) {
      if (file.sites.length) continue;
      guard.push([path, file.hash]);
      files.delete(path);
    }
    if (guard.length + replace.length > planRowLimit) throw new RangeError("too many edits and guards");
    const expected = Array.from(files, ([path, { original, hash, key, sites }]) => {
      const parts = [];
      let offset = 0, previous;
      for (const { at, end, index } of sites.sort((a, b) => a.at - b.at)) {
        if (at < offset) throw new Error("overlapping replacements: " + path +
          " edits[" + previous + "] and edits[" + index + "] at original UTF-16 offset " + at +
          locations(before, path, [at]));
        previous = index;
        const to = replace[index][3];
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
      const pathKey = path => publishedPathKey(path) ?? path.replaceAll("\\", "/");
      const cached = before === undefined;
      const retained = cached ? Array.from(originals.values(), v => v.row) : before;
      const rowKeys = row => {
        const initial = row.value?.initial;
        const keys = new Set([pathKey(row.path)]);
        // A staged fresh literal uses the resolved checksum path even when
        // read_files was called relatively. Readbacks can prove the reverse.
        if (row.file_complete && row.value?.file_complete && !initial?.git_source &&
            !initial?.module_resolution && initial?.snapshot_original_utf8 === true) {
          const absolute = publishedPathKey(initial.path);
          if (absolute) keys.add(absolute);
          const relative = snapshotRelativePath(row);
          if (relative) keys.add(pathKey(relative));
        }
        return keys;
      };
      const missingOriginal = path =>
        new Error("missing live original: " + path + "; pass the complete read_files row for this path");
      const {draft} = await planBuilder.prepare(plan, (path, hash) => {
        const row = retained.find(row => row.value?.initial?.source_sha256 === hash && rowKeys(row).has(pathKey(path)));
        if (!row) throw missingOriginal(path);
        return full_read_text(row);
      });
      // The first guard binds the disk revision; a range chain checks its
      // own intermediate revisions. Keep draft spellings for publication.
      const sources = new Map();
      for (const kind of ["guard","remove","replace","update"])
        for (const [path, hash] of draft[kind])
          if (hash !== null && !sources.has(path)) sources.set(path, hash);
      const aliases = new Map(Array.from(sources, ([path, hash]) => [pathKey(path), hash]));
      const creates = new Set(draft.add.map(([path]) => pathKey(path)));
      const rows = new Map(), endpoints = new Map(), kinds = new Map();
      const bindings = new Map(draft.guard.filter(row => row.length === 3).map(
        ([path,,endpoint]) => [path, endpoint]));
      const claimed = new Set();
      const originalsByPath = new Map();
      for (const row of retained) {
        for (const key of rowKeys(row)) {
          if (cached && !creates.has(key) && aliases.get(key) !== row.value?.initial?.source_sha256) continue;
          originalsByPath.set(key, originalsByPath.has(key) ? null : row);
        }
      }
      // Validate every tuple here. Each renderer hashes the actual text it
      // consumes once per source, so only guards and removals need a check here.
      const claim = (kind, path, hash) => {
        // Join review readbacks for preview only. Never rewrite the plan,
        // infer a base directory, or substitute a hash for the caller's guard.
        if (!rows.has(path)) {
          const original = originalsByPath.get(pathKey(path));
          if (original === null) throw new Error("ambiguous original: " + path);
          if (original) rows.set(path, original.path === path ? original : {...original, path});
        }
        const row = rows.get(path), initial = row?.value?.initial;
        if (kind !== "add") {
          if (!initial || initial.git_source || initial.module_resolution)
            throw missingOriginal(path);
          if (initial.source_sha256 !== hash || sources.get(path) !== hash)
            throw new Error(staleGuardedOriginal(path));
          if (kind === "guard" || kind === "remove") checkOriginal(full_read_text(row), hash, path);
        }
        if (!kinds.has(path)) {
          const key = (initial?.path ?? path).replaceAll("\\", "/").toLowerCase();
          const endpoint = bindings.get(path);
          // Native admission revalidates the exact ledger URIs. Without both
          // bindings, keep rejecting case aliases conservatively.
          if ((endpoints.has(key) && (!endpoint || !endpoints.get(key))) ||
              (endpoint && claimed.has(endpoint)))
            throw new Error("aliased endpoint: " + path);
          endpoints.set(key, endpoint);
          if (endpoint) claimed.add(endpoint);
          kinds.set(path, kind);
        } else if (kinds.get(path) === "guard" && kind !== "add") {
          // A validated source guard is a precondition, not a second mutation.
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
        for (const [path, hash] of draft[kind]) {
          if (kind === "guard" && hash === null) {
            // The matching create checks known originals; native admission proves absence.
            if (!draft.add.some(([target]) => target === path))
              throw new Error("absent workspace guard requires a create: " + path);
            continue;
          }
          claim(kind, path, kind === "update" ? chains.get(path)[0][1] : hash);
        }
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
        if (source_sha256 !== sources.get(path)) throw new Error(staleOriginal(path));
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
