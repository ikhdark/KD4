// Preview guarded plans and verify intended postimages against the published endpoints.
const patchReviewLimit = readFilePathLimit;
const patchReviewBytes = 8 * 1024 * 1024;
// The plan can be published, but its result cannot be read back and compared in full.
class UnsupportedReview extends TypeError {}
const reviewPlanRequired = `a full review takes up to ${patchReviewLimit} files, each changed from one UTF-8 revision`;
const reviewReadLimit = "a full review reads back up to 8 MiB";
const reviewCreatePath = "a full review needs a resolved absolute or normal cwd-relative path: ";
const comparedByHash = "; the written bytes were compared with the plan by their hash";
const reviewMismatch = "incomplete or changed publication; cannot verify intended postimages";
const reviewFailure = "postimage review unverified; do not replay the write: ";
const previewLimitMessage = "preview exceeds 8 Mi UTF-16 units";
function staleOriginal(path) {
  return "stale original: " + path;
}
function staleGuardedOriginal(path) {
  return staleOriginal(path) + "; reconcile the guarded revision before preview";
}
function installPatchPreview({patchPath, patchHash, publishedPathKey}, planBuilder, completePlan) {
  // Compare only explicit previews, not the internal render on the write
  // path. Keep the exact validated strings, never re-read caller-owned rows.
  const withSyntax = (result, inputs) => {
    const candidates = result.expected.filter(file => file.text !== null);
    const comparisons = previewSyntax(candidates.map(({path, source_sha256, text}) =>
      [path, source_sha256 === undefined ? "" : inputs.get(path), text]));
    const diagnostics = [];
    const syntax_coverage = candidates.map(({path}, index) => {
      const comparison = comparisons?.[index];
      if (comparison?.diagnostic) diagnostics.push(comparison.diagnostic);
      if (!comparison) diagnostics.push({
        path, kind:"syntax_check_skipped", advisory:true, reason:"preview_unavailable",
      });
      return {path, status:comparison?.status ?? "skipped"};
    });
    return {...result, diagnostics, syntax_coverage};
  };
  const checkOriginal = (text, hash, path) => {
    if (!text.isWellFormed() || snapshotBytes(text) !== hash)
      throw new Error(staleGuardedOriginal(path));
  };
  // Never let a large or unavailable line index hide the count/overlap error.
  const locations = (before, path, offsets) => {
    if (!offsets.length) return "";
    try {
      const sites = sourceBatch(before).locate(offsets.map(offset => [path, offset]));
      return "; original line:column (1-based): " + sites.map(s => s.line + ":" + s.column).join(", ");
    } catch {
      return ""; // The original UTF-16 offsets remain authoritative.
    }
  };
  // As in native counted replacements, locate every site in one original, even if a replacement contains another term.
  const previewReplacements = (before, edits, inputs) => {
    if (!Array.isArray(before) || !before.length || before.length > patchReviewLimit ||
        !Array.isArray(edits) || !edits.length || edits.length > planRowLimit)
      throw new TypeError(`expected 1–${patchReviewLimit} originals and 1–${planRowLimit} replacements`);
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
      const where = "replace[" + index + "] for " + path + ": ";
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
        throw new Error(where + "literal count mismatch: expected " + count + ", found " + found +
          (found ? "; original UTF-16 offsets: " + offsets.join(", ") + (found > offsets.length ? ", ..." : "") : "") +
          locations(before, path, offsets) + (found ? "" : nearestLines(original, from)));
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
      inputs?.set(path, original);
      return { path, key, source_sha256: hash, text };
    });
    return { plan: { replace, ...(guard.length && {guard}) }, expected };
  };


  // Validate the same tuples as publication. No fresh guards, reads or
  // filesystem assertions: creates and dependencies still require admission.
  const preview = {
    async prepare(plan, retained, publication, inputs) {
      const pathKey = path => publishedPathKey(path) ?? path.replaceAll("\\", "/");
      const rowKeys = row => {
        const initial = row.value?.initial;
        const keys = new Set([pathKey(row.path)]);
        // A resolved fresh literal uses the checksum path even when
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
        new UnsupportedReview("no full text of the named revision is at hand: " + path);
      const prepared = publication ?? await planBuilder.prepare(plan, (path, hash) => {
        const row = retained.find(row => row.value?.initial?.source_sha256 === hash && rowKeys(row).has(pathKey(path)));
        if (!row) throw missingOriginal(path);
        return full_read_text(row);
      });
      const {draft} = prepared;
      // The first guard binds the disk revision; a range chain checks its
      // own intermediate revisions. Keep draft spellings for publication.
      const sources = new Map();
      for (const kind of ["guard","remove","replace","update"])
        for (const [path, hash] of draft[kind])
          if (!sources.has(path)) sources.set(path, hash);

      const rows = new Map(), endpoints = new Set(), kinds = new Map();
      const originalsByPath = new Map();
      for (const row of retained) {
        for (const key of rowKeys(row)) originalsByPath.set(key, originalsByPath.has(key) ? null : row);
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
          if (endpoints.has(key)) throw new Error("aliased endpoint: " + path);
          endpoints.add(key);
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
        for (const [path, hash] of draft[kind])
          claim(kind, path, kind === "update" ? chains.get(path)[0][1] : hash);
      const expected = [];
      for (const [path, edits] of chains) {
        const original = full_read_text(rows.get(path));
        expected.push(planBuilder.rangeChain(path, edits, original));
        inputs?.set(path, original);
      }
      if (draft.replace.length) expected.push(...previewReplacements(
        Array.from(kinds).filter(([, kind]) => kind === "replace").map(([path]) => rows.get(path)),
        draft.replace.map(([p,,...rest]) => [p,...rest]), inputs).expected);
      for (const [path, content] of draft.add) {

        expected.push({path, text:typeof content === "string" ? content : content.map(line => line + "\n").join("")});
      }
      for (const [path, source_sha256] of draft.remove) {
        inputs?.set(path, full_read_text(rows.get(path)));
        expected.push({path, source_sha256, text:null});
      }
      const files = expected.map(({path, source_sha256, text}) => {
        if (source_sha256 !== sources.get(path)) throw new Error(staleOriginal(path));
        const preview_sha256 = text === null ? null : snapshotBytes(text);
        if (text !== null && (!text.isWellFormed() || !preview_sha256)) throw new Error("invalid or oversized preview: " + path);
        return {path, kind:kinds.get(path), before_sha256:source_sha256 ?? null, preview_sha256};
      });
      return {result:{ok:true, plan:draft, expected, files}, rows, prepared};
    },

    async verify(patch, before, render) {
      if (metLaterChange(patch))
        return {review:incompleteReview(patch, mergedReviewReason), exact_postimages:false};
      let review;
      try {
        const expected = render();
        const targets = new Map(expected.map(file => [file.key, file]));
        // A hook can change a guard without changing a single byte of output.
        if (!exactCommit(patch) || targets.size !== expected.length) throw new Error(reviewMismatch);
        review = await review_patch(patch, before);
        if (review.files.length !== targets.size) throw new Error(reviewMismatch);
        const live = new Map();
        for (const row of review.readbacks)
          if (row) live.set(publishedPathKey(row.value.initial.path), row);
        for (const file of review.files) {
          const key = publishedPathKey(file.path);
          const row = live.get(key);
          const target = targets.get(key) ??
            (file.kind === PatchChangeKind.Add && row && targets.get(snapshotRelativePath(row)));
          // review_patch independently proved absence for deletions. For
          // everything else compare complete text, never the displayed hunks.
          if (!target || file.before_sha256 !== (target.source_sha256 ?? null) ||
              (file.kind === PatchChangeKind.Delete ? null : full_read_text(row)) !== target.text)
            throw new Error("unexpected postimage: " + file.path);
          targets.delete(target.key);
        }
        return {review, exact_postimages:true};
      } catch (cause) {
        throw Object.assign(new Error(reviewFailure + cause.message, {cause}),
          {evidence:{patch, before, review, failure:cause.evidence}});
      }
    },
  };

  Object.defineProperty(globalThis, "preview_patch_plan", {
    value: async function preview_patch_plan(options, before) {
      const inputs = new Map();
      const {plan, rows} = await completePlan(options, before);
      const {result} = await preview.prepare(plan, rows, undefined, inputs);
      return withSyntax(result, inputs);
    },
  });

  // Keep normalized tuples and intended bytes out of caller-owned objects.
  const bindTargets = (expected, rows) => {
    for (const target of expected) {
      if (target.source_sha256 === undefined) {
        // A new relative path has no original. Match only the native readback's
        // cwd-relative spelling; never infer the base from a sibling file.
        target.key = publishedPathKey(target.path);
        if (!target.key) {
          const relative = target.path.replaceAll("\\", "/");
          if (relative.includes(":") || relative.split("/").some(part => !part || part === "." || part === ".."))
            throw new UnsupportedReview(reviewCreatePath + target.path);
          target.key = relative;
        }
        continue;
      }
      const original = rows.get(target.path).value.initial;
      target.key = publishedPathKey(original.path);
      if (!target.key || !hasOriginalUtf8(original, target.source_sha256))
        throw new UnsupportedReview(reviewPlanRequired + ": " + target.path);
    }
  };
  // Why the result cannot be read back in full, or undefined.
  const reviewObstacle = (plan, expected, rows) => {
    if (expected.length > patchReviewLimit ||
        plan.update.some(([path, hash]) => hash !== rows.get(path).value.initial.source_sha256))
      return reviewPlanRequired;
    // Each UTF-16 unit costs at most three UTF-8 bytes. Count exactly
    // only when the postimages together could exceed a full read batch.
    if (expected.reduce((n, file) => n + (file.text?.length ?? 0), 0) * 3 > patchReviewBytes) {
      let remaining = patchReviewBytes;
      for (const {text} of expected)
        if (text !== null && (remaining -= utf8Length(text)) < 0) return reviewReadLimit;
    }
  };
  // The native owner hashes what it wrote. Equal hashes prove the planned bytes without a read.
  const compareWritten = (patch, expected, obstacle) => {
    const written = new Map();
    for (const change of patch.changes ?? []) {
      const key = publishedPathKey(change.path);
      if (key) written.set(key, change);
    }
    const changeOf = key => written.get(key) ?? (publishedPathKey(key) ? undefined
      : [...written].find(([path]) => path.toLowerCase().endsWith("/" + key.toLowerCase()))?.[1]);
    const exact = exactCommit(patch) && expected.every(({key, text}) => {
      const change = changeOf(key);
      return change?.outcome === PatchOutcome.Committed && (text === null ? change.kind === PatchChangeKind.Delete
        : change.kind !== PatchChangeKind.Delete && change.write_receipt?.sha256 === snapshotBytes(text));
    });
    return {review:incompleteReview(patch, obstacle + (exact ? comparedByHash : "")), exact_postimages:exact};
  };
  const prepareReview = async (publication, retained) => {
    const inputs = new Map();
    const {result:{plan, expected}, rows} = await preview.prepare(undefined, retained, publication, inputs);
    bindTargets(expected, rows);
    const obstacle = reviewObstacle(plan, expected, rows);
    const sources = expected.filter(target => target.source_sha256 !== undefined).map(target => rows.get(target.path));
    return {publication,
      changes:expected.map(({path, source_sha256, text}) =>
        ({path, before:source_sha256 === undefined ? null : inputs.get(path), after:text})),
      verify:patch => obstacle ? compareWritten(patch, expected, obstacle)
        : preview.verify(patch, sources, () => expected)};
  };
  // `strict` comes from a caller who passed the originals: rows that do not fit them stop
  // before the write. Otherwise the native owner refuses them and says why.
  return async (plan, retained, strict) => {
    // Capture the guarded wire body once, including mixed edits and deletion
    // preimages. Never retry preparation against mutable caller input.
    const publication = await planBuilder.prepare(plan);
    if (publication.fresh) return {publication, unsupported:reviewPlanRequired};
    try {
      return await prepareReview(publication, retained);
    } catch (error) {
      if (strict && !(error instanceof UnsupportedReview)) throw error;
      return {publication, unsupported:error.message};
    }
  };
}