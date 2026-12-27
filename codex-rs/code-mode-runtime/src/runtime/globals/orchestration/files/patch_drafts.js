// Stage guarded drafts, publish once, and preserve the native receipt for raw callers.
const draftKeyExpected = "expected a new draft key";
const draftKeyTaken = "draft key already taken";
const pendingAddGuidance = "If absence must be checked, await verify_paths_absent(paths) for 1–32 local draft.add paths at a time; do not infer absence from a failed read. This does not refresh guards or authorize a retry.";

function installPatchDrafts({fileOptions, patchHash, apply, originals}, planBuilder, prepareReview) {
  Object.defineProperty(globalThis, "stage_patch_plan", {
    value: async function stage_patch_plan(key, options, priorKey) {
      if (typeof key !== "string" || !key || load(key) !== undefined)
        throw new TypeError(draftKeyExpected);
      let plan;
      if (priorKey === undefined) {
        plan = (await planBuilder.prepare(options)).draft;
      } else {
        const kinds = ["guard", "update", "replace", "add", "remove"];
        const prior = fileOptions("prior draft", load(priorKey), kinds);
        const additions = fileOptions("patch draft", options, kinds);
        const combined = {};
        let count = 0;
        for (const kind of kinds) {
          const rows = additions[kind] === undefined ? [] : additions[kind];
          if (!Array.isArray(rows) || !Array.isArray(prior[kind]) || prior[kind].some(row => !Array.isArray(row)))
            throw new TypeError("expected patch arrays and a complete guarded prior draft");
          if (kind !== "guard") count += rows.length;
          combined[kind] = prior[kind].concat(rows);
        }
        if (!count) throw new TypeError("expected at least one appended edit");
        plan = (await planBuilder.prepare(combined)).draft;
      }
      if (load(key) !== undefined) throw new Error(draftKeyTaken);
      store(key, plan);
      const claims = Object.create(null);
      for (const kind of ["update","replace","add","remove"]) {
        for (const [path,hash,start,end] of plan[kind])
          (claims[path] ??= []).push({kind, base:kind==="add"?null:hash,
            range:kind==="update"?[start,end]:null});
      }
      let notice = {};
      const ledger = resolveNativeTool("workspace_ledger");
      if (ledger) {
        try {
          const advisory = await ledger({claims});
          if (advisory.workspace_activity) notice.workspace_activity = advisory.workspace_activity;
        } catch { notice.claim_unavailable = true; }
      }
      return {draft_key:key, published:false, ...notice,
        rows:Object.fromEntries(Object.entries(plan).map(([kind, rows]) => [kind, rows.length]))};
    },
  });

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
        if (item.env === patch.environment_id && (item.path === path || item.relative === path) &&
            rows.some(r => r.expected === item.sha)) uris.add(item.uri);
      }
      const sameSource = uri => uris.size === 1 && uris.has(uri);
      const observed = (hunk && patch.manifest?.find(entry =>
        entry.operation === PatchChangeKind.Update && entry.outcome === PatchOutcome.Failed && entry.rolled_back === false &&
        entry.hunk_ordinal === hunk && entry.hunk_ordinals?.[0] === hunk &&
        (patch.patch_input_unchanged === true || sameSource(entry.path)) &&
        entry.before?.state === EndpointState.Present && entry.after?.state === EndpointState.Present &&
        patchHash(entry.before.sha256) && entry.after.sha256 === entry.before.sha256)?.before.sha256)
        ?? patch.diagnostics?.find(d =>
          d.edits_result_of_hunk == null && sameSource(d.canonical_path) &&
          (hunk === undefined || d.hunk_ordinal === hunk) &&
          patchHash(d.current_content_sha256))?.current_content_sha256;
      if (!observed) { unknown.push(path); continue; }
      const changed = rows.filter(r => (r.hunk === undefined || r.hunk === hunk) && r.expected !== observed);
      if (changed.length) conflicts.push({path, rows:changed.map(r => [r.kind, r.index]), observed});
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

  const publish = async ({body, draft, updateOrdinals}) => {
    const patch = retainRefusal(await apply(body), draft, updateOrdinals);
    registerCommandEvidence.rememberOwnEdits(patch);
    return patch;
  };
  // Even hidden properties would invalidate native receipt comparison. Keep the
  // completed observation tied to that exact object, never to a later read.
  const automaticReviews = new WeakMap();
  Object.defineProperty(globalThis, "apply_patch_plan", {
    value: async function apply_patch_plan(options, before = undefined) {
      const automatic = arguments.length === 1;
      const {publication, verify} = await prepareReview(options, before, automatic);
      const patch = await publish(publication);
      if (!verify || (automatic && patch.success !== true)) return patch;
      if (patch.success !== true) return {patch, review:refusedReview(patch), exact_postimages:false};
      const result = await verify(patch);
      if (!automatic) return {patch, ...result};
      automaticReviews.set(patch, result);
      return patch;
    },
  });
  Object.defineProperty(globalThis.apply_patch_plan, "review", {
    value:patch => automaticReviews.get(patch),
  });
  // Scratch ownership and compensation bind their own write receipts before
  // any fallible follow-up. Do not interpose a full text read on those paths.
  return async options => publish(await planBuilder.prepare(options));
}
