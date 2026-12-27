// Wire the shared file workflow owners to admitted native tools.
(() => {
  // Bounded workflows over the existing admitted dispatch and delivery paths.
  const owned = (implementation, name) => Object.defineProperty({
    [name](...args) {
      const helper = observeHelper?.("helper");
      const result = implementation(helper, ...args);
      observeHelper?.("helper_bind", helper, result);
      return result;
    },
  }[name], "length", {value: implementation.length - 1});
  const nativeCall = (helper, branch, action) => {
    if (helper === undefined) return action();
    const previous = observeHelper("helper_enter", helper, branch);
    try { return action(); }
    finally { observeHelper("helper_leave", helper, previous); }
  };

  const patchPath = p => typeof p === "string" && p.length > 0 &&
    p.trim() === p && !/[\r\n\0]/.test(p);
  const patchHash = h => typeof h === "string" && /^[a-f0-9]{64}$/.test(h);
  const patchLimit = 64;
  const fileOptions = (name, options, allowed) => {
    if (!options || typeof options !== "object" || Array.isArray(options) ||
        Reflect.ownKeys(options).some(key => !allowed.includes(key)))
      throw new TypeError(`${name} expects only these options: ${allowed.join(", ")}`);
    return options;
  };
  const apply = body => capability("apply_patch")("*** Begin Patch\n" + body + "*** End Patch");
  const exactTextAdd = (path, content) => {
    if (!content.isWellFormed()) throw new TypeError("expected well-formed UTF-8 text");
    return "*** Add File: " + path + "\n@@ codex-text " + JSON.stringify(content) + "\n";
  };

  const checksum = (path, if_sha256) => capability("inspect_files")({
    operation: "checksum", arguments: {path, ...(if_sha256 === undefined ? {} : {if_sha256})},
  });
  const acquirePatchSources = async paths => {
    const sources = new Map();
    const observed = await Promise.allSettled(paths.map(path => checksum(path)));
    for (const [i, row] of observed.entries()) {
      const source = row.value;
      if (row.status !== BatchStatus.Fulfilled || !patchHash(source?.sha256) ||
          !patchPath(source.path) || publishedPathKey(source.path) === undefined ||
          typeof source.environment_id !== "string" ||
          source.environment_id !== observed[0]?.value?.environment_id)
        throw Object.assign(new Error("source checksum unavailable; no edit attempted"), {evidence: observed});
      sources.set(paths[i], source);
    }
    return sources;
  };

  // The committed change inventory uses resolved native paths. Do not infer a
  // base for a relative path, match suffixes, case-fold names, or follow aliases.
  const publishedPathKey = path => {
    if (!patchPath(path) || !path.isWellFormed()) return undefined;
    const windows = /^[a-z]:[/\\]/i.test(path) || path.startsWith("\\\\");
    const normalized = windows ? path.replaceAll("\\", "/") : path;
    const drive = windows && /^[a-z]:\//i.test(normalized);
    const unc = windows && normalized.startsWith("//");
    if (!windows && (!normalized.startsWith("/") || normalized.startsWith("//"))) return undefined;
    const parts = normalized.slice(drive ? 3 : unc ? 2 : 1).split("/");
    if ((unc && (parts.length < 3 || parts[0] === "?")) ||
        parts.some(part => !part || part === "." || part === "..")) return undefined;
    return drive ? normalized[0].toUpperCase() + normalized.slice(1) : normalized;
  };

  // Keep bounded row references here and exact historical bytes in the host.
  const originals = new Map();
  const common = {
    owned, nativeCall, patchPath, patchHash, patchLimit, fileOptions, apply, exactTextAdd,
    checksum, acquirePatchSources, publishedPathKey, originals,
  };
  const planBuilder = installPatchPlans(common);
  const prepareReview = installPatchPreview(common, planBuilder);
  common.publishPlan = installPatchDrafts(common, planBuilder, prepareReview);
  const raw = installFileBytes(common);

  Object.defineProperty(globalThis, "hash_files", {
    value: async function hash_files(paths) {
      const requested = Array.isArray(paths) && Array.from(paths);
      if (!requested || !requested.length || requested.length > 64 || !requested.every(patchPath))
        throw new TypeError("expected 1–64 file paths");
      const sources = await acquirePatchSources([...new Set(requested)]);
      return requested.map(path => ({ path, receipt: sources.get(path) }));
    },
  });

  const hunks = createHunkViews();
  installDiffHistory(common, hunks);
  const reviewSections = installPatchHunks(hunks);
  // Inverses consume a private publication claim, never a replayable draft.
  const applyInverse = async (options, claims) => {
    const {body} = await planBuilder.prepare(options, undefined, claims);
    return apply(body);
  };
  installScratchFiles(common, applyInverse);
  installPatchReview(common, hunks.reviewBudget, reviewSections);
  installReviewPagination(hunks.reviewBudget);
  installVerifiedFiles(common, raw);
  installCompensatedReplace(common, raw, applyInverse);
  installStreamSave(raw);
  installJsonFiles(common);
})();
