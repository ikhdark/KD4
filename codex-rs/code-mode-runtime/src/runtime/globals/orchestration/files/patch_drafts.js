// Publish a guarded plan once, and keep a recoverable draft when it was refused without effects.
const pendingAddGuidance = "If absence must be checked, await verify_paths_absent(paths) for 1–32 local draft.add paths at a time; do not infer absence from a failed read. This does not refresh guards or authorize a retry.";

function installPatchDrafts({patchHash, apply, originals}, planBuilder, prepareReview) {
  // Hooks can rewrite the patch, including the path at a given ordinal.
  // Require the native request comparison or an independently bound URI.
  // Later chained guards describe in-memory results, not disk.
  const draftConflicts = (patch, draft, updateOrdinals) => {
    const conflicts = [], unknown = [];
    const paths = new Map();
    for (const kind of ["guard", "update", "replace", "remove"]) {
      for (const [index, edit] of draft[kind].entries()) {
        const [path, expected] = edit;
        const rows = paths.get(path) ?? [];
        rows.push({kind, index, expected, hunk:updateOrdinals.get(edit)});
        paths.set(path, rows);
      }
    }
    for (const [path, rows] of paths) {
      const hunk = rows.find(r => r.hunk !== undefined)?.hunk;
      const uris = new Set();
      for (const item of originals.values()) {
        if ((item.path === path || item.relative === path) &&
            rows.some(r => r.expected === item.sha)) uris.add(item.uri);
      }
      const sameSource = uri => uris.size === 1 && uris.has(uri);
      const update = (hunk && patch.manifest?.find(entry =>
        entry.operation === PatchChangeKind.Update && entry.outcome === PatchOutcome.Failed && entry.rolled_back === false &&
        entry.hunk_ordinal === hunk && entry.hunk_ordinals?.[0] === hunk &&
        (patch.patch_input_unchanged === true || sameSource(entry.path)) &&
        entry.before?.state === EndpointState.Present && entry.after?.state === EndpointState.Present &&
        patchHash(entry.before.sha256) && entry.after.sha256 === entry.before.sha256)?.before.sha256)
        ?? patch.diagnostics?.find(d =>
          d.edits_result_of_hunk == null && sameSource(d.canonical_path) &&
          (hunk === undefined || d.hunk_ordinal === hunk) &&
          patchHash(d.current_content_sha256))?.current_content_sha256;
      // File guards include implicit removal guards. Require the submitted
      // pair, not just the same digest, filename or guard position. Neither
      // prepared candidates nor a truncated excerpt establishes disk bytes.
      const guards = patch.tool_failure?.details?.revision_guard_conflicts?.conflicts;
      const observations = new Set(update ? [update] : []);
      const stale = new Set();
      if (Array.isArray(guards)) for (const guard of guards) {
        if (guard?.prepared_preimage !== false || guard.submitted_path !== path ||
            (patch.patch_input_unchanged !== true && !sameSource(guard.canonical_path)) ||
            !rows.some(r => (r.kind === "guard" || r.kind === "remove") &&
              r.expected === guard.expected_source_sha256)) continue;
        const current = guard.observed;
        if (current?.state === EndpointState.Absent) observations.add(null);
        else if (current?.state === EndpointState.Present && patchHash(current.sha256) &&
            current.sha256 !== guard.expected_source_sha256) observations.add(current.sha256);
        else continue;
        stale.add(guard.expected_source_sha256);
      }
      // Different observations of one path can straddle an external write.
      if (observations.size !== 1) { unknown.push(path); continue; }
      const [observed] = observations;
      const changed = rows.filter(r => (r.hunk === undefined || r.hunk === hunk) &&
        r.expected !== observed && (update || (r.hunk === undefined && stale.has(r.expected))));
      if (changed.length) conflicts.push({path, rows:changed.map(r => [r.kind, r.index]), observed,
        ...(observed === null && {observed_state:EndpointState.Absent})});
      else unknown.push(path);
    }
    return {conflicts, unknown, adds_unverified:draft.add.length,
      ...(draft.add.length && {add_guidance: pendingAddGuidance})};
  };

  const retainRefusal = (patch, draft, updateOrdinals) => {
    // Publish a recoverable draft only on a confirmed no-effect refusal.
    // Never reacquire a fresh guard or replay an operation on the caller's behalf.
    if (patch.success !== false || patch.outcome !== PatchOutcome.Failed || patch.historical_receipt === true ||
        patch.changes_exact !== true || !Array.isArray(patch.changes) || patch.changes.length ||
        patch.tool_failure?.effects !== ToolEffectsState.None) return patch;
    try {
      const key = "patch_plan:" + patch.operation_id;
      if (!patch.operation_id || load(key) !== undefined)
        return {...patch, draft_error: "missing or reused operation key; no draft stored"};
      const reconciliation = draftConflicts(patch, draft, updateOrdinals);
      store(key, draft);
      return {...patch, draft_key: key, reconciliation};
    } catch (error) {
      return {...patch, draft_error: error?.message ?? String(error)};
    }
  };

  const publish = async ({body, draft, updateOrdinals}) => retainRefusal(await apply(body), draft, updateOrdinals);
  // Even hidden fields would change native receipt identity. Keep the
  // comparison tied to this exact object in the publishing cell only.
  const Comparison = Object.freeze({Compared:"compared", Skipped:"skipped", Unavailable:"unavailable"});
  const automaticReviews = new WeakMap();
  Object.defineProperty(globalThis, "apply_patch_plan", {
    value: async function apply_patch_plan(options, before = undefined) {
      const automatic = arguments.length === 1;
      const {publication, verify} = await prepareReview(options, before, automatic);
      const patch = await publish(publication);
      if (automatic) {
        const result = metLaterChange(patch)
          ? {status:Comparison.Skipped, review:incompleteReview(patch, mergedReviewReason), exact_postimages:false}
          : verify && patch.success === true
          ? {status:Comparison.Compared, ...await verify(patch)}
          : {status:Comparison.Skipped};
        automaticReviews.set(patch, result);
        return patch;
      }
      if (patch.success !== true) return {patch, review:refusedReview(patch), exact_postimages:false};
      return {patch, ...await verify(patch)};
    },
  });
  Object.defineProperty(globalThis.apply_patch_plan, "review", {
    value: function review(patch) {
      const result = automaticReviews.get(patch);
      if (result?.status === Comparison.Compared)
        registerCommandEvidence.nativeReceipt(patch, "apply_patch", "operation_id");
      return result ? {...result} : {status:Comparison.Unavailable};
    },
  });
  // Scratch ownership and compensation bind their own write receipts before
  // any fallible follow-up. Do not interpose a full text read on those paths.
  return async options => publish(await planBuilder.prepare(options));
}
