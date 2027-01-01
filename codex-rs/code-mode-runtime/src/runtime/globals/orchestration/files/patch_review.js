// Verify committed endpoints and select a bounded review from their actual snapshots.
const mergedReviewReason = "A file had changed after the revision in the plan, so it cannot equal the planned text. The patch succeeded: read note and later_change in patch.diagnostics, and do not repeat it.";
function metLaterChange(patch) {
  return patch.success === true && Array.isArray(patch.diagnostics) &&
    patch.diagnostics.some(d => d?.kind === statuses.MergedWithLaterChange);
}
function refusedReview(patch) {
  const detail = patch.text ?? patch.tool_failure?.message ?? "apply_patch gave no reason";
  return incompleteReview(patch, String(detail).split("\n", 1)[0]);
}
// The documented review shape for a publication that did not happen as planned. It covers
// nothing, so every coverage flag is false; the receipt stays the authority on effects.
function incompleteReview(patch, reason) {
  return registerCommandEvidence.reviewView({
    operation_id:patch.operation_id, outcome:patch.outcome,
    reason:reason.length > 600 ? reason.slice(0, 600).toWellFormed() + "…" : reason,
    complete:false, changes_complete:false, changes_recoverable:false, files:[],
  }, "readbacks", []);
}

function installPatchReview({patchHash, publishedPathKey, originals}, reviewBudget, reviewSections) {
  const omittedChanges = "remaining_changes counts edits omitted from the change preview. For all edit bodies review_patch.sections(file) returns the array.";
  const missingContext = "Context headers omitted. Inspect before rows and review.readbacks.";
  const missingEdits = "No complete edit view. Inspect before rows and review.readbacks.";
  let originalBytes = 0;
  // Display hint only. Acquisition/cache admission is not neighborhood coverage.
  const shown = new Map();
  registerCommandEvidence.rememberWindows = (row, windows) => {
    const s = row.value.initial;
    if (!s.canonical_uri || s.git_source || s.module_resolution || !patchHash(s.source_sha256) ||
        snapshotBytes(full_read_text(row)) !== s.source_sha256) return;
    const key = fileRevisionKey(s.canonical_uri, s.source_sha256);
    if (!shown.has(key) && shown.size >= 32) shown.delete(shown.keys().next().value);
    shown.set(key, (shown.get(key) ?? []).concat(windows.slice(-128).map(({start,end}) => [start,end])).slice(-128));
  };
  registerCommandEvidence.rememberOriginal = row => {
    const s = row.value.initial;
    if (s.git_source || s.module_resolution || !s.canonical_uri || !patchHash(s.source_sha256) ||
        !Number.isSafeInteger(s.canonical_bytes) || s.canonical_bytes < 0 || s.canonical_bytes > 8388608) return;
    const key = fileRevisionKey(s.canonical_uri, s.source_sha256);
    if (hasOriginalUtf8(s, s.source_sha256))
      snapshotBytes(full_read_text(row), key);
    const forget = k => {
      originalBytes -= originals.get(k).bytes;
      originals.delete(k);
    };
    if (originals.has(key)) forget(key);
    while (originals.size >= 32 || originalBytes + s.canonical_bytes > 8388608)
      forget(originals.keys().next().value);
    originals.set(key, {bytes:s.canonical_bytes, row, relative:s.cwd_relative_path, path:s.path,
      uri:s.canonical_uri, sha:s.source_sha256});
    originalBytes += s.canonical_bytes;
  };

  Object.defineProperty(globalThis, "review_patch", {
    value: async function review_patch(patch, before = []) {
      patch = planReceipts.get(patch) ?? patch;
      const evidence = {patch, before};
      const native = registerCommandEvidence.nativeReceipt;
      try {
        native(patch, "apply_patch", "operation_id");
        if (patch.success !== true || patch.historical_receipt === true || patch.changes_exact !== true ||
            !Array.isArray(patch.changes) || patch.changes.length > patchReviewLimit ||
            patch.outcome !== (patch.changes.length ? PatchOutcome.Committed : PatchOutcome.Unchanged) ||
            !Array.isArray(patch.manifest) || !Array.isArray(before) || before.length > patchReviewLimit)
          throw new Error("expected an exact successful patch and up to " + patchReviewLimit + " before rows");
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
                entry.outcome === PatchOutcome.Committed)) throw error;
            admission = "manifest_digest";
          }
          if (initial.git_source || typeof content !== "string" || !content.isWellFormed() ||
              snapshotBytes(content) !== initial.source_sha256)
            throw new Error("modified before snapshot: " + initial.path);
          const key = publishedPathKey(initial.path);
          if (initial.module_resolution || !key || prior.has(key))
            throw new Error("invalid or duplicate before snapshot");
          prior.set(key, {initial:{...initial}, content, admission});
        }
        for (const change of patch.changes) {
          const key = publishedPathKey(change.path);
          if (change.kind === PatchChangeKind.Add || prior.has(key)) continue;
          const entry = patch.manifest.find(e => e.path === change.canonical_uri);
          if (!key || entry?.before?.state !== EndpointState.Present) throw new Error("missing source endpoint");
          const {sha256, bytes} = entry.before;
          const id = fileRevisionKey(entry.path, sha256);
          const found = originals.get(id);
          const content = found ? full_read_text(found.row) : snapshotBytes(id, sha256, true);
          if (typeof content !== "string" || !content.isWellFormed() || snapshotBytes(content) !== sha256)
            throw new Error("missing or changed original; supply full before rows for " + change.path);
          prior.set(key, {content, admission:found ? "cell" : "session", initial:{
            path:change.path, canonical_uri:entry.path,
            source_sha256:sha256, canonical_bytes:bytes, readback_sha256:sha256,
          }});
        }
        const endpoints = new Map();
        for (const entry of patch.manifest) {
          if (entry.outcome === PatchOutcome.Unchanged) continue;
          if (entry.outcome !== PatchOutcome.Committed || entry.rolled_back !== false ||
              entry.hunk_ordinals?.length !== 1 || endpoints.has(entry.path))
            throw new Error("expected distinct single-publication endpoints");
          endpoints.set(entry.path, {operation:entry.operation, role:entry.role,
            before:{...entry.before}, after:{...entry.after}});
        }
        const changes = new Map(), destinations = new Set(), absent = [];
        for (const change of patch.changes) {
          const key = publishedPathKey(change.path);
          const moving = change.move_path !== null;
          const deleting = change.kind === PatchChangeKind.Delete;
          const dest = moving ? publishedPathKey(change.move_path) : key;
          if (!key || !dest || changes.has(key) || destinations.has(dest) ||
              change.outcome !== PatchOutcome.Committed || !patchChangeKinds.includes(change.kind) ||
              (!deleting && !patchHash(change.write_receipt?.sha256)) ||
              (change.kind !== PatchChangeKind.Add) !== prior.has(key) ||
              (moving && (change.kind !== PatchChangeKind.Update || change.destination_replaced !== false ||
                key === dest || prior.has(dest))))
            throw new Error("expected distinct endpoints, vacant move targets and original snapshots");
          if (moving || deleting) absent.push(change.path);
          if (moving) destinations.add(dest);
          changes.set(key, change);
        }
        if (changes.size + destinations.size !== endpoints.size)
          throw new Error("incomplete native change inventory");

        // Capture expectations before yielding. Never read a proposed path or
        // use a predicted postimage as evidence of what is on disk.
        const targets = Array.from(changes, ([key, change]) => ({
          key, ...change, write_receipt:{...change.write_receipt},
        }));
        const {operation_id, outcome} = patch;
        const live = targets.filter(t => t.kind !== PatchChangeKind.Delete);
        const [reads, removals] = await Promise.allSettled([
          live.length ? readFilesQuietly(live.map(t => t.move_path ?? t.path)) : [],
          absent.length ? provenAbsent(absent) : [],
        ]);
        evidence.observations = {reads, removals};
        if (reads.status !== BatchStatus.Fulfilled) throw reads.reason;
        let index = 0;
        const readbacks = evidence.readbacks = targets.map(t =>
          t.kind === PatchChangeKind.Delete ? null : reads.value[index++]);
        if (removals.status !== BatchStatus.Fulfilled) throw removals.reason;
        const budget = reviewBudget(), changedBudget = reviewBudget();
        const views = targets.map((change, index) => {
          const row = readbacks[index];
          const current = row ? full_read_text(row) : "";
          const initial = row?.value.initial;
          const source = prior.get(change.key);
          const moving = change.move_path !== null;
          const uri = source?.initial.canonical_uri ?? initial.canonical_uri;
          const entry = endpoints.get(uri);
          const destination = moving ? endpoints.get(initial.canonical_uri) : entry;
          const matches = (snapshot, identity, key) => identity?.state === EndpointState.Present &&
            publishedPathKey(snapshot.path) === key &&
            snapshot.source_sha256 === identity.sha256 &&
            snapshot.canonical_bytes === identity.bytes && hasOriginalUtf8(snapshot, identity.sha256);
          if (entry?.operation !== (moving ? "move" : change.kind) ||
              (source && change.canonical_uri != null && change.canonical_uri !== uri) ||
              (entry.role ?? null) !== (moving ? "source" : null) ||
              !(source ? matches(source.initial, entry.before, change.key) : entry.before?.state === EndpointState.Absent) ||
              ((moving || !row) && entry.after?.state !== EndpointState.Absent) ||
              (moving && (destination?.operation !== "move" || destination.role !== "destination" ||
                destination.before?.state !== EndpointState.Absent)) ||
              (row && ((!moving && initial.canonical_uri !== uri) ||
                !matches(initial, destination.after, publishedPathKey(change.move_path ?? change.path)) ||
                change.write_receipt.sha256 !== initial.source_sha256 ||
                change.write_receipt.bytes !== initial.canonical_bytes)))
            throw new Error("before or current source differs from the native receipt: " + change.path);
          endpoints.delete(uri);
          if (moving) endpoints.delete(initial.canonical_uri);
          const original = source?.content ?? "";
          const updating = change.kind === PatchChangeKind.Update;
          const changed = reviewSections(!updating ? change : {
            ...change, unified_diff:change.changed_headers, diff_complete:!!change.changed_headers,
          }, original, current, changedBudget, true);
          // An added or deleted file has no unchanged context: its context view is its change
          // view. Building it twice let the context budget hide a body that was available.
          const {complete, omitted, reason, sections} = changed;
          const context = updating ? reviewSections(change, original, current, budget)
            : {complete, omitted, ...(reason && {reason}), sections};
          const file = {path:change.path, kind:moving ? "move" : change.kind,
            ...(moving && {move_path:change.move_path}),
            before_sha256:source?.initial.source_sha256 ?? null,
            before_admission:source?.admission ?? null,
            readback_sha256:initial?.source_sha256 ?? null, ...context, has_more:false};
          if (changed.remaining) file.remaining_changes = changed.remaining.length;
          if (initial?.cwd_relative_path) file.cwd_relative_path = initial.cwd_relative_path;
          file.preservation = changed.preservation ?? (changed.complete
            ? {relocated: []} : {unavailable: changed.reason ?? "incomplete change view"});
          const ranges = shown.get(fileRevisionKey(uri, file.before_sha256));
          const covered = ranges && file.sections.every(({before}) => before.count > 0 &&
            ranges.some(([start,end]) => start <= before.start && end >= before.start + before.count - 1));
          const showContext = file.complete && (!covered || file.preservation.unavailable ||
            file.preservation.relocated?.length || !changed.complete);
          if (updating && !file.complete && file.omitted) file.context_recovery = missingContext;
          if (!file.complete && changed.reason) file.recovery = missingEdits;
          else if (showContext && changed.remaining) file.recovery = omittedChanges;
          return {file, changed, compact:updating && !showContext && changed.complete};
        });
        if (endpoints.size) throw new Error("unmatched publication endpoints");
        // Only spend unused preview allowance after both raw views are final.
        // Pagination must never change another file's coverage or review flags.
        const files = views.map(({file, changed, compact}) => {
          // Keep the evidence identity in the hidden view. Bind the display only
          // once that view is final so intact reviews still round-trip through store.
          file.changes_recoverable = !!(file.complete || changed.complete || changed.remaining);
          if (file.changes_recoverable) changed.coverage_sha256 = reviewIdentity(file, changed);
          if (changed.remaining) registerCommandEvidence.boundReviewDisplay(changed);
          const paged = !file.complete && !!changed.remaining;
          if (paged) startReviewPages(file, changed, changedBudget, reviewBudget);
          return registerCommandEvidence.reviewView(file, "changed", changed, compact || paged);
        });
        // Keep complete, reusable rows available without echoing entire files.
        const diagnostics = patch.diagnostics?.filter(d =>
          ["syntax_regression", "javascript_fragment_syntax", "conflict_marker", "syntax_check_skipped",
            "reedit_preflight", "dependency_coverage_incomplete"].includes(d.kind));
        return registerCommandEvidence.reviewView({operation_id, outcome,
          ...(diagnostics?.length && {diagnostics}),
          ...(absent.length && {absences:removals.value}),
          complete:files.every(file => file.complete),
          changes_complete:files.every(file => file.changed.complete),
          changes_recoverable:files.every(file => file.changes_recoverable), files}, "readbacks", readbacks);
      } catch (cause) {
        const inputChanged = refusal => refusal?.code === ToolFailureCode.StaleInput &&
          refusal.execution_state === ToolExecutionState.NotStarted && refusal.details?.authoring_epoch !== undefined;
        // Recovery wraps native failures; absence probes aggregate them. A
        // sibling can also fail first, so retain its diagnostic and evidence.
        const interrupted = row => row.status === BatchStatus.Rejected &&
          inputChanged(row.reason?.tool_failure ?? row.reason?.evidence?.cause?.tool_failure ??
            row.reason?.evidence?.initial?.tool_failure);
        const {reads, removals} = evidence.observations ?? {};
        const probes = removals?.reason?.evidence;
        const direct = evidence.observations && inputChanged(cause?.tool_failure);
        let detail = cause?.message ?? String(cause);
        if (direct || reads?.value?.some(interrupted) || (Array.isArray(probes) && probes.some(interrupted)))
          detail = (direct ? "" : detail + ". ") +
            "Patch committed; input changed before verification finished. Incorporate the new input, then verify the committed endpoints if still authorized.";
        throw Object.assign(new Error("patch review unverified; do not replay the write (operation " +
          (patch?.operation_id ?? "unknown") + "): " + detail, {cause}), {evidence});
      }
    },
  });
}
