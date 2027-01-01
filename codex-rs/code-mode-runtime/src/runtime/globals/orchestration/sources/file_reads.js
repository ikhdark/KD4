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

// One native read takes 64 selectors and a batch readFilePathLimit. Above that the whole file is read and cut here.
const selectorRoom = used => Math.min(64, readFilePathLimit - used);
// The same file under another spelling of its relative path.
const spelledPath = path => path.replaceAll("\\", "/").replace(/^(\.\/)+/, "");
const readOptionNames = ["line_ranges", "revision", "source_hashes"];
const readOptionsExpected = `read_files takes (paths, {${readOptionNames.join(", ")}})`;
const anotherReadBatch = "The other rows of this batch are complete. Read this path with another read_files call.";

const exactReadIntent = "exact";
const maxConcurrentReads = 4;

// Full reads for a helper's own use: they do not count as what the model has read, and print nothing.
let readFilesQuietly;

function installFileReads(common, restoreLineWindows) {
  const {fail, bytes, capability, ownDescriptor, nativeIsArray, arrayPush, isLineWindow} = common;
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
      quiet,
      helper,
    ) {
      if (!options || typeof options !== "object" || nativeIsArray(options))
        throw new TypeError(readOptionsExpected);
      // Whole files are what a read without line_ranges returns. A script that still
      // asks for that with full:true gets the same thing.
      const unknown = Reflect.ownKeys(options).filter(key => !readOptionNames.includes(key) &&
        !(key === "full" && options.full === true));
      if (unknown.length)
        throw new TypeError("unknown read option " + unknown.map(String).join(", ") + "; " + readOptionsExpected);
      const { revision: requestedRevision, source_hashes, line_ranges } = options;

      // Repeated exact paths share one observation within this batch; paths
      // are not canonicalized across aliases.
      if (typeof paths === "string") paths = [paths];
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
      // Line windows by path, and those to cut from a whole read.
      const selected = new Map(), cut = new Map();
      if (line_ranges !== undefined) {
        if (options.full)
          throw new TypeError("line_ranges cannot combine with full");
        if (!line_ranges || typeof line_ranges !== "object" || nativeIsArray(line_ranges))
          throw new TypeError("line_ranges maps a path to its [start, end] line pairs");
        let count = 0;
        const spelled = new Map(Object.keys(line_ranges).map(key => [spelledPath(key), line_ranges[key]]));
        for (const path of unique) {
          let ranges = ownDescriptor(line_ranges, path)?.value ?? spelled.get(spelledPath(path));
          // A path without ranges is read whole.
          if (ranges === undefined) continue;
          if (nativeIsArray(ranges) && typeof ranges[0] === "number") ranges = [ranges];
          if (!nativeIsArray(ranges) || !ranges.length)
            throw new TypeError(`line_ranges requires [start, end] inclusive line pairs: ${path}`);
          const selectors = [];
          for (const range of ranges) {
            const start = range?.[0], end = range?.[1];
            if (!nativeIsArray(range) || range.length !== 2 || !isLineWindow("lines", start, end))
              throw new TypeError(`line_ranges requires [start, end] inclusive line pairs: ${path}`);
            arrayPush(selectors, { kind: "lines", start, end });
          }
          if (selectors.length > selectorRoom(count)) { cut.set(path, selectors); continue; }
          count += selectors.length;
          selected.set(path, selectors);
        }
      }
      if (requestedRevision !== undefined && (typeof requestedRevision !== "string" || !requestedRevision.trim()))
        throw new TypeError("revision must name a Git commit");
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
      // A branch can move between two reads. Resolve it once, so that all files come from one commit.
      let revision = requestedRevision;
      if (revision !== undefined && !/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i.test(revision)) {
        let probe, refusal;
        for (const path of unique) {
          try { probe = await read({path, revision: requestedRevision, selectors: [{kind: "lines", start: 1, end: 1}]}); }
          catch (error) { refusal ??= error; continue; }
          if (probe?.git_source?.commit_oid) break;
        }
        revision = probe?.git_source?.commit_oid;
        if (!revision) throw refusal ?? new Error(fileReadFailure(probe, "no file of this batch exists at " + requestedRevision));
      }
      // Bound aggregate full-recovery data, in addition to the normal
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
          const selectors = selected.get(path), full = selectors === undefined;
          // Wait outside the native scheduler so a waiting branch never
          // occupies a call slot needed by the reads that can unblock it.
          const scriptPage = full && await reserveScriptPage();
          let initial;
          try {
            initial = await schedule(() => read({
              path, revision, ...(scriptPage ? { full_snapshot: true } : {}),
              ...(expected.size ? {intent: exactReadIntent} : {}),
              ...(selectors ? { selectors } : {}),
            }), branch);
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
            if (full || revision !== undefined || expected.size ||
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
          if (!full) {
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
          const size = initial.canonical_bytes;
          if (!Number.isSafeInteger(size) || size < 0)
            fail(fileReadFailure(initial, "full read lacks a valid snapshot byte count"), evidence);
          if (size > remainingBytes)
            fail(`full read needs ${size} bytes for ${path}; ${remainingBytes} of ${fullReadBudget} batch bytes remain. ${anotherReadBatch}`, evidence);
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
      if (revision !== undefined) {
        const snapshot = result => result.status === BatchStatus.Fulfilled && !result.value.missing
          ? result.value : undefined;
        const anchor = settled.map(snapshot).find(Boolean)?.initial;
        for (let i = 0; anchor && i < settled.length; ++i) {
          const evidence = snapshot(settled[i]);
          if (evidence && evidence.initial.git_source.repository_root !== anchor.git_source.repository_root) {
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
      const whole = revision === undefined ? rows.filter(row => row.file_complete && !selected.has(row.requested_path ?? row.path)) : [];
      if (!quiet) noteChanges(whole);
      for (const row of whole) registerCommandEvidence.rememberOriginal(row);
      for (const row of rows) if (row.file_complete && cut.has(row.requested_path ?? row.path)) {
        const text = full_read_text(row), last = row.value.initial.total_lines;
        const rest = {text, selector: {kind: "lines", start: 1, end: last}};
        row.value.line_windows = restoreLineWindows(cut.get(row.requested_path ?? row.path), [rest],
          message => fail("incomplete file selection: " + message, row), last);
        row.value.selection_complete = row.value.line_windows.every(window => window.requested_end === undefined);
      }
      return rows;
      };
      const run = (fn, ...args) => {
        const helper = observeHelper?.("helper");
        const promise = fn(...args, helper);
        observeHelper?.("helper_bind", helper, promise);
        return promise;
      };
      readFilesQuietly = (paths, options = {}) => run(implementation, paths, options, true);
      function read_files(paths, options) { return run(implementation, paths, options, false); }
      return read_files;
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
}
