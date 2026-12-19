function installPatchReview({patchHash, publishedPathKey, originals}, reviewBudget, reviewSections) {
  const revisionKey = (env, uri, sha) => JSON.stringify([env, uri, sha]);
  let originalBytes = 0;
  registerCommandEvidence.rememberOriginal = row => {
    const s = row.value.initial;
    if (s.git_source || s.module_resolution || !s.canonical_uri || !patchHash(s.source_sha256) ||
        !Number.isSafeInteger(s.canonical_bytes) || s.canonical_bytes < 0 || s.canonical_bytes > 8388608) return;
    const key = revisionKey(s.environment_id, s.canonical_uri, s.source_sha256);
    if (s.snapshot_original_utf8 || s.readback_sha256 === s.source_sha256)
      snapshotBytes(full_read_text(row), key);
    const forget = k => {
      originalBytes -= originals.get(k).bytes;
      originals.delete(k);
    };
    if (originals.has(key)) forget(key);
    while (originals.size >= 32 || originalBytes + s.canonical_bytes > 8388608)
      forget(originals.keys().next().value);
    originals.set(key, {bytes:s.canonical_bytes, row, relative:s.cwd_relative_path, path:s.path,
      uri:s.canonical_uri, env:s.environment_id, sha:s.source_sha256});
    originalBytes += s.canonical_bytes;
  };

  Object.defineProperty(globalThis, "review_patch", {
    value: async function review_patch(patch, before = []) {
      const evidence = {patch, before};
      const native = (receipt, name, field) => {
        const {provenance} = extract_result(receipt, {
          fields:[{name:field, pointer:"/" + field}], format:"text",
        });
        if (provenance.tool?.name !== name || provenance.tool.namespace !== null)
          throw new Error("expected an unmodified native " + name + " receipt");
      };
      try {
        native(patch, "apply_patch", "operation_id");
        if (patch.success !== true || patch.historical_receipt === true || patch.changes_exact !== true ||
            !Array.isArray(patch.changes) || patch.changes.length > 32 ||
            patch.outcome !== (patch.changes.length ? "committed" : "unchanged") ||
            typeof patch.environment_id !== "string" || !patch.environment_id ||
            !Array.isArray(patch.manifest) || !Array.isArray(before) || before.length > 32)
          throw new Error("expected an exact successful patch and up to 32 before rows");
        const prior = new Map();
        for (const row of before) {
          const {initial, pages, file_complete} = row.value;
          const captured = {status:row.status, value:{initial, pages:Array.from(pages), file_complete}};
          const content = full_read_text(captured);
          let admission = "native";
          try {
            native(initial, "read_file", "source_sha256");
            for (const page of captured.value.pages) native(page, "read_tool_output", "artifact_id");
          } catch (error) {
            // A detached row can prove only its exact bytes, never native
            // origin or freshness. The committed manifest below is mandatory.
            if (!patch.manifest.some(entry => entry.path === initial.canonical_uri &&
                entry.before?.sha256 === initial.source_sha256 && entry.before.bytes === initial.canonical_bytes &&
                entry.outcome === "committed")) throw error;
            admission = "manifest_digest";
          }
          if (initial.git_source || typeof content !== "string" || !content.isWellFormed() ||
              snapshotBytes(content) !== initial.source_sha256)
            throw new Error("modified before snapshot: " + initial.path);
          const key = publishedPathKey(initial.path);
          if (initial.module_resolution || !key || prior.has(key) || initial.environment_id !== patch.environment_id)
            throw new Error("invalid, duplicate or cross-environment before snapshot");
          prior.set(key, {initial:{...initial}, content, admission});
        }
        for (const change of patch.changes) {
          const key = publishedPathKey(change.path);
          if (change.kind === "add" || prior.has(key)) continue;
          const entry = patch.manifest.find(e => e.path === change.canonical_uri);
          if (!key || entry?.before?.state !== "present") throw new Error("missing source endpoint");
          const {sha256, bytes} = entry.before;
          const id = revisionKey(patch.environment_id, entry.path, sha256);
          const found = originals.get(id);
          const content = found ? full_read_text(found.row) : snapshotBytes(id, sha256, true);
          if (typeof content !== "string" || !content.isWellFormed() || snapshotBytes(content) !== sha256)
            throw new Error("missing or changed original; supply full before rows for " + change.path);
          prior.set(key, {content, admission:found ? "cell" : "session", initial:{
            path:change.path, canonical_uri:entry.path, environment_id:patch.environment_id,
            source_sha256:sha256, canonical_bytes:bytes, readback_sha256:sha256,
          }});
        }
        const endpoints = new Map();
        for (const entry of patch.manifest) {
          if (entry.outcome === "unchanged") continue;
          if (entry.outcome !== "committed" || entry.rolled_back !== false ||
              entry.hunk_ordinals?.length !== 1 || endpoints.has(entry.path))
            throw new Error("expected distinct single-publication endpoints");
          endpoints.set(entry.path, {operation:entry.operation, role:entry.role,
            before:{...entry.before}, after:{...entry.after}});
        }
        const changes = new Map(), destinations = new Set(), absent = [];
        for (const change of patch.changes) {
          const key = publishedPathKey(change.path);
          const moving = change.move_path !== null;
          const deleting = change.kind === "delete";
          const dest = moving ? publishedPathKey(change.move_path) : key;
          if (!key || !dest || changes.has(key) || destinations.has(dest) ||
              change.outcome !== "committed" || !["add", "update", "delete"].includes(change.kind) ||
              (!deleting && !patchHash(change.write_receipt?.sha256)) ||
              (change.kind !== "add") !== prior.has(key) ||
              (moving && (change.kind !== "update" || change.destination_replaced !== false ||
                key === dest || prior.has(dest))))
            throw new Error("expected distinct endpoints, vacant move targets and original snapshots");
          if (moving || deleting) absent.push(change.path);
          if (moving) destinations.add(dest);
          changes.set(key, change);
        }
        if (changes.size + destinations.size !== endpoints.size || (absent.length && patch.environment_id !== "local"))
          throw new Error("incomplete or unsupported native change inventory");

        // Capture expectations before yielding. Never read a proposed path or
        // use a predicted postimage as evidence of what is on disk.
        const targets = Array.from(changes, ([key, change]) => ({
          key, ...change, write_receipt:{...change.write_receipt},
        }));
        const {operation_id, outcome, environment_id:environment} = patch;
        const live = targets.filter(t => t.kind !== "delete");
        const [reads, removals] = await Promise.allSettled([
          live.length ? read_files(live.map(t => t.move_path ?? t.path), {full:true}) : [],
          absent.length ? verify_paths_absent(absent) : [],
        ]);
        evidence.observations = {reads, removals};
        if (reads.status !== "fulfilled") throw reads.reason;
        if (removals.status !== "fulfilled") throw removals.reason;
        let index = 0;
        const readbacks = evidence.readbacks = targets.map(t =>
          t.kind === "delete" ? null : reads.value[index++]);
        const budget = reviewBudget(), changedBudget = reviewBudget();
        const files = targets.map((change, index) => {
          const row = readbacks[index];
          const current = row ? full_read_text(row) : "";
          const initial = row?.value.initial;
          const source = prior.get(change.key);
          const moving = change.move_path !== null;
          const uri = source?.initial.canonical_uri ?? initial.canonical_uri;
          const entry = endpoints.get(uri);
          const destination = moving ? endpoints.get(initial.canonical_uri) : entry;
          const matches = (snapshot, identity, key) => identity?.state === "present" &&
            snapshot.environment_id === environment && publishedPathKey(snapshot.path) === key &&
            snapshot.source_sha256 === identity.sha256 &&
            snapshot.canonical_bytes === identity.bytes && (snapshot.readback_sha256 === identity.sha256 ||
              (snapshot.snapshot_original_utf8 === true &&
                (snapshot.canonical_sha256 ?? snapshot.source_sha256) === identity.sha256));
          if (entry?.operation !== (moving ? "move" : change.kind) ||
              (source && change.canonical_uri != null && change.canonical_uri !== uri) ||
              (entry.role ?? null) !== (moving ? "source" : null) ||
              !(source ? matches(source.initial, entry.before, change.key) : entry.before?.state === "absent") ||
              ((moving || !row) && entry.after?.state !== "absent") ||
              (moving && (destination?.operation !== "move" || destination.role !== "destination" ||
                destination.before?.state !== "absent")) ||
              (row && ((!moving && initial.canonical_uri !== uri) ||
                !matches(initial, destination.after, publishedPathKey(change.move_path ?? change.path)) ||
                change.write_receipt.sha256 !== initial.source_sha256 ||
                change.write_receipt.bytes !== initial.canonical_bytes)))
            throw new Error("before or current source differs from the native receipt: " + change.path);
          endpoints.delete(uri);
          if (moving) endpoints.delete(initial.canonical_uri);
          const original = source?.content ?? "";
          const file = {path:change.path, kind:moving ? "move" : change.kind,
            ...(moving && {move_path:change.move_path}),
            before_sha256:source?.initial.source_sha256 ?? null,
            before_admission:source?.admission ?? null,
            readback_sha256:initial?.source_sha256 ?? null, ...reviewSections(change, original, current, budget)};
          const changed = reviewSections(change.kind !== "update" ? change : {
            ...change, unified_diff:change.changed_headers, diff_complete:!!change.changed_headers,
          }, original, current, changedBudget, true);
          if (changed.remaining) {
            file.remaining_changes = changed.remaining.length;
            file.recovery = "remaining_changes is a count. Use review_patch.sections(file) for all edits in order, or file.changed.remaining for omitted bodies only.";
          }
          if (initial?.cwd_relative_path) file.cwd_relative_path = initial.cwd_relative_path;
          file.preservation = changed.preservation ?? (changed.complete
            ? {relocated: []} : {unavailable: changed.reason ?? "incomplete change view"});
          return registerCommandEvidence.reviewView(file, "changed", changed, change.kind === "update" && changed.complete);
        });
        if (endpoints.size) throw new Error("unmatched publication endpoints");
        // Keep complete, reusable rows available without echoing entire files.
        const diagnostics = patch.diagnostics?.filter(d =>
          ["syntax_regression", "javascript_fragment_syntax", "conflict_marker", "syntax_check_skipped"].includes(d.kind));
        return registerCommandEvidence.reviewView({operation_id, outcome, environment_id:environment,
          ...(diagnostics?.length && {diagnostics}),
          ...(absent.length && {absences:removals.value}),
          complete:files.every(file => file.complete),
          changes_complete:files.every(file => file.changed.complete), files}, "readbacks", readbacks);
      } catch (cause) {
        throw Object.assign(new Error("patch review unverified; do not replay the write (operation " +
          (patch?.operation_id ?? "unknown") + "): " + (cause?.message ?? String(cause)),
          {cause}), {evidence});
      }
    },
  });
}
