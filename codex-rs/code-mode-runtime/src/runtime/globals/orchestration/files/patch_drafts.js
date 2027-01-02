// Publish a guarded plan once, and keep a recoverable draft when it was refused without effects.

// The native receipt behind a plan result.
const planReceipts = new WeakMap();

function installPatchDrafts({patchHash, apply, originals}, planBuilder, prepareReview, completePlan) {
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
    return {conflicts, unknown, adds_unverified:draft.add.length};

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
  const Comparison = Object.freeze({Compared:"compared", Skipped:"skipped", Unavailable:"unavailable"});
  const comparisons = new WeakMap();
  // The script decides something by the outcome, or shows the changes in its own way.
  const checksPatch = /\b(?:if|while)\s*\([^;{]*\b(?:ok|success|outcome|exact_postimages)\b|!\s*[\w$.[\]]*\b(?:success|ok|exact_postimages)\b|\b(?:success|ok|outcome|exact_postimages)\b\s*(?:\?|&&|\|\||[!=]==?)|\brequire_checks\s*\([^;]*\b(?:success|exact_postimages)\b/;
  const showsReview = /\breview\b/;
  // One result for every plan. It also answers like the native receipt, which older scripts expect.
  const planResult = (patch, compared, shown) => {
    const {review, exact_postimages} = compared;
    const result = {success:patch.success === true, outcome:patch.outcome, exact_postimages, patch, review};
    for (const [name, value] of Object.entries(patch))
      if (!Object.hasOwn(result, name)) Object.defineProperty(result, name, {value, writable:true, configurable:true});
    planReceipts.set(result, patch);
    comparisons.set(result, compared).set(patch, compared);
    const source = globalThis.__codex_cell_source() ?? "";
    if (patch.success !== true) {
      printing.display(result, () => renderRefusedPlan(patch));
      if (checksPatch.test(source)) return result;
      // A later call with effects would build on an edit that is not there.
      globalThis.__codex_hold_effects("apply_patch was refused: " + (review.reason ?? patch.outcome));
    } else {
      printing.display(result, exact_postimages || metLaterChange(patch)
        ? () => renderPlanResult({patch, review, exact_postimages, ...shown}) : () => patch);
      if (showsReview.test(source)) return result;
    }
    printing.expect(result, [patch, review, ...review.files], patch.success === true && exact_postimages === true);
    return result;
  };
  // Files that this cell read and did not edit, if they are no longer what it read.
  const changedDependencies = async dependencies => {
    const check = resolveNativeTool("inspect_files", "freshness");
    if (!dependencies.length || typeof check !== "function") return [];
    try {
      const {results} = await check({operation:"freshness", arguments:{checks:dependencies.slice(0, 32)}});
      return results.filter(row => row.status === statuses.FreshnessStatus.Changed).map(row => row.path);
    } catch { return []; }
  };
  Object.defineProperty(globalThis, "apply_patch_plan", {
    value: async function apply_patch_plan(options, before = undefined) {
      const {plan, rows, adjusted, dependencies} = await completePlan(options, before);
      const {publication, verify, changes, unsupported} = await prepareReview(plan, rows, before !== undefined);
      const patch = await publish(publication);
      if (patch.success !== true)
        return planResult(patch, {status:Comparison.Skipped, review:refusedReview(patch), exact_postimages:false});
      const compared = metLaterChange(patch)
        ? {status:Comparison.Skipped, review:incompleteReview(patch, mergedReviewReason), exact_postimages:false}
        : verify ? {status:Comparison.Compared, ...await verify(patch)}
        : {status:Comparison.Skipped, review:incompleteReview(patch, unsupported), exact_postimages:false};
      const changed_since_read = await changedDependencies(dependencies);
      const result = planResult(patch, compared, {adjusted, changed_since_read, changes});
      if (changed_since_read.length) result.changed_since_read = changed_since_read;
      return result;
    },
  });
  Object.defineProperty(globalThis.apply_patch_plan, "review", {
    value: function review(patch) {
      const compared = comparisons.get(patch);
      return compared ? {...compared} : {status:Comparison.Unavailable};
    },
  });
  // Scratch ownership and compensation bind their own write receipts before
  // any fallible follow-up. Do not interpose a full text read on those paths.
  return async options => publish(await planBuilder.prepare(options));
}
