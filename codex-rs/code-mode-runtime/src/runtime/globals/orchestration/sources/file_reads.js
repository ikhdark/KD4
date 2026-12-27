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

function readIdentity(read) {
  const revision = liveFileRevision(read);
  return revision === undefined ? { source_sha256: read.source_sha256 } : { file_revision: revision };
}

// Keep the caller's failure and evidence shape. A withheld display is not
// a short read, and only the native receipt knows which bytes are retained.
function fileReadFailure(read, message, fallbackHint = "") {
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
    return message + (detail ? ": " + compact(detail) : "") + recovery + retention +
      (detail || recovery || retention ? "" : fallbackHint);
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
    const listing = parent && parent.length <= 240 && typeof initial.environment_id === "string"
      ? ` If required and this parent exists in ${JSON.stringify(initial.environment_id)}, call tools.inspect_files({operation:"list",arguments:{path:${JSON.stringify(parent)},max_depth:0,include_ignored:true}}) in that environment.`
      : " If required, resolve the path from a known reference in the same environment.";
    return "file not found" + suggestion + "." + listing + " Read only a newly confirmed path; do not repeat the unchanged miss.";
  }
  if (row.status === BatchStatus.Rejected) return "read rejected" + (typeof row.reason?.message === "string"
    ? ": " + row.reason.message.replace(/[\r\n]+/g, " ").slice(0, 400) : "");
  if (!row.value?.initial) return Array.isArray(row.value?.results ?? row.results)
    ? "native receipt; inspect its results and coverage instead of wrapping it as a read_files row"
    : "expected one read_files row with value.initial";
  if (row.value.unchanged) return "unchanged is freshness only; use the retained original row";
  if (row.value.initial.range_recovery?.tool === "read_file")
    return "incomplete live read; row.value.initial.range_recovery.arguments names the revision-bound byte gaps. Keep the same revision and do not treat this row as complete";
  return "incomplete read; compare row.value.initial.results and row.value.pages with the original selection. Keep delivered results and report uncovered ranges without a verified recovery route";
}

const oversizedFullRead = "For required source content, read bounded exact selectors covering the original scope under the same source identity. Use a structured query only for required record results, not as whole-file evidence.";
// One native read takes 64 selectors; a batch has room for at least one per path.
const selectorRoom = used => Math.min(64, readFilePathLimit - used);
const selectorLimits = `at most 64 per path and ${readFilePathLimit} in total`;
const smallerFullReadBatch = "Keep completed rows and request only the rejected paths in smaller batches.";

const ReadIntent = Object.freeze({Browse: "browse", Exact: "exact", Confined: "confined"});

const GIT_REFRESH_MISMATCH = "read no longer matches the original Git snapshot";
function immutableReadRevision(revision) {
  if (typeof revision !== "string" || !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i.test(revision))
    throw new TypeError("revision must be a full immutable Git commit OID");
  return revision;
}

function installFileReads(common, restoreLineWindows) {
  const {fail, integer, bytes, capability, ownDescriptor, nativeIsArray, arrayPush, isLineWindow} = common;
  const Consistency = Object.freeze({Unknown: "unknown", Verified: "verified", Inconsistent: "inconsistent"});
  // Oversized native selectors are envelopes; only their fragments deliver text.
  const textEnvelope = part => part.status === SelectorStatus.SelectorTooLarge && part.complete === false &&
    part.text === undefined && Array.isArray(part.child_selectors);
  const contiguousText = (part, offset) => selectorComplete(part) &&
    typeof part.text === "string" && part.canonical_range?.start === offset &&
    part.canonical_range.end === offset + bytes(part.text);

  Object.defineProperty(globalThis, "read_files", {
    value: (() => {
      const noteChanges = installRevisionChanges();
      const implementation = async function read_files(
      paths,
      options = {},
      helper,
      refreshSources,
    ) {
      if (!options || typeof options !== "object" || nativeIsArray(options) ||
          Reflect.ownKeys(options).some(key => ![
            "concurrency", "full", "intent", "revision", "source_hashes", "refresh_hashes", "line_ranges", "selectors_by_path",
            "outline", "symbols",
          ].includes(key)))
        throw new TypeError("read_files expects local read options");
      const { concurrency = 4, full = false, intent, revision: batchRevision, source_hashes, refresh_hashes,
        line_ranges, selectors_by_path, outline = false, symbols } = options;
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
      integer(concurrency, 1, 16, "concurrency");
      if (intent !== undefined && !Object.values(ReadIntent).includes(intent))
        throw new TypeError("read_files intent must be browse, exact or confined");
      if (typeof outline !== "boolean")
        throw new TypeError("outline must be boolean");
      if (outline || symbols !== undefined) {
        if (full || line_ranges !== undefined || selectors_by_path !== undefined ||
            (outline && symbols !== undefined))
          throw new TypeError("choose only one of outline, symbols, full, line_ranges or selectors_by_path");
        if (!outline && (!symbols || typeof symbols !== "object" || nativeIsArray(symbols)))
          throw new TypeError("symbols must declare names for every requested path");
      }
      if (typeof full !== "boolean")
        throw new TypeError("full must be boolean");
      const unique = [...new Set(requested)];
      const selected = new Map();
      if (outline) {
        for (const path of unique)
          selected.set(path, [{ kind: "section", id: "outline" }]);
      } else if (symbols !== undefined) {
        let count = 0;
        for (const path of unique) {
          const names = ownDescriptor(symbols, path)?.value;
          const n = nativeIsArray(names) && ownDescriptor(names, "length")?.value;
          if (!Number.isSafeInteger(n) || n < 1 || n > selectorRoom(count))
            throw new TypeError(`symbols requires names for every path, ${selectorLimits}: ${path}`);
          const selectors = [];
          for (let i = 0; i < n; ++i) {
            const name = ownDescriptor(names, i)?.value;
            if (typeof name !== "string" || !name.trim())
              throw new TypeError(`symbols requires nonempty symbol names: ${path}`);
            arrayPush(selectors, { kind: "symbol", name });
          }
          count += selectors.length;
          selected.set(path, selectors);
        }
      } else if (selectors_by_path !== undefined) {
        if (full || line_ranges !== undefined)
          throw new TypeError("selectors_by_path cannot combine with full or line_ranges");
        if (!selectors_by_path || typeof selectors_by_path !== "object" || nativeIsArray(selectors_by_path))
          throw new TypeError("selectors_by_path must declare selectors for every requested path");
        let count = 0;
        for (const path of unique) {
          const selectors = ownDescriptor(selectors_by_path, path)?.value;
          if (!nativeIsArray(selectors) || !selectors.length || selectors.length > selectorRoom(count))
            throw new TypeError(`selectors_by_path requires selectors for every path, ${selectorLimits}: ${path}`);
          count += selectors.length;
          selected.set(path, selectors);
        }
      }
      if (line_ranges !== undefined) {
        if (full)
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
      if (batchRevision !== undefined) immutableReadRevision(batchRevision);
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
      const refresh = new Map();
      if (refresh_hashes !== undefined) {
        if (batchRevision !== undefined || source_hashes !== undefined)
          throw new TypeError("refresh_hashes cannot combine with revision or source_hashes");
        if (!refresh_hashes || typeof refresh_hashes !== "object" || Array.isArray(refresh_hashes))
          throw new TypeError("refresh_hashes must map requested paths to prior source hashes");
        for (const path of unique) {
          const prior = ownDescriptor(refresh_hashes, path);
          if (!prior) continue;
          const hash = prior.value;
          if (typeof hash !== "string" || !/^[0-9a-f]{64}$/i.test(hash))
            throw new TypeError(`invalid refresh_hashes identity: ${path}; use the full prior SHA-256`);
          refresh.set(path, hash.toLowerCase());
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
          if (activeCalls < concurrency) void start();
          else queue.push(start);
        });
      const settled = await Promise.allSettled(
        unique.map(async (path, branch) => {
          const prior = refresh.get(path);
          const selectors = selected.get(path);
          // Retained rows can mix commits and live paths. Keep one scheduler and byte budget.
          const source = refreshSources?.get(path);
          const git = source?.git;
          const revision = git ? immutableReadRevision(git.commit_oid) : batchRevision;
          const readIntent = intent === ReadIntent.Confined || source?.confined ? ReadIntent.Confined :
            expected.size || refresh_hashes !== undefined ? ReadIntent.Exact : intent;
          // Wait outside the native scheduler so a waiting branch never
          // occupies a call slot needed by the reads that can unblock it.
          const scriptPage = full && readFileFullSnapshot && await reserveScriptPage();
          let initial, unchanged = false;
          try {
            initial = await schedule(() => read({
              path, revision, ...(scriptPage ? { full_snapshot: true } : {}),
              ...(readIntent === undefined ? {} : {intent: readIntent}),
              ...(selectors ? { selectors } : {}),
              ...(prior === undefined ? {} : { if_source_hash: prior }),
            }), branch);
            unchanged = prior !== undefined && initial?.unchanged === true &&
              initial.source_sha256 === prior && initial.file_complete === false &&
              initial.retained_bytes === 0 && !initial.artifact_id &&
              Array.isArray(initial.results) && initial.results.length === 0;
          } finally {
            if (scriptPage) {
              // A matching refresh reports the source size but delivers no
              // content. Keep the full page available for changed siblings.
              const size = unchanged ? 0 : initial?.canonical_bytes;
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
            // The native success receipt does not echo confinement. Keep it across store/load.
            ...(readIntent === ReadIntent.Confined && {intent: readIntent}),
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
                typeof initial.git_source?.blob_oid !== "string" ||
                typeof initial.environment_id !== "string")
              fail(fileReadFailure(initial, "read did not establish the declared immutable Git snapshot"), evidence);
            if (git && (initial.environment_id !== git.environment_id ||
                initial.git_source.repository_root !== git.repository_root ||
                initial.git_source.blob_oid !== git.blob_oid || initial.source_sha256 !== prior)) {
              evidence.consistency.status = Consistency.Inconsistent;
              fail(GIT_REFRESH_MISMATCH, evidence);
            }
            evidence.consistency.status = Consistency.Verified;
            evidence.consistency.reason = "Read from the declared immutable commit, not the live workspace.";
          }
          if (prior !== undefined && initial.unchanged === true) {
            // This is a freshness observation, not newly acquired content.
            // Only the caller can establish prior coverage for the same scope.
            if (!unchanged) fail("invalid unchanged read receipt", evidence);
            if (line_ranges !== undefined && (totalLines === undefined ||
                selectors.some(({ start }) => start > totalLines)))
              fail("incomplete file selection: no native coverage for a requested line window", evidence);
            evidence.unchanged = true;
            return evidence;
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
            if (line_ranges === undefined || readIntent === ReadIntent.Confined || revision !== undefined ||
                prior !== undefined || expected.size || !liveFileRevision(initial) || !initial.range_recovery)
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
            fail(`full read needs ${size} bytes for ${path}; ${remainingBytes} of ${fullReadBudget} batch bytes remain; ${remedy}`, evidence);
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
          evidence.file_complete = true;
          return evidence;
        }),
      );
      if (batchRevision !== undefined) {
        const anchor = settled.find(result => result.status === BatchStatus.Fulfilled)?.value.initial;
        for (let i = 0; anchor && i < settled.length; ++i) {
          const result = settled[i];
          if (result.status !== BatchStatus.Fulfilled) continue;
          const evidence = result.value;
          if (evidence.initial.git_source.repository_root !== anchor.git_source.repository_root ||
              evidence.initial.environment_id !== anchor.environment_id) {
            evidence.consistency.status = Consistency.Inconsistent;
            const reason = new Error("batch crossed repository or environment identities");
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
      if (full && batchRevision === undefined) {
        noteChanges(rows);
        for (const row of rows) if (row.file_complete) registerCommandEvidence.rememberOriginal(row);
      }
      return rows;
      };
      const run = (paths, options, refreshSources) => {
        const helper = observeHelper?.("helper");
        const promise = implementation(paths, options, helper, refreshSources);
        observeHelper?.("helper_bind", helper, promise);
        return promise;
      };
      common.refreshFiles = (sources, hashes) =>
        run([...sources.keys()], {full: true, refresh_hashes: Object.fromEntries(hashes)}, sources);
      return function read_files(paths, options) { return run(paths, options); };
    })(),
  });

  // Project an existing full read; do not reopen a file or discard its receipt.
  Object.defineProperty(globalThis, "full_read_text", {
    value: function full_read_text(row) {
      if (row?.missing) fail("full_read_text: " + row.path + ": " + readRowIssue(row), row);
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

  // Convert a completed original UTF-8 snapshot, never decoded or rendered text.
  Object.defineProperty(globalThis, "full_read_bytes", {
    value: function full_read_bytes(row) {
      if (row?.status === BatchStatus.Rejected) throw row.reason;
      const initial = row?.value?.initial;
      const hash = initial?.source_sha256;
      if (typeof hash !== "string" || !/^[a-f0-9]{64}$/.test(hash) || !hasOriginalUtf8(initial, hash))
        fail("full_read_bytes requires a whole original UTF-8 readback", row);
      return new TextEncoder().encode(full_read_text(row));
    },
  });
}
