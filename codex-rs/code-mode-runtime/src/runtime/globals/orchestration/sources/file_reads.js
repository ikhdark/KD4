// Representation only: the caller still checks the source guard, delivery,
// live path and any required content digest against its own evidence.
function hasOriginalUtf8(snapshot, hash) {
  return snapshot.readback_sha256 === hash || (snapshot.snapshot_original_utf8 === true &&
    (snapshot.canonical_sha256 ?? hash) === hash);
}

// A live revision guards this filesystem observation, never hash-based
// freshness, a snapshot continuation, or an edit.
function liveFileRevision(read) {
  if (read?.read_mode === ReadMode.ByteRanges && read.selector_coordinate_space === "source_bytes" &&
      typeof read.file_revision === "string" && read.file_revision && read.source_sha256 === undefined)
    return read.file_revision;
}

// The file length at that revision. A page of a file that grew while it was
// read ends earlier, at file_bytes.
function liveFileLength(read) {
  return read.grown_to_bytes ?? read.file_bytes;
}

function readIdentity(read) {
  const revision = liveFileRevision(read);
  return revision === undefined ? { source_sha256: read.source_sha256 } : { file_revision: revision };
}

// Keep the caller's failure and evidence shape. A withheld display is not
// a short read, and only the native receipt knows which bytes are retained.
function fileReadFailure(read, message) {
  const compact = value => {
    const line = value.replace(/[\r\n]+/g, " ");
    return line.length > 240 ? line.slice(0, 239).toWellFormed() + "…" : line;
  };
  // Admission failures are returned as data so other reads can settle.
  // They supply no partial file content; preserve the native refusal instead.
  if (read?.did_run === false && read.execution_state === ExecutionState.NotStarted &&
      typeof read.output === "string" && read.output)
    return "file read not started: " + compact(read.output);
  const retention = read?.snapshot_error ? "; snapshot_error: " + compact(read.snapshot_error) : "";
  if (read?.read_mode !== ReadMode.UnsupportedText) {
    if (read?.read_mode === ReadMode.NotFound) return message + ": " + compact(read.delivery_note ?? "path not found");
    const failure = read?.selector_errors?.[0] ??
      read?.results?.find(part => !selectorComplete(part));
    const detail = read?.tool_failure?.message ?? failure?.message ??
      (failure?.status === SelectorStatus.Ok ? undefined : failure?.status);
    const recovery = read?.range_recovery ? "; see range_recovery for live bytes" : "";
    return message + (detail ? ": " + compact(detail) : "") + recovery + retention;
  }
  const c = read.classification;
  const reason = c.reason.split("; text_diagnostics:", 1)[0].replace(/[\r\n]+/g, " ").slice(0, 180);
  const positions = read.literal_positions ? "; literal_positions available (offsets only)" : "";
  const recovery = read.retained_artifact_complete === true && read.artifact_id
    ? "; see read_tool_output bytes via artifact_id (retained original)"
    : read.binary_recovery?.length ? "; see binary_recovery for live bytes" : "; no live byte recovery";
  return message + ": unsupported_text (" + read.classification_scope + ", " + c.kind +
    ", " + c.confidence + " confidence): " + reason + positions + recovery + retention;
}

// Projection failures must not discard the difference between no row, a
// native selection, a freshness check, and a settled missing path.
function readRowIssue(row) {
  if (row == null) return "no row; check the batch index or stored key before selecting text";
  if (row.missing || row.value?.read_mode === ReadMode.NotFound) {
    const initial = row.reason?.evidence?.initial ?? row.value?.initial ?? row.value;
    const tried = initial?.path;
    const boundary = typeof tried === "string" ? Math.max(tried.lastIndexOf("/"), tried.lastIndexOf("\\")) : -1;
    const parent = boundary < 0 ? undefined : tried.slice(0, boundary + 1);
    const candidate = row.candidates?.[0];
    const suggestion = typeof candidate !== "string" ? "" :
      candidate.length > 240 ? "; see row.candidates (unverified)" :
        "; unverified candidate: " + candidate.replace(/[\r\n]+/g, " ");
    const listing = parent && parent.length <= 240
      ? ` If required and this parent exists, call tools.inspect_files({operation:"list",arguments:{path:${JSON.stringify(parent)},max_depth:0,include_ignored:true}}).`
      : " If required, resolve the path from a known reference.";
    return "file not found" + suggestion + "." + listing + " Read only a newly confirmed path; do not repeat the unchanged miss.";
  }
  if (row.status === BatchStatus.Rejected) return "read rejected" + (typeof row.reason?.message === "string"
    ? ": " + row.reason.message.replace(/[\r\n]+/g, " ").slice(0, 400) : "");
  if (!row.value?.initial) return Array.isArray(row.value?.results ?? row.results)
    ? "native receipt; inspect its results and coverage instead of wrapping it as a read_files row"
    : "expected one read_files row with value.initial";
  if (row.value.initial.range_recovery?.tool === "read_file")
    return "incomplete live read; row.value.initial.range_recovery.arguments names the revision-bound byte gaps. Keep the same revision and do not treat this row as complete";
  return "incomplete read; compare row.value.initial.results and row.value.pages with the original selection. Keep delivered results and report uncovered ranges without a verified recovery route";
}

const oversizedFullRead = "For required source content, read bounded exact selectors covering the original scope under the same source identity. Use a structured query only for required record results, not as whole-file evidence.";
// One native read takes 64 selectors; a batch has room for at least one per path.
const selectorRoom = used => Math.min(64, readFilePathLimit - used);
const selectorLimits = `at most 64 per path and ${readFilePathLimit} in total`;
const readOptionNames = ["line_ranges", "revision", "source_hashes"];
const readOptionsExpected = `read_files takes (paths, {${readOptionNames.join(", ")}})`;
const smallerFullReadBatch = "Keep completed rows. Inspect read_files.remainder(rows); await read_files.resume(rows) for one more bounded batch, or request only rejected paths in smaller batches.";

const exactReadIntent = "exact";
const maxConcurrentReads = 4;

function installFileReads(common, restoreLineWindows) {
  const {fail, bytes, capability, ownDescriptor, nativeIsArray, arrayPush, isLineWindow} = common;
  const Consistency = Object.freeze({Unknown: "unknown", Verified: "verified", Inconsistent: "inconsistent"});
  // Oversized native selectors are envelopes; only their fragments deliver text.
  const textEnvelope = part => part.status === SelectorStatus.SelectorTooLarge && part.complete === false &&
    part.text === undefined && Array.isArray(part.child_selectors);
  const contiguousText = (part, offset) => selectorComplete(part) &&
    typeof part.text === "string" && part.canonical_range?.start === offset &&
    part.canonical_range.end === offset + bytes(part.text);

  // A continuation describes only an aggregate budget rejection. Keep the
  // actual prefix and artifact on the existing receipt, not in the locator.
  const remainder = rows => {
    if (!nativeIsArray(rows) || rows.length > readFilePathLimit)
      throw new TypeError("expected one read_files batch");
    const pending = new Map();
    for (const row of rows) {
      const evidence = row?.status === BatchStatus.Rejected && row.reason?.evidence;
      const pin = evidence?.continuation;
      if (!pin) continue;
      const {initial} = evidence;
      if (pin.path !== row.path || typeof pin.source_sha256 !== "string" ||
          pin.source_sha256 !== initial.source_sha256 || pin.canonical_bytes !== initial.canonical_bytes ||
          !Number.isSafeInteger(pin.canonical_bytes) || pin.canonical_bytes < 0 ||
          pin.canonical_bytes > maxSourceBatchBytes || pin.revision !== initial.git_source?.commit_oid ||
          pin.artifact_id !== (initial.artifact_id ?? undefined) ||
          (pending.has(row.path) && pending.get(row.path).pin.source_sha256 !== pin.source_sha256))
        throw new TypeError("inconsistent read_files continuation");
      pending.set(row.path, {pin:{...pin}, initial});
    }
    return pending;
  };
  Object.defineProperty(globalThis, "read_files", {
    value: (() => {
      const noteChanges = installRevisionChanges();
      const implementation = async function read_files(
      paths,
      options = {},
      helper,
      pending,
    ) {
      if (!options || typeof options !== "object" || nativeIsArray(options))
        throw new TypeError(readOptionsExpected);
      // Whole files are what a read without line_ranges returns. A script that still
      // asks for that with full:true gets the same thing.
      const unknown = Reflect.ownKeys(options).filter(key => !readOptionNames.includes(key) &&
        !(key === "full" && options.full === true));
      if (unknown.length)
        throw new TypeError("unknown read option " + unknown.map(String).join(", ") + "; " + readOptionsExpected);
      const { revision, source_hashes, line_ranges } = options;
      const full = line_ranges === undefined;
      // Repeated exact paths share one observation within this batch; paths
      // are not canonicalized across aliases.
      if (!nativeIsArray(paths)) throw new TypeError("read_files requires an array of paths");
      const count = paths.length;
      if (count > readFilePathLimit)
        throw new TypeError(`read_files received ${count} paths; split into batches of at most ${readFilePathLimit}`);
      const requested = [];
      for (let i = 0; i < count; ++i) {
        const path = paths[i];
        if (typeof path !== "string" || !path.trim())
          throw new TypeError(`read_files requires a nonempty path at index ${i}`);
        arrayPush(requested, path);
      }
      const unique = [...new Set(requested)];
      const selected = new Map();
      if (line_ranges !== undefined) {
        if (options.full)
          throw new TypeError("line_ranges cannot combine with full");
        if (!line_ranges || typeof line_ranges !== "object" || nativeIsArray(line_ranges))
          throw new TypeError("line_ranges must declare ranges for every requested path");
        let count = 0;
        for (const path of unique) {
          const ranges = ownDescriptor(line_ranges, path)?.value;
          if (!nativeIsArray(ranges) || !ranges.length || ranges.length > selectorRoom(count))
            throw new TypeError(`line_ranges requires ranges for every path, ${selectorLimits}: ${path}`);
          const selectors = [];
          for (const range of ranges) {
            const start = range?.[0], end = range?.[1];
            if (!nativeIsArray(range) || range.length !== 2 || !isLineWindow("lines", start, end))
              throw new TypeError(`line_ranges requires [start, end] inclusive line pairs: ${path}`);
            arrayPush(selectors, { kind: "lines", start, end });
          }
          count += selectors.length;
          selected.set(path, selectors);
        }
      }
      // Accept only an immutable declared commit, never resolve a mutable ref
      // independently for each file. Native reads retain their normal gates.
      if (revision !== undefined &&
          (typeof revision !== "string" || !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i.test(revision)))
        throw new TypeError("revision must be a full immutable Git commit OID");
      const expected = new Map();
      if (source_hashes !== undefined) {
        if (!source_hashes || typeof source_hashes !== "object" || Array.isArray(source_hashes))
          throw new TypeError("source_hashes must declare a SHA-256 for every requested path");
        for (const path of unique) {
          const hash = ownDescriptor(source_hashes, path)?.value;
          // Prints give the 12-character form, which the patch grammar accepts too.
          if (typeof hash !== "string" || !/^[0-9a-f]{12,64}$/i.test(hash))
            throw new TypeError(`missing or invalid source_hashes identity: ${path}`);
          expected.set(path, hash.toLowerCase());
        }
      }
      // A filtered or partitioned batch can be empty. Validate options as
      // usual, but no native capability or dispatch is needed for zero paths.
      if (unique.length === 0) return [];
      const read = capability("read_file");
      // Bound aggregate full-recovery data to 8 MiB, in addition to the normal
      // per-call payload cap. Oversize results retain their initial receipt.
      const fullReadBudget = maxSourceBatchBytes;
      let remainingBytes = fullReadBudget;
      let remainingLivePages = maxLiveLineRecoveryPages;
      // Reserve a worst-case script first page before dispatch. When native
      // custody reports a smaller source, return its unused content credit
      // before admitting the next call. Wide batches of small files need not
      // use a token preview and create an artifact just to get the suffix.
      const scriptPageBytes = 1024 * 1024;
      let firstPageCredits = fullReadBudget;
      let firstPagesPending = 0;
      let pageSettled;
      let wakePageWaiters;
      const reserveScriptPage = async () => {
        while (firstPageCredits < scriptPageBytes) {
          // Outstanding reservations can refund unused bytes. Only fall
          // back to preview once that temporary pressure has cleared.
          if (firstPagesPending === 0) return false;
          pageSettled ??= new Promise(resolve => { wakePageWaiters = resolve; });
          await pageSettled;
        }
        firstPageCredits -= scriptPageBytes;
        ++firstPagesPending;
        return true;
      };
      // A file awaiting several recovery pages must not occupy a worker for
      // its entire lifetime. FIFO admission bounds individual nested calls,
      // allowing queued initial reads to overlap the first file's recovery.
      let activeCalls = 0;
      const queue = [];
      const schedule = (action, branch) =>
        new Promise((resolve, reject) => {
          const start = async () => {
            ++activeCalls;
            try {
              // Tag only the synchronous native dispatch. Never leave the
              // caller or a queued sibling in another branch's context.
              const previous = observeHelper?.("helper_enter", helper, branch);
              let pending;
              try { pending = action(); }
              finally { observeHelper?.("helper_leave", helper, previous); }
              resolve(await pending);
            } catch (error) {
              reject(error);
            } finally {
              --activeCalls;
              queue.shift()?.();
            }
          };
          if (activeCalls < maxConcurrentReads) void start();
          else queue.push(start);
        });
      const settled = await Promise.allSettled(
        unique.map(async (path, branch) => {
          const retained = pending?.get(path)?.initial;
          const selectors = selected.get(path);
          // Wait outside the native scheduler so a waiting branch never
          // occupies a call slot needed by the reads that can unblock it.
          const scriptPage = full && await reserveScriptPage();
          let initial;
          try {
            const reuse = retained && (retained.file_complete ||
              (retained.artifact_id && retained.retained_artifact_complete === true));
            const observed = await schedule(() => read({
              path, revision, ...(scriptPage && !reuse ? { full_snapshot: true } : {}),
              ...(reuse ? {if_source_hash:expected.get(path)} : {}),
              ...(expected.size ? {intent: exactReadIntent} : {}),
              ...(selectors ? { selectors } : {}),
            }), branch);
            if (retained) {
              // No content is taken from the freshness check. An artifact is
              // historical even if it was still available when we resumed.
              registerCommandEvidence.nativeReceipt(retained, "read_file", "source_sha256");
              if (!observed || (reuse && observed.unchanged !== true) ||
                  observed.canonical_uri !== retained.canonical_uri ||
                  observed.environment_id !== retained.environment_id ||
                  observed.source_sha256 !== retained.source_sha256 ||
                  (observed.canonical_sha256 ?? observed.source_sha256) !==
                    (retained.canonical_sha256 ?? retained.source_sha256) ||
                  observed.canonical_bytes !== retained.canonical_bytes ||
                  observed.git_source?.repository_root !== retained.git_source?.repository_root ||
                  observed.git_source?.blob_oid !== retained.git_source?.blob_oid)
                fail("full-read continuation no longer matches its source", {initial:retained, observed});
            }
            initial = reuse ? retained : observed;
          } finally {
            if (scriptPage) {
              const size = initial?.canonical_bytes;
              if (Number.isSafeInteger(size) && size >= 0 && size < scriptPageBytes)
                firstPageCredits += scriptPageBytes - size;
              --firstPagesPending;
              const wake = wakePageWaiters;
              pageSettled = wakePageWaiters = undefined;
              wake?.();
            }
          }
          if (!initial || initial.tool_failure) {
            const reason = initial?.tool_failure?.message;
            fail(typeof reason === "string" && reason
              ? `native file read failed: ${reason.replace(/[\r\n]+/g, " ").slice(0, 300)}`
              : "native file read returned no usable receipt", { initial });
          }
          if (initial.read_mode === ReadMode.NotFound)
            return {initial, missing:true, file_complete:false};
          const evidence = {
            initial,
            pages: [],
            file_complete: initial.file_complete === true,
            consistency: {
              kind: revision !== undefined ? "git_commit" : expected.size ? "declared_identities" : "independent",
              status: Consistency.Unknown,
              atomic_live_workspace: false,
              ...(revision === undefined && !expected.size ? {} : {
                reason: "Independent file observations do not establish an atomic live-workspace snapshot.",
              }),
            },
          };
          // Nothing was declared, so this says only that nothing was checked. Scripts
          // can still read it; every printed row would otherwise repeat it.
          if (revision === undefined && !expected.size)
            Object.defineProperty(evidence, "consistency", {enumerable: false});
          const totalLines = Number.isSafeInteger(initial.total_lines) && initial.total_lines >= 0
            ? initial.total_lines : undefined;
          if (totalLines !== undefined) evidence.total_lines = totalLines;
          if (revision !== undefined) {
            evidence.consistency.revision = revision.toLowerCase();
            if (initial.git_source?.commit_oid !== revision.toLowerCase() ||
                initial.git_source?.path !== path ||
                typeof initial.git_source?.repository_root !== "string" ||
                typeof initial.git_source?.blob_oid !== "string")
              fail(fileReadFailure(initial, "read did not establish the declared immutable Git snapshot"), evidence);
            evidence.consistency.status = Consistency.Verified;
            evidence.consistency.reason = "Read from the declared immutable commit, not the live workspace.";
          }
          if (expected.has(path)) {
            evidence.consistency.source_sha256 = expected.get(path);
            if (typeof initial.source_sha256 !== "string")
              fail(fileReadFailure(initial, "read has no source identity to verify"), evidence);
            if (!initial.source_sha256.toLowerCase().startsWith(expected.get(path))) {
              evidence.consistency.status = Consistency.Inconsistent;
              fail("file differs from its declared source identity", evidence);
            }
            evidence.consistency.status = Consistency.Verified;
            if (revision === undefined)
              evidence.consistency.reason = "Per-file source identities match; sequential or concurrent opens are not atomic.";
          }
          // For the native default full snapshot there are no user
          // selectors to check. Its complete delivery receipt already proves
          // all rows were admitted; a caller using only metadata need not
          // materialize the selected text just to repeat that check here.
          const defaultFullyDelivered =
            full && selectors === undefined && evidence.file_complete &&
            initial.delivered_selection_complete === true;
          const parts = initial.results;
          if (initial.complete !== true || (!defaultFullyDelivered &&
              (!Array.isArray(parts) || parts.some(r => !selectorComplete(r))))) {
            if (line_ranges === undefined || revision !== undefined || expected.size ||
                !liveFileRevision(initial) || !initial.range_recovery)
              fail(fileReadFailure(initial, "incomplete file read"), evidence);
            evidence.line_windows = await completeLiveLines(evidence, selectors, {
              path, fail, locator: "row.reason.evidence",
              dispatch: args => schedule(() => read(args), branch),
              reserve: size => {
                if (size > remainingBytes)
                  fail(fileReadFailure(initial, "live line windows exceed the batch recovery budget"), evidence);
                remainingBytes -= size;
              },
              admitPage: () => remainingLivePages > 0 && --remainingLivePages >= 0,
            });
          }
          if (line_ranges !== undefined) {
            const reject = message => fail("incomplete file selection: " + message, evidence);
            const live = liveFileRevision(initial) !== undefined && totalLines !== undefined;
            if (!live && (typeof initial.source_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(initial.source_sha256)))
              reject("missing source identity");
            // Match the native EOF contract but never label an overhanging
            // window as complete at the originally requested coordinates.
            evidence.line_windows ??= restoreLineWindows(selectors, parts, reject, totalLines);
            evidence.selection_complete = evidence.line_windows.every(window => window.requested_end === undefined);
            return evidence;
          }
          if (!full) return evidence;
          const size = initial.canonical_bytes;
          if (!Number.isSafeInteger(size) || size < 0)
            fail(fileReadFailure(initial, "full read lacks a valid snapshot byte count"), evidence);
          if (size > remainingBytes) {
            const remedy = size > fullReadBudget ? oversizedFullRead : smallerFullReadBatch;
            const message = `full read needs ${size} bytes for ${path}; ${remainingBytes} of ${fullReadBudget} batch bytes remain; ${remedy}`;
            if (size > fullReadBudget || !initial.source_sha256 || initial.module_resolution)
              fail(message, evidence);
            evidence.continuation = {path, source_sha256:initial.source_sha256, canonical_bytes:size,
              ...(revision !== undefined && {revision:evidence.consistency.revision}),
              ...(initial.artifact_id && {artifact_id:initial.artifact_id})};
            // As for missing paths, keep native provenance through store/load.
            throw {message, evidence};
          }
          // Reserve the whole snapshot synchronously before any recovery await.
          // Duplicate paths share this reservation; uneven files share the budget.
          remainingBytes -= size;
          if (evidence.file_complete) return evidence;
          // Recovery addresses the retained UTF-8 snapshot, not the original
          // file bytes (which differ for decoded UTF-16 sources).
          const hash = initial.canonical_sha256 ?? initial.source_sha256;
          if (
            typeof hash !== "string" ||
            !hash ||
            !initial.artifact_id ||
            initial.retained_artifact_complete !== true
          ) {
            const reason = typeof initial.snapshot_error === "string"
              ? `: ${initial.snapshot_error.replace(/[\r\n]+/g, " ").slice(0, 260)}` : "";
            fail(`full read delivered only a prefix without a recoverable whole-file snapshot${reason}`, evidence);
          }
          let offset = 0;
          const consume = (page) => {
            if (!Array.isArray(page.results) || page.results.length === 0) {
              fail("missing recovery ranges", evidence);
            }
            const before = offset;
            for (const part of page.results) {
              if (textEnvelope(part)) continue;
              const range = part.canonical_range;
              if (!Number.isSafeInteger(range?.end) || range.end > size || range.end <= offset ||
                  !contiguousText(part, offset)) {
                fail("noncontiguous or incomplete snapshot evidence", evidence);
              }
              offset = range.end;
            }
            if (offset <= before)
              fail("snapshot recovery made no progress", evidence);
          };
          consume(initial);
          const tail = initial.continuation;
          if (
            tail?.kind !== "bytes" ||
            tail.start !== offset ||
            tail.end !== size
          ) {
            fail("missing exact file continuation", evidence);
          }
          // The full-read scope is already authorized. Recover only the unread
          // suffix of the original artifact, never reopen a mutable source file.
          const recoveryArgs = () => ({
            artifact_id: initial.artifact_id,
            selectors: [{ kind: "bytes", start: offset, end: size }],
            max_bytes: 1024 * 1024,
          });
          const locator = "row.reason.evidence";
          const reject = message => fail(message, evidence);
          let recover;
          for (let call = 0; offset < size && call < 64; call++) {
            const args = recoveryArgs();
            let page;
            try {
              recover ??= capability("read_tool_output");
              page = await schedule(() => recover(args), branch);
            } catch (cause) {
              rejectRetainedReadFailure(evidence, reject, "snapshot recovery failed", args, cause, locator);
            }
            evidence.pages.push(page);
            if (!sameSnapshotPage(page, initial.artifact_id, hash, size)) {
              fail("snapshot identity changed", evidence);
            }
            consume(page);
            if (offset < size) {
              const stop = page.continuation_stop;
              if (!resumableBudgetStop(stop) ||
                stop.selector?.kind !== "bytes" ||
                stop.selector.start !== offset ||
                stop.selector.end !== size
              )
                fail(`recovery stopped before canonical bytes [${offset}, ${size}); consult row.reason.evidence.pages.at(-1).continuation_stop. No cursor for that exact suffix was accepted; keep delivered pages and do not reopen the file for this snapshot`, evidence);
            } else if (page.complete !== true) {
              fail("recovery did not certify completion", evidence);
            }
          }
          if (offset !== size)
            rejectAtRetainedReadLimit(evidence, reject, "recovery call limit reached", recoveryArgs(), locator);
          if (retained) registerCommandEvidence.nativeReceipt(retained, "read_file", "source_sha256");
          evidence.file_complete = true;
          return evidence;
        }),
      );
      if (revision !== undefined) {
        const snapshot = result => result.status === BatchStatus.Fulfilled
          ? result.value.missing ? undefined : result.value
          : result.reason?.evidence?.continuation ? result.reason.evidence : undefined;
        const anchor = (settled.find(r => r.status === BatchStatus.Fulfilled && !r.value.missing)?.value ??
          settled.map(snapshot).find(Boolean))?.initial;
        for (let i = 0; anchor && i < settled.length; ++i) {
          const evidence = snapshot(settled[i]);
          if (evidence && evidence.initial.git_source.repository_root !== anchor.git_source.repository_root) {
            delete evidence.continuation;
            evidence.consistency.status = Consistency.Inconsistent;
            const reason = new Error("batch crossed repository identities");
            reason.evidence = evidence;
            settled[i] = { status: BatchStatus.Rejected, reason };
          }
        }
      }
      // Retain all started work, including failures and successful siblings.
      const byPath = new Map(unique.map((path, i) => [path, settled[i]]));
      const rows = requested.map((path) => {
        const row = byPath.get(path);
        if (row.value?.missing) {
          const {initial} = row.value;
          // Remain rejected for dependency and batch consumers, but carry
          // only inert data so the entire batch can round-trip through store.
          return {path, status:BatchStatus.Rejected, missing:true, exists:false, file_complete:false,
            candidates:initial.existing_paths ?? [],
            reason:{message:initial.delivery_note, evidence:{initial}}};
        }
        const file_complete = row.status === BatchStatus.Fulfilled && row.value.file_complete === true;
        const initial = row.value?.initial;
        // The same hash, also beside the row's other facts. Scripts look for it
        // here, and reading undefined costs a repeated acquisition. Enumerable
        // so it survives store/load; it adds no freshness or coverage.
        if (typeof initial?.source_sha256 === "string" || liveFileRevision(initial) !== undefined)
          Object.assign(row.value, readIdentity(initial));
        const result = initial?.module_resolution
          ? { requested_path: path, path: initial.path, resolved_path: initial.path, ...row, file_complete }
          : { path, ...row, file_complete };
        if (file_complete) {
          // Coverage and identity have already been validated. Forward only the
          // native proof from the receipt that completed the acquisition.
          const { initial, pages } = row.value;
          const ref = (pages[pages.length - 1] ?? initial).criterion_evidence;
          if (ref !== undefined)
            Object.defineProperty(result, "criterion_evidence", { value: ref, enumerable: false });
        }
        return result;
      });
      if (full && revision === undefined) {
        noteChanges(rows);
        for (const row of rows) if (row.file_complete) registerCommandEvidence.rememberOriginal(row);
      }
      return rows;
      };
      const run = (fn, ...args) => {
        const helper = observeHelper?.("helper");
        const promise = fn(...args, helper);
        observeHelper?.("helper_bind", helper, promise);
        return promise;
      };
      function read_files(paths, options) { return run(implementation, paths, options); }
      Object.defineProperty(read_files, "remainder", {
        value: rows => Array.from(remainder(rows).values(), item => item.pin),
      });
      const resume = async (rows, helper) => {
        const batch = rows.slice();
        const pending = remainder(batch);
        if (!pending.size) return batch;
        const {revision} = pending.values().next().value.pin;
        const source_hashes = Object.create(null);
        let remaining = maxSourceBatchBytes;
        const paths = [];
        for (const {pin, initial} of pending.values()) {
          if (pin.revision !== revision) throw new TypeError("mixed read_files continuation revisions");
          if (pin.canonical_bytes > remaining) break;
          registerCommandEvidence.nativeReceipt(initial, "read_file", "source_sha256");
          remaining -= pin.canonical_bytes;
          paths.push(pin.path);
          source_hashes[pin.path] = pin.source_sha256;
        }
        const results = await implementation(paths, {revision, source_hashes}, helper, pending);
        const byPath = new Map(results.map(row => [row.path, row]));
        return batch.map(row => row.reason?.evidence?.continuation ? byPath.get(row.path) ?? row : row);
      };
      Object.defineProperty(read_files, "resume", {value: rows => run(resume, rows)});
      return read_files;
    })(),
  });

  // Project an existing full read; do not reopen a file or discard its receipt.
  Object.defineProperty(globalThis, "full_read_text", {
    value: function full_read_text(row) {
      if (row?.missing) fail("full_read_text: " + row.path + ": " + readRowIssue(row), row);
      if (row?.status === BatchStatus.Rejected && row.reason?.evidence?.continuation)
        fail(row.reason.message, row.reason.evidence);
      if (row?.status === BatchStatus.Rejected) throw row.reason;
      const value = row?.value, initial = value?.initial;
      if (row?.status !== BatchStatus.Fulfilled || value?.file_complete !== true ||
          !initial || !Array.isArray(value.pages) || !Number.isSafeInteger(initial.canonical_bytes))
        fail("full_read_text requires a complete read_files row" + (row?.path ? " (" + row.path + ")" : "") +
          ": " + readRowIssue(row), row);
      const parts = [];
      let offset = 0;
      for (const page of [initial, ...value.pages]) {
        if (page !== initial && (!initial.artifact_id || !sameSnapshotPage(page, initial.artifact_id,
            initial.canonical_sha256 ?? initial.source_sha256, initial.canonical_bytes)))
          fail("full_read_text snapshot changed", row);
        for (const part of page.results) {
          if (textEnvelope(part)) continue;
          if (!contiguousText(part, offset))
            fail("full_read_text needs contiguous text", row);
          parts.push(part.text);
          offset = part.canonical_range.end;
        }
      }
      if (offset !== initial.canonical_bytes) fail("full_read_text missing bytes", row);
      return parts.join("");
    },
  });
}
