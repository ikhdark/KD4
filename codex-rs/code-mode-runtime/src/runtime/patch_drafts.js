function installPatchDrafts({fileOptions, patchHash, apply, originals}, planBuilder) {
  Object.defineProperty(globalThis, "stage_patch_plan", {
    value: async function stage_patch_plan(key, options, priorKey) {
      if (typeof key !== "string" || !key || load(key) !== undefined)
        throw new TypeError("expected a new draft key");
      const {draft} = await planBuilder.prepare(options);
      let plan = draft;
      if (priorKey !== undefined) {
        const prior = fileOptions("prior draft", load(priorKey), Object.keys(draft));
        const combined = {};
        for (const [kind, rows] of Object.entries(draft)) {
          if (!Array.isArray(prior[kind]) || prior[kind].some(row => !Array.isArray(row)))
            throw new TypeError("expected a complete guarded prior draft");
          combined[kind] = prior[kind].concat(rows);
        }
        plan = (await planBuilder.prepare(combined)).draft;
      }
      if (load(key) !== undefined) throw new Error("draft key already taken");
      store(key, plan);
      const claims = Object.create(null);
      for (const kind of ["update","replace","add","remove"]) {
        for (const [path,hash,start,end] of plan[kind])
          (claims[path] ??= []).push({kind, base:kind==="add"?null:hash,
            range:kind==="update"?[start,end]:null});
      }
      let notice = {};
      if (resolve_tool("workspace_ledger")) {
        try {
          const advisory = await tools.workspace_ledger({claims});
          if (advisory.workspace_activity) notice.workspace_activity = advisory.workspace_activity;
        } catch { notice.claim_unavailable = true; }
      }
      return {draft_key:key, published:false, ...notice,
        rows:Object.fromEntries(Object.entries(plan).map(([kind, rows]) => [kind, rows.length]))};
    },
  });

  // No extra reads on rejection. A diagnostic can identify one conflicting
  // revision, not certify other paths or grant permission to publish them.
  const draftConflicts = (patch, draft) => {
    const conflicts = [], unknown = [];
    const paths = new Map();
    for (const kind of ["guard", "update", "replace", "remove"]) {
      for (const [index, [path, expected]] of draft[kind].entries()) {
        const rows = paths.get(path) ?? [];
        rows.push({kind, index, expected});
        paths.set(path, rows);
      }
    }
    for (const [path, rows] of paths) {
      const uris = new Set();
      for (const item of originals.values()) {
        if (item.env === patch.environment_id && (item.request === path || item.path === path) &&
            rows.some(r => r.expected === item.sha)) uris.add(item.uri);
      }
      const conflict = uris.size === 1 && patch.diagnostics?.find(d =>
        d.edits_result_of_hunk == null && uris.has(d.canonical_path) &&
        patchHash(d.current_content_sha256));
      if (!conflict) { unknown.push(path); continue; }
      const changed = rows.filter(r => r.expected !== conflict.current_content_sha256);
      if (changed.length) conflicts.push({path, rows:changed.map(r => [r.kind, r.index]),
        observed:conflict.current_content_sha256});
      else unknown.push(path);
    }
    return {conflicts, unknown, adds_unverified:draft.add.length};
  };

  Object.defineProperty(globalThis, "apply_patch_plan", {
    value: async function apply_patch_plan(options) {
      const {body, draft} = await planBuilder.prepare(options);
      const patch = await apply(body);
      // Publish a recoverable draft only on a confirmed no-effect refusal.
      // Never reacquire a fresh guard or replay an operation on the caller's behalf.
      if (patch.success !== false || patch.outcome !== "failed" ||
          patch.changes_exact !== true || !Array.isArray(patch.changes) || patch.changes.length ||
          patch.tool_failure?.effects !== "none") return patch;
      try {
        const key = "patch_plan:" + patch.operation_id;
        if (!patch.operation_id || load(key) !== undefined)
          return {...patch, draft_error: "missing or reused operation key; no draft stored"};
        const reconciliation = draftConflicts(patch, draft);
        store(key, draft);
        return {...patch, draft_key: key, reconciliation};
      } catch (error) {
        return {...patch, draft_error: error?.message ?? String(error)};
      }
    },
  });
}
