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

  const acquirePatchSources = async paths => {
    const sources = new Map();
    const observed = await Promise.allSettled(paths.map(path =>
      capability("inspect_files")({operation: "checksum", arguments: {path}})));
    for (const [i, row] of observed.entries()) {
      const source = row.value;
      if (row.status !== BatchStatus.Fulfilled || !patchHash(source?.sha256) ||
          !patchPath(source.path) || publishedPathKey(source.path) === undefined)
        throw Object.assign(new Error("source checksum unavailable; no edit attempted"), {evidence: observed});
      sources.set(paths[i], source);
    }
    return sources;
  };

  // The committed change inventory uses resolved native paths. Do not infer a
  // base for a relative path, match suffixes, case-fold names, or follow aliases.
  const publishedPathKey = path => {
    if (!patchPath(path) || !path.isWellFormed()) return undefined;
    const normalized = path.replaceAll("\\", "/");
    const drive = /^[a-z]:\//i.test(normalized), unc = path.startsWith("\\\\");
    if (!drive && !unc) return undefined;
    const parts = normalized.slice(drive ? 3 : 2).split("/");
    if ((unc && (parts.length < 3 || parts[0] === "?")) ||
        parts.some(part => !part || part === "." || part === "..")) return undefined;
    return drive ? normalized[0].toUpperCase() + normalized.slice(1) : normalized;
  };

  // Keep bounded row references here and exact historical bytes in the host.
  const originals = new Map();
  const common = {
    owned, nativeCall, patchPath, patchHash, fileOptions, apply, exactTextAdd,
    acquirePatchSources, publishedPathKey, originals,
  };
  const planBuilder = installPatchPlans(common);
  const prepareReview = installPatchPreview(common, planBuilder);
  common.publishPlan = installPatchDrafts(common, planBuilder, prepareReview);
  const raw = installFileBytes(common);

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
  installRestoredFiles(common);
})();
