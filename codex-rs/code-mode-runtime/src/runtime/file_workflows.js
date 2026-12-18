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
  const jsonPointer = (value) => typeof value === "string" &&
    (value === "" || value.startsWith("/")) && !/~(?:[^01]|$)/.test(value);
  const jsonScalar = (value) => value === null || typeof value === "string" ||
    typeof value === "boolean" || Number.isSafeInteger(value);
  const readJsonValue = async (path, pointer) => {
    if (typeof path !== "string" || !path || !jsonPointer(pointer))
      throw new TypeError("expected a file path and an RFC 6901 JSON pointer");
    const result = await tools.read_file({ path, selectors: [{ kind: "json_pointer", pointer }] });
    const row = result.results?.[0];
    if (result.complete !== true || result.results?.length !== 1 ||
        row?.status !== "ok" || row.complete !== true || !Object.hasOwn(row, "value"))
      throw Object.assign(new Error("one complete JSON selection is required"), { evidence: result });
    return { result, value: row.value };
  };

  const patchPath = p => typeof p === "string" && p.length > 0 &&
    p.trim() === p && !/[\r\n\0]/.test(p);
  const patchHash = h => typeof h === "string" && /^[a-f0-9]{64}$/.test(h);
  const patchLimit = 64;
  const fileOptions = (name, options, allowed) => {
    if (!options || typeof options !== "object" || Array.isArray(options) ||
        Reflect.ownKeys(options).some(key => !allowed.includes(key)))
      throw new TypeError(`${name} expects only these options: ${allowed.join(", ")}`);
    return options;
  };
  const apply = body => tools.apply_patch("*** Begin Patch\n" + body + "*** End Patch");
  const exactTextAdd = (path, content) => {
    if (!content.isWellFormed()) throw new TypeError("expected well-formed UTF-8 text");
    return "*** Add File: " + path + "\n@@ codex-text " + JSON.stringify(content) + "\n";
  };

  const checksum = (path, if_sha256) => tools.inspect_files({
    operation: "checksum", arguments: {path, ...(if_sha256 === undefined ? {} : {if_sha256})},
  });
  const acquirePatchSources = async paths => {
    const sources = new Map();
    const observed = await Promise.allSettled(paths.map(path => checksum(path)));
    for (const [i, row] of observed.entries()) {
      const source = row.value;
      if (row.status !== "fulfilled" || !patchHash(source?.sha256) ||
          !patchPath(source.path) || publishedPathKey(source.path) === undefined ||
          typeof source.environment_id !== "string" ||
          source.environment_id !== observed[0]?.value?.environment_id)
        throw Object.assign(new Error("source checksum unavailable; no edit attempted"), {evidence: observed});
      sources.set(paths[i], source);
    }
    return sources;
  };

  Object.defineProperty(globalThis, "apply_literal_edits", {
    value: async function apply_literal_edits(from, to, files) {
      if (typeof from !== "string" || !from || typeof to !== "string" ||
          !Array.isArray(files) || !files.length || files.length > patchLimit)
        throw new TypeError("expected a nonempty search literal, replacement text and 1–64 file selections");
      const search = JSON.stringify(from), replacement = JSON.stringify(to);
      const edits = Array.from(files, file => {
        const { path, source_sha256, count = 1 } = file ?? {};
        if (!patchPath(path) || (source_sha256 !== undefined && !patchHash(source_sha256)) ||
            !Number.isSafeInteger(count) || count < 0)
          throw new TypeError("expected a patch-safe path, optional full source hash and nonnegative count");
        return {path, source_sha256, count};
      });
      // Exact preimages don't require delivery of the rest of a generated
      // bundle. Acquire the original-byte guard through the native checksum
      // owner; the normal patch owner still checks scope, revision, and count.
      const paths = [...new Set(edits.filter(edit => edit.source_sha256 === undefined).map(edit => edit.path))];
      const sources = paths.length ? await acquirePatchSources(paths) : new Map();
      const body = edits.map(({path, source_sha256, count}) => {
        const source = sources.get(path);
        return "*** Update File: " + (source_sha256 === undefined ? source.path : path) +
          "\n@@ codex-replace " + count + " sha256:" + (source_sha256 ?? source.sha256) +
          "\n-" + search + "\n+" + replacement + "\n";
      }).join("");
      const patch = await apply(body);
      if (patch.success !== true) return patch;

      const unverified = readback => Object.assign(
        new Error("patch succeeded but readback was not verified; do not retry"),
        {evidence: {patch, readback}},
      );
      if (!["committed", "unchanged"].includes(patch.outcome) || patch.changes_exact !== true ||
          !Array.isArray(patch.manifest) || typeof patch.environment_id !== "string")
        throw unverified(null);

      // Bind every requested hunk to the native final endpoint receipt. The
      // committed changes list omits no-ops and can contain intermediate writes.
      const covered = new Set();
      const readbackTargets = [];
      for (const entry of patch.manifest) {
        const ordinals = entry?.hunk_ordinals;
        const receipt = entry?.after;
        if (entry?.operation !== "update" || entry.role != null || entry.rolled_back !== false ||
            !["committed", "unchanged"].includes(entry.outcome) ||
            !Array.isArray(ordinals) || ordinals.length === 0 ||
            receipt?.state !== "present" || !patchHash(receipt.sha256) ||
            !Number.isSafeInteger(receipt.bytes) || receipt.bytes < 0)
          throw unverified(null);
        for (const ordinal of ordinals) {
          if (!Number.isSafeInteger(ordinal) || ordinal < 1 || ordinal > edits.length || covered.has(ordinal))
            throw unverified(null);
          covered.add(ordinal);
        }
        const edit = edits[ordinals[0] - 1];
        const source = edit.source_sha256 === undefined ? sources.get(edit.path) : undefined;
        readbackTargets.push({path: source?.path ?? edit.path, source, receipt});
      }
      if (covered.size !== edits.length) throw unverified(null);
      const reads = await Promise.allSettled(readbackTargets.map(async ({path, source, receipt}) => {
        const readback = await checksum(path, receipt.sha256);
        const key = publishedPathKey(readback.path);
        if (key === undefined ||
            (source && (publishedPathKey(source.path) !== key || source.environment_id !== patch.environment_id)) ||
            readback.environment_id !== patch.environment_id ||
            readback.unchanged !== true || readback.sha256 !== receipt.sha256 ||
            readback.bytes_hashed !== receipt.bytes)
          throw Object.assign(new Error("readback differs from the native receipt"), {evidence: readback});
        return readback;
      }));
      if (reads.some(row => row.status !== "fulfilled"))
        throw unverified(reads.map((row, index) => ({path: readbackTargets[index].path, ...row})));
      return {...patch, readbacks: reads.map(row => row.value)};
    },
  });

  // One builder for staging and publication. Staging resolves fresh literals
  // once. Publishing the resulting tuples never refreshes their guards.
  const planBuilder = {
    async prepare(options, preview = false) {
      const { update = [], replace = [], add = [], remove = [], guard = [] } =
        fileOptions("apply_patch_plan", options, ["update", "replace", "add", "remove", "guard"]);
      if (![update, replace, add, remove, guard].every(Array.isArray) ||
          (!update.length && !replace.length && !add.length && !remove.length) ||
          update.length + replace.length + add.length + 2 * remove.length + guard.length > patchLimit)
        throw new TypeError("expected 1–64 total edit and guard rows, including an edit");
      const tuple = (row, size) => {
        if (!Array.isArray(row) || row.length !== size || !patchPath(row[0]))
          throw new TypeError("expected a patch-safe path and exactly " + size + " tuple fields");
        return row;
      };
      // Capture the actual primitive values used to build the patch, not live
      // caller objects that may change during checksum acquisition or preflight.
      const draft = {guard: [], update: [], replace: [], add: [], remove: []};
      const plus = (lines, allowEmpty, saved) => {
        if (!Array.isArray(lines) || (!allowEmpty && !lines.length))
          throw new TypeError("expected replacement lines");
        return Array.from(lines, line => {
          if (typeof line !== "string" || /[\r\n\0]/.test(line))
            throw new TypeError("expected newline-free text lines");
          saved?.push(line);
          return "+" + line + "\n";
        }).join("");
      };
      const guards = Array.from(guard, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash)) throw new TypeError("expected a full dependency source hash");
        draft?.guard.push([path, hash]);
        return "*** Guard File: " + path + "\n*** Expect: sha256:" + hash + "\n";
      });
      // Keep the caller's draft order, but serialize each snapshot at its first
      // appearance. A new guard starts a new boundary even if an older hash
      // recurs later: ranges can chain, conflicting literal guards must fail.
      const updates = [];
      const latest = new Map();
      const appendChunk = (path, hash, chunk) => {
        const key = publishedPathKey(path) ?? path;
        let group = latest.get(key);
        if (!group || group.hash !== hash) {
          group = {hash, parts: ["*** Update File: " + path + "\n"]};
          latest.set(key, group);
          updates.push(group.parts);
        }
        group.parts.push(chunk);
      };
      const deletions = new Map();
      for (const [index, row] of update.entries()) {
        const [path, hash, start, end, lines] = tuple(row, 5);
        if (!patchHash(hash) || !Number.isSafeInteger(end) ||
            (start === "after" ? end < 0 : !Number.isSafeInteger(start) || start < 1 || end < start))
          throw new TypeError("expected a full source hash and an inclusive range or 'after' position");
        const saved = [];
        draft.update.push([path, hash, start, end, saved]);
        const header = "@@ codex-range " + start + ":" + end + " sha256:" + hash + "\n";
        if (!Array.isArray(lines) || (start === "after" && !lines.length))
          throw new TypeError("update[" + index + "][4] requires a line array; [] deletes an inclusive range only");
        const deleting = lines.length === 0;
        const body = plus(lines, deleting, saved);
        if (!body && !deleting) throw new TypeError("range deletion requires explicit []");
        if (body) {
          appendChunk(path, hash, header + body);
        } else {
          // Never send a bare header. Bind explicit '-' lines to the caller's
          // full guard; the patch owner checks both again at publication.
          const group = deletions.get(path) ?? {hash, ranges: []};
          if (group.hash !== hash) throw new TypeError("deletions require one original revision per file");
          deletions.set(path, group);
          appendChunk(path, hash, header);
          const {parts} = latest.get(publishedPathKey(path) ?? path);
          group.ranges.push({start, end, parts, position: parts.length - 1});
        }
      }
      // Native range and literal chunks cannot share a hunk.
      latest.clear();
      // Do not reinterpret a missing or invalid tuple guard as a fresh edit.
      // Only the distinct object form asks for a checksum at plan execution.
      const acquire = new Set();
      const literals = Array.from(replace, row => {
        const fresh = !Array.isArray(row);
        const [path, hash, from, to, count = 1] = fresh
          ? (() => {
              const item = fileOptions("replace", row, ["path", "from", "to", "count"]);
              return [item.path, undefined, item.from, item.to, item.count];
            })()
          : tuple(row, row?.length === 5 ? 5 : 4);
        if (!patchPath(path) || (!fresh && !patchHash(hash)) || typeof from !== "string" || !from ||
            typeof to !== "string" || !Number.isSafeInteger(count) || count < 0)
          throw new TypeError("expected a patch path, guarded tuple or fresh literal object, and nonnegative count");
        if (fresh && preview) throw new TypeError("preview needs guarded literal tuples");
        if (fresh) acquire.add(path);
        return {path, hash, from, to, count};
      });
      const additions = Array.from(add, row => {
        const [path, content] = tuple(row, 2);
        const saved = typeof content === "string" ? content : draft && [];
        draft?.add.push([path, saved]);
        return typeof content === "string"
          ? exactTextAdd(path, content)
          : "*** Add File: " + path + "\n" + plus(content, true, saved);
      });
      const removals = Array.from(remove, row => {
        const [path, hash] = tuple(row, 2);
        if (!patchHash(hash)) throw new TypeError("expected a full removal source hash");
        draft?.remove.push([path, hash]);
        guards.push("*** Guard File: " + path + "\n*** Expect: sha256:" + hash + "\n");
        return "*** Delete File: " + path + "\n";
      });
      const paths = preview ? [] : [...deletions.keys()];
      for (let i = 0; i < paths.length; i += 32) {
        const batch = paths.slice(i, i + 32);
        const rows = await read_files(batch, {
          intent: "exact",
          source_hashes: Object.fromEntries(batch.map(path => [path, deletions.get(path).hash])),
          line_ranges: Object.fromEntries(batch.map(path =>
            [path, deletions.get(path).ranges.map(({start, end}) => [start, end])])),
        });
        for (const row of rows) {
          if (row.status === "rejected") throw row.reason;
          const {ranges} = deletions.get(row.path);
          if (!row.value.selection_complete || row.value.line_windows.length !== ranges.length)
            throw new Error("incomplete deletion preimage: " + row.path);
          for (const [j, {start, end, parts, position}] of ranges.entries()) {
            const old = row.value.line_windows[j].text.replace(/\r?\n$/, "").split(/\r?\n/);
            // Generated deletion lines are logical preimages, not an
            // explicit request to remove the file's UTF-8 signature.
            if (start === 1) old[0] = old[0].replace(/^\uFEFF/, "");
            if (old.length !== end - start + 1 || old.some(line => /[\r\0]/.test(line)))
              throw new Error("invalid deletion preimage: " + row.path);
            parts[position] += old.map(line => "-" + line + "\n").join("");
          }
        }
      }
      const sources = acquire.size ? await acquirePatchSources([...acquire]) : new Map();
      for (let {path, hash, from, to, count} of literals) {
        // Bind matching fresh and guarded spellings to the same resolved path
        // in both the wire patch and the draft. Never refresh a supplied hash.
        const source = sources.get(path);
        if (source) {
          path = source.path;
          hash ??= source.sha256;
        }
        draft.replace.push([path, hash, from, to, count]);
        appendChunk(path, hash, "@@ codex-replace " + count + " sha256:" + hash +
          "\n-" + JSON.stringify(from) + "\n+" + JSON.stringify(to) + "\n");
      }
      const body = [...guards, ...updates.map(parts => parts.join("")), ...additions, ...removals].join("");
      return {body, draft};
    },
  };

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

  // A live byte-range read has a revision and file size, not a snapshot SHA.
  // Ask past EOF for the empty file: the native selector itself must be nonempty.
  const rawByteLimit = 64 * 1024;
  const smallBytes = expected => {
    if (typeof expected === "string" && expected.length <= rawByteLimit && expected.isWellFormed())
      expected = new TextEncoder().encode(expected);
    if (!(expected instanceof Uint8Array) || expected.length > rawByteLimit)
      throw new TypeError("expected at most 64 KiB of UTF-8 text or bytes");
    return expected;
  };
  const readRawHex = (path, end) =>
    tools.read_file({ path, encoding: "hex", selectors: [{kind:"bytes", start:0, end}] });
  const coversRawHex = (r, size) => {
    const row = r.results?.[0];
    return r.read_mode === "byte_ranges" && r.selector_coordinate_space === "source_bytes" &&
      r.complete === true && Number.isSafeInteger(size) && size >= 0 && size <= rawByteLimit &&
      Number.isSafeInteger(r.file_bytes) && r.file_bytes >= size && r.results?.length === 1 && row?.status === "ok" &&
      row.complete === true && row.canonical_range?.start === 0 && row.canonical_range?.end === size &&
      row.exact_bytes === size && typeof row.data_hex === "string" && row.data_hex.length === size * 2;
  };
  const completeRawHex = (r, size) => r.file_bytes === size && coversRawHex(r, size);
  const rawIdentity = r => ({ path: r.path, environment_id: r.environment_id, bytes: r.file_bytes,
    file_revision: r.file_revision, readback_sha256: r.readback_sha256 });
  const verifyBytes = async (path, bytes, helper, branch) => {
    // Capture the expectation before yielding; callers may mutate a Uint8Array.
    const size = bytes.length;
    const hex = Uint8Array.prototype.toHex.call(bytes);
    const r = await nativeCall(helper, branch, () => readRawHex(path, Math.max(1, size)));
    const end = Math.min(r.file_bytes, Math.max(1, size));
    if (!coversRawHex(r, end))
      throw Object.assign(new Error("complete file bytes did not match"), { evidence: r });
    const actual = r.results[0].data_hex;
    if (r.file_bytes !== size || actual !== hex) {
      const error = Object.assign(new Error("complete file bytes did not match"), { evidence: r });
      // A longer file need not be reread: this range covers the common prefix.
      // Compare the captured expectation, not the caller's potentially mutated array.
      if (!/[^0-9a-f]/.test(actual)) {
        const mismatch = { expectedSize: size, actualSize: r.file_bytes };
        for (let i = 0; i < Math.min(hex.length, actual.length); i += 2) {
          if (hex[i] === actual[i] && hex[i + 1] === actual[i + 1]) continue;
          Object.assign(mismatch, { offset: i / 2, expectedByte: parseInt(hex.slice(i, i + 2), 16),
            actualByte: parseInt(actual.slice(i, i + 2), 16) });
          break;
        }
        error.mismatch = mismatch;
      }
      throw error;
    }
    if (!patchHash(r.readback_sha256))
      throw Object.assign(new Error("complete file readback did not return its SHA-256"), { evidence: r });
    return rawIdentity(r);
  };
  Object.defineProperty(globalThis, "read_verified_prefix", {
    value: owned(async (helper, path, options = {}) => {
      const { source_sha256, length = 3 } =
        fileOptions("read_verified_prefix", options, ["source_sha256", "length"]);
      if (typeof path !== "string" || !path || !patchHash(source_sha256) ||
          !Number.isSafeInteger(length) || length < 1 || length > 64)
        throw new TypeError("expected a file path, full original-byte source SHA-256 and 1–64 prefix bytes");
      // Only a complete encoded range has a native full-original-byte digest.
      const r = await nativeCall(helper, 0, () => readRawHex(path, rawByteLimit));
      if (!completeRawHex(r, r.file_bytes) || r.readback_sha256 !== source_sha256)
        throw Object.assign(new Error("raw prefix could not be bound to the expected source SHA-256"),
          { evidence: r });
      return { ...rawIdentity(r), data_hex: r.results[0].data_hex.slice(0, length * 2) };
    }, "read_verified_prefix"),
  });
  // A matched native absence probe observes the exact directory entry. A
  // timeout, cancellation or error is unknown, never a proof of absence.
  Object.defineProperty(globalThis, "verify_paths_absent", {
    value: async function verify_paths_absent(paths, options = {}) {
      const { timeout_ms = 1000 } = fileOptions("verify_paths_absent", options, ["timeout_ms"]);
      if (!Array.isArray(paths) || paths.length < 1 || paths.length > 32 ||
          !Array.from(paths).every(p => typeof p === "string" && p && !p.includes("\0")) ||
          !Number.isSafeInteger(timeout_ms) || timeout_ms < 1 || timeout_ms > 300000)
        throw new TypeError("expected 1–32 exact local paths and a bounded observation timeout");
      const names = Array.from(paths);
      const observed = await Promise.allSettled(names.map(async path => {
        const result = await tools.inspect_files({operation: "wait",
          arguments: {path, condition: "absent", timeout_ms}});
        if (result.path !== path || result.status !== "matched")
          throw Object.assign(new Error("absence not established for " + path + ": " + result.status), { evidence: result });
        return result;
      }));
      const failed = observed.flatMap((r, i) => r.status === "rejected" ? [i] : []);
      if (failed.length)
        throw Object.assign(new Error("absence not established: " + failed.map(i => names[i]).join(", ")),
          { evidence: observed });
      return observed.map(r => r.value);
    },
  });
  Object.defineProperty(globalThis, "verify_file_bytes", {
    value: owned(async (helper, path, expected) =>
      verifyBytes(path, smallBytes(expected), helper, 0), "verify_file_bytes"),
  });
  // The committed change inventory uses resolved native paths. Do not infer a
  // base for a relative path, match suffixes, case-fold names, or follow aliases.
  const publishedPathKey = path => {
    if (!patchPath(path) || !path.isWellFormed()) return undefined;
    const windows = /^[a-z]:[/\\]/i.test(path) || path.startsWith("\\\\");
    const normalized = windows ? path.replaceAll("\\", "/") : path;
    const drive = windows && /^[a-z]:\//i.test(normalized);
    const unc = windows && normalized.startsWith("//");
    if (!windows && (!normalized.startsWith("/") || normalized.startsWith("//"))) return undefined;
    const parts = normalized.slice(drive ? 3 : unc ? 2 : 1).split("/");
    if ((unc && (parts.length < 3 || parts[0] === "?")) ||
        parts.some(part => !part || part === "." || part === "..")) return undefined;
    return drive ? normalized[0].toUpperCase() + normalized.slice(1) : normalized;
  };

  Object.defineProperty(globalThis, "hash_files", {
    value: async function hash_files(paths) {
      const requested = Array.isArray(paths) && Array.from(paths);
      if (!requested || !requested.length || requested.length > 64 || !requested.every(patchPath))
        throw new TypeError("expected 1–64 file paths");
      const sources = await acquirePatchSources([...new Set(requested)]);
      return requested.map(path => ({ path, receipt: sources.get(path) }));
    },
  });

  Object.defineProperty(globalThis, "compare_files", {
    value: async function compare_files(pairs) {
      if (!Array.isArray(pairs) || !pairs.length || pairs.length > 32)
        throw new TypeError("expected 1–32 file pairs");
      const paths = Array.from(pairs, pair => {
        if (!Array.isArray(pair) || pair.length !== 2) throw new TypeError("expected two paths");
        return [pair[0], pair[1]];
      });
      const files = await hash_files(paths.flat());
      return paths.map((_, i) => {
        const left = files[2 * i], right = files[2 * i + 1];
        return { left, right, same_bytes: left.receipt.sha256 === right.receipt.sha256 &&
          left.receipt.bytes_hashed === right.receipt.bytes_hashed };
      });
    },
  });

  // Match the native counted-replacement model: every site is located on
  // the same original image, even when a replacement contains another term.
  const previewReplacements = (before, edits) => {
    if (!Array.isArray(before) || !before.length || before.length > 32 ||
        !Array.isArray(edits) || !edits.length || edits.length > patchLimit)
      throw new TypeError("expected 1–32 originals and 1–64 replacements");
    const files = new Map(), endpoints = new Set();
    for (const row of before) {
      const { path } = row;
      const original = full_read_text(row);
      const r = row.value.initial;
      const key = publishedPathKey(r.path);
      if (!key || !patchPath(path) || files.has(path) || endpoints.has(key) || r.git_source || r.module_resolution ||
          !patchHash(r.source_sha256) || !(r.readback_sha256 === r.source_sha256 ||
            (r.snapshot_original_utf8 === true && (r.canonical_sha256 ?? r.source_sha256) === r.source_sha256)))
        throw new TypeError("expected distinct live original UTF-8 files");
      endpoints.add(key);
      files.set(path, { original, key, hash: r.source_sha256, sites: [] });
    }
    let remainingSites = 100000, remainingChars = 8 * 1024 * 1024;
    const replace = Array.from(edits, (item, index) => {
      if (!Array.isArray(item) || (item.length !== 3 && item.length !== 4))
        throw new TypeError("expected [path,from,to,count=1]");
      const [path, from, to, count = 1] = item;
      const file = files.get(path);
      if (!file || typeof from !== "string" || !from || !from.isWellFormed() ||
          typeof to !== "string" || !to.isWellFormed() || from === to ||
          !Number.isSafeInteger(count) || count < 1)
        throw new TypeError("preview_replacements edits[" + index + "] for " + path +
          ": expected an original path, distinct literals and positive count");
      const { original, sites } = file;
      let found = 0;
      for (let at = original.indexOf(from); at >= 0; at = original.indexOf(from, at + from.length)) {
        if (--remainingSites < 0) throw new RangeError("too many replacement sites");
        sites.push({ at, end: at + from.length, to });
        ++found;
      }
      if (found !== count) throw new Error("literal count mismatch in " + path + ": expected " + count + ", found " + found);
      return [path, file.hash, from, to, count];
    });
    const guard = [];
    for (const [path, file] of files) {
      if (file.sites.length) continue;
      guard.push([path, file.hash]);
      files.delete(path);
    }
    if (guard.length + replace.length > patchLimit) throw new RangeError("too many edits and guards");
    const expected = Array.from(files, ([path, { original, hash, key, sites }]) => {
      const parts = [];
      let offset = 0;
      for (const { at, end, to } of sites.sort((a, b) => a.at - b.at)) {
        if (at < offset) throw new Error("overlapping replacements: " + path);
        remainingChars -= at - offset + to.length;
        if (remainingChars < 0) throw new RangeError("preview exceeds 8 Mi UTF-16 units");
        parts.push(original.slice(offset, at), to);
        offset = end;
      }
      remainingChars -= original.length - offset;
      if (remainingChars < 0) throw new RangeError("preview exceeds 8 Mi UTF-16 units");
      parts.push(original.slice(offset));
      const text = parts.join("");
      if (text === original) throw new Error("unchanged original: " + path);
      return { path, key, source_sha256: hash, text };
    });
    return { plan: { replace, ...(guard.length && {guard}) }, expected };
  };
  Object.defineProperty(globalThis, "preview_replacements", { value: previewReplacements });

  // Validate the same tuples as publication. No fresh guards, reads or
  // filesystem assertions: creates and dependencies still require admission.
  Object.defineProperty(globalThis, "preview_patch_plan", {
    value: async function preview_patch_plan(plan, before = Array.from(originals.values(), v => v.row)) {
      const {draft} = await planBuilder.prepare(plan, true);
      const rows = new Map(), endpoints = new Set(), kinds = new Map();
      for (const row of before) {
        if (rows.has(row.path)) throw new Error("ambiguous original: " + row.path);
        rows.set(row.path, row);
      }
      const claim = (kind, path, hash) => {
        const row = rows.get(path), initial = row?.value?.initial;
        if (kind !== "add" && (!initial || initial.git_source || initial.module_resolution ||
            initial.source_sha256 !== hash || snapshotBytes(full_read_text(row)) !== hash))
          throw new Error("missing or stale original: " + path);
        if (!kinds.has(path)) {
          const key = (initial?.path ?? path).replaceAll("\\", "/").toLowerCase();
          if (endpoints.has(key)) throw new Error("aliased endpoint: " + path);
          endpoints.add(key);
          kinds.set(path, kind);
        } else if (kinds.get(path) !== kind || !["replace","update"].includes(kind))
          throw new Error("conflicting plan rows: " + path);
        return row;
      };
      for (const kind of ["guard","remove","replace","update","add"])
        for (const [path, hash] of draft[kind]) claim(kind, path, hash);
      const selected = kind => Array.from(kinds).filter(([,k]) => k === kind).map(([p]) => rows.get(p));
      const expected = [];
      if (draft.update.length) expected.push(...source_batch(selected("update")).previewRanges(
        draft.update.map(([p,,...rest]) => [p,...rest])).expected);
      if (draft.replace.length) expected.push(...previewReplacements(selected("replace"),
        draft.replace.map(([p,,...rest]) => [p,...rest])).expected);
      for (const [path, content] of draft.add) {
        if (rows.has(path) && !rows.get(path)?.missing) throw new Error("create target exists: " + path);
        expected.push({path, text:typeof content === "string" ? content : content.map(line => line + "\n").join("")});
      }
      for (const [path, source_sha256] of draft.remove) expected.push({path, source_sha256, text:null});
      const files = expected.map(({path, source_sha256, text}) => {
        const preview_sha256 = text === null ? null : snapshotBytes(text);
        if (text !== null && (!text.isWellFormed() || !preview_sha256)) throw new Error("invalid or oversized preview: " + path);
        return {path, kind:kinds.get(path), before_sha256:source_sha256 ?? null, preview_sha256};
      });
      return {ok:true, plan:draft, expected, files};
    },
  });

  Object.defineProperty(globalThis, "review_replacements", {
    value: async function review_replacements(patch, before, edits) {
      // Regenerate the expected bytes, never trust a caller-edited preview.
      let review;
      try {
        const { expected } = previewReplacements(before, edits);
        review = await review_patch(patch, before);
        const targets = new Map(expected.map(file => [file.key, file]));
        if (review.readbacks.length !== targets.size) throw new Error("incomplete change inventory");
        for (const row of review.readbacks) {
          const key = publishedPathKey(row.value.initial.path);
          const target = targets.get(key);
          if (!target || full_read_text(row) !== target.text)
            throw new Error("unexpected postimage: " + row.path);
          targets.delete(key);
        }
        return { review, exact_postimages: true };
      } catch (cause) {
        throw Object.assign(new Error("replacement review unverified; do not replay the write: " + cause.message,
          { cause }), { evidence: { patch, before, review, failure: cause.evidence } });
      }
    },
  });

  const reviewBudget = () => ({sections:128, remaining:32768});
  const hunkHeader = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@$/;
  const sectionList = budget => {
    const sections = [];
    let omitted = 0;
    const append = (before, after) => {
      if (!budget.sections) { omitted++; return; }
      budget.sections--;
      const size = before.text.length + after.text.length;
      const include = size <= budget.remaining;
      if (include) budget.remaining -= size;
      const side = ({start, count, text}) => ({start, count, ...(include && {text})});
      sections.push({before:side(before), after:side(after), text_included:include});
    };
    return {
      append,
      finish: () => ({complete:!omitted && sections.every(s => s.text_included), omitted, sections}),
    };
  };

  // KDA CurrentHunk, paired for both sides of KD4's tracked, LF-framed diff.
  // Consume records by header counts: "+++ " inside a hunk is still an addition.
  const changedSections = diff => {
    const result = sectionList(reviewBudget());
    const incomplete = () => ({complete:false, reason:"invalid or incomplete tracked diff", sections:[]});
    if (!diff.endsWith("\n")) return incomplete();
    let left, right, last;
    const flush = () => {
      if (left.count || right.count) result.append(left, right);
      left = {start:left.start + left.count, count:0, text:"", remaining:left.remaining};
      right = {start:right.start + right.count, count:0, text:"", remaining:right.remaining};
      last = undefined;
    };
    const side = (start, count = "1") => ({
      start:Number(start) + (count === "0" ? 1 : 0), remaining:Number(count), count:0, text:"",
    });
    for (const [line] of diff.matchAll(/[^\n]*\n/g)) {
      if (line === "\\ No newline at end of file\n") {
        if (!last) return incomplete();
        if (last !== "context") last.text = last.text.slice(0,-1);
        last = undefined;
        continue;
      }
      if (left && (left.remaining || right.remaining)) {
        if (line[0] === " ") {
          if (!left.remaining || !right.remaining) return incomplete();
          flush();
          left.remaining--; right.remaining--;
          left.start++; right.start++;
          last = "context";
        } else {
          if (line[0] !== "-" && line[0] !== "+") return incomplete();
          if (line[0] === "-" && right.count) flush();
          last = line[0] === "-" ? left : right;
          if (!last.remaining) return incomplete();
          last.remaining--;
          last.count++;
          last.text += line.slice(1);
        }
        continue;
      }
      if (line.startsWith("@@ ")) {
        const match = hunkHeader.exec(line.slice(0,-1));
        if (!match) return incomplete();
        if (left) flush();
        left = side(match[1], match[2]);
        right = side(match[3], match[4]);
        if (!left.start || !right.start || !left.remaining && !right.remaining ||
            !Number.isSafeInteger(left.start + left.remaining) ||
            !Number.isSafeInteger(right.start + right.remaining)) return incomplete();
      } else if (left || line.startsWith("@@")) return incomplete();
    }
    if (left) {
      if (left.remaining || right.remaining) return incomplete();
      flush();
    }
    // A rename without content changes or an empty file can have no hunks.
    if (!left && !diff.includes("\nsimilarity index 100%\n") &&
        !/\n(?:new|deleted) file mode /.test(diff)) return incomplete();
    return result.finish();
  };

  // Restore only derived history views. No snapshot row, native receipt,
  // freshness or proof survives through this optional presentation recipe.
  const rememberHistory = registerCommandEvidence.installHistory((result, hidden) => {
    const all = [];
    let index = 0;
    const attach = file => {
      const diff = file.diff;
      Object.defineProperty(file, "changed", {get: () => changedSections(diff)});
      all.push(file);
    };
    for (const file of result.files) {
      if (!file.diff_omitted) attach(file);
      else {
        const diff = hidden[index++];
        const full = {path:file.path, before:file.before, after:file.after, diff};
        attach(full);
        Object.defineProperties(file, {diff:{value:diff}, changed:{get: () => full.changed}});
      }
    }
    for (; index < hidden.length; index++) {
      const [before, after, diff] = hidden[index];
      attach({path:after, before, after, diff});
    }
    Object.defineProperty(result, "all_files", {value:all});
    rememberHistory(result, hidden);
  });
  Object.defineProperty(globalThis, "diff_turn_changes", {
    value: async function diff_turn_changes(paths) {
      if (paths !== undefined && (!Array.isArray(paths) || !paths.length || !paths.every(patchPath)))
        throw new TypeError("expected nonempty workspace-relative paths or omit paths");
      const requested = paths && new Set(paths.map(path => path.replaceAll("\\", "/").replace(/^\.\//, "")));
      const [row] = await read_files(["context:turn-diff"], {full:true});
      const snapshot = JSON.parse(full_read_text(row));
      if (snapshot.scope !== "tracked_patch_history" || snapshot.current_source_verified !== false ||
          row.value.initial.environment_id !== "host-context" || !Array.isArray(snapshot.files))
        throw Object.assign(new Error("tracked patch history unavailable"), {evidence:row});
      // Match review_patch's text budget; the complete historical row
      // remains available for omitted diffs without another acquisition.
      let remaining = 32768;
      const missing = new Set(requested);
      const files = [], all_files = [];
      let omitted = 0, omitted_bodies = 0;
      for (const {before, after, diff} of snapshot.files) {
        if (typeof before !== "string" || typeof after !== "string" || typeof diff !== "string")
          throw Object.assign(new Error("invalid tracked patch entry"), {evidence:row});
        if (requested && !requested.has(before) && !requested.has(after)) continue;
        missing.delete(before);
        missing.delete(after);
        const file = {path:after, before, after, diff};
        Object.defineProperty(file, "changed", {get: () => changedSections(diff)});
        all_files.push(file);
        if (files.length >= 128) { omitted++; continue; }
        if (diff.length <= remaining) {
          remaining -= diff.length;
          files.push(file);
        } else {
          // Bound serialization, not access. Keep even a single oversized hunk
          // available in this cell without another read at a different revision.
          omitted_bodies++;
          files.push(Object.defineProperties({path:after, before, after, diff_omitted:true}, {
            diff:{value:diff}, changed:{get: () => file.changed},
          }));
        }
      }
      const complete = !missing.size && !omitted && !omitted_bodies;
      const result = {...snapshot, files, complete, omitted, omitted_bodies, unmatched:[...missing]};
      if (omitted || omitted_bodies)
        result.recovery = "Use result.all_files for all matched bodies; history only. Check availability after load.";
      Object.defineProperties(result, {snapshot:{value:row}, all_files:{value:all_files}});
      const hidden = [];
      for (let i = 0; i < all_files.length; i++) {
        const {before, after, diff} = all_files[i];
        if (i >= files.length) hidden.push([before, after, diff]);
        else if (files[i].diff_omitted) hidden.push(diff);
      }
      rememberHistory(result, hidden);
      return result;
    },
  });

  // Use the mutation owner's paired hunk coordinates. Matching equal-looking
  // lines here could move a change to the wrong occurrence in repeated code.
  const reviewCursor = content => {
    let line = 1, offset = 0;
    const advance = target => {
      if (target < line) throw new Error("unordered native patch sections");
      while (line < target) {
        if (offset >= content.length) throw new Error("patch section exceeds snapshot");
        const next = content.indexOf("\n", offset);
        offset = next < 0 ? content.length : next + 1;
        line++;
      }
      return offset;
    };
    return {
      take(start, count) {
        // Unified diffs name the preceding line for a zero-length side.
        const previous = offset;
        if (!count) start++;
        const first = advance(start);
        const end = advance(start + count);
        return { gap: content.slice(previous, first), start, count, text: content.slice(first, end) };
      },
      rest: () => content.slice(offset),
    };
  };
  // Index exact LF-framed windows in both whole snapshots, including unchanged
  // regions. Repeated windows cannot establish a unique relocation.
  const preservationMap = (original, current, sections) => {
    const width = 8;
    if (!sections.some(s => s.before.count >= width) ||
        !sections.some(s => s.after.count >= width)) return;
    if (original.length + current.length > 1024 * 1024)
      return {unavailable:"snapshot size; review both sides"};
    const unique = content => {
      const lines = content.match(/[^\n]*\n|[^\n]+$/g) ?? [];
      const windows = new Map();
      if (lines.length > 50000) return;
      for (let i = 0; i + width <= lines.length; ++i) {
        const key = lines.slice(i, i + width).join("");
        windows.set(key, windows.has(key) ? 0 : i + 1);
      }
      return windows;
    };
    const left = unique(original), right = unique(current);
    if (!left || !right) return {unavailable:"line limit; review both sides"};
    const added = new Set(), removed = new Set();
    for (const {after} of sections)
      for (let i = after.start; i + width <= after.start + after.count; i++) added.add(i);
    for (const {before} of sections)
      for (let i = before.start; i + width <= before.start + before.count; i++)
        removed.add(i);
    const blocks = [];
    for (const [key, after] of right) {
      const before = left.get(key);
      if (!added.has(after) || !removed.has(before) || before === after) continue;
      const last = blocks.at(-1);
      if (last && last.after + last.lines >= after &&
          last.before - last.after === before - after) {
        last.lines = after - last.after + width;
      } else {
        if (blocks.length >= 128) return {unavailable:"block limit; review both sides"};
        blocks.push({before, after, lines:width});
      }
    }
    const relocated = blocks;
    if (relocated.length)
      return {relocated, review:"Identical lines only; check scope, ordering and behavior."};
  };
  const reviewSections = (change, original, current, budget, edits = false) => {
    const left = reviewCursor(original), right = reviewCursor(current);
    const result = sectionList(budget);
    // Retain changes excluded by the shared display budget. This is snapshot
    // evidence only; never promote a partial preview to a complete one.
    const captured = [];
    const append = (before, after) => {
      if (before.gap !== after.gap || before.text === after.text)
        throw new Error("native patch coordinates do not cover the observed changes");
      if (edits) captured.push({before, after,
        visible:budget.sections > 0 && before.text.length + after.text.length <= budget.remaining});
      result.append(before, after);
    };
    if (change.kind === "delete") {
      if (original) {
        let count = original.endsWith("\n") ? 0 : 1;
        for (const _ of original.matchAll(/\n/g)) count++;
        append(left.take(1, count), right.take(0, 0));
      }
    } else if (change.move_path && original === current) {
      // A pure rename has no content hunks.
    } else if (change.kind === "add") {
      if (current) {
        let count = current.endsWith("\n") ? 0 : 1;
        for (const _ of current.matchAll(/\n/g)) count++;
        append(left.take(0, 0), right.take(1, count));
      }
    } else {
      if (change.diff_format !== "hunk_headers" || change.diff_complete !== true ||
          !change.unified_diff?.endsWith("\n"))
        return {complete:false, reason:"missing or truncated native hunk headers", sections:[]};
      for (const header of change.unified_diff.slice(0, -1).split("\n")) {
        const match = hunkHeader.exec(header);
        if (!match) throw new Error("invalid native patch coordinates");
        append(left.take(Number(match[1]), Number(match[2] ?? 1)),
          right.take(Number(match[3]), Number(match[4] ?? 1)));
      }
      if (left.rest() !== right.rest()) throw new Error("uncovered change after native patch sections");
    }
    const view = result.finish();
    if (edits) {
      const side = ({start, count, text}) => ({start, count, text});
      if (!view.complete) {
        view.remaining = captured.filter(s => !s.visible)
          .map(({before, after}) => ({before:side(before), after:side(after)}));
        registerCommandEvidence.boundReviewDisplay(view);
      }
      if (change.kind === "update") {
        const preservation = preservationMap(original, current, captured);
        if (preservation) view.preservation = preservation;
      }
    }
    return view;
  };

  registerCommandEvidence.installReviewDisplay((file, changed) => {
    // A complete changed view covers every edit even when context was
    // clipped. Keep both original views and their independent limits.
    if (!changed.complete) return;
    const {sections, ...summary} = file;
    const missing = sections.filter(s => !s.text_included)
      .map(({before, after}) => [before.start, before.count, after.start, after.count]);
    return {...summary, changed_complete:true, changed_sections:changed.sections,
      ...(missing.length && {missing_ranges:"[before start,count,after start,count]", missing_context:missing})};
  });

  // Scratch files stay inside the ordinary guarded patch and mutation ledger.
  // Only this cell's confirmed creates may be removed, never a discovered file.
  const scratch = new Map();
  const scratchPath = name => {
    if (typeof name !== "string" || name.length > 200 ||
        name.split(/[\\/]/).some(part => !/^[a-zA-Z0-9_-][a-zA-Z0-9._-]*$/.test(part) ||
          part.endsWith(".") || /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|$)/i.test(part)))
      throw new TypeError("expected a relative scratch filename without traversal or device names");
    return ".local/scratch/" + name.replaceAll("\\", "/");
  };
  const writeScratch = async files => {
    if (!Array.isArray(files) || !files.length || files.length > 32)
      throw new TypeError("expected 1–32 scratch files");
    const add = files.map(({path, content}) => {
      if (typeof content !== "string" || !content.isWellFormed()) throw new TypeError("expected UTF-8 content");
      return [scratchPath(path), content];
    });
    const hashes = add.map(([,content]) => snapshotBytes(content));
    if (hashes.some(hash => !patchHash(hash)) || new Set(add.map(([p]) => p.toLowerCase())).size !== add.length)
      throw new Error("oversized or duplicate scratch file");
    const patch = await apply_patch_plan({add});
    if (!patch.success || !patch.changes_exact || patch.outcome !== "committed" ||
        patch.changes.length !== add.length || patch.changes.some((change,i) =>
          change.kind !== "add" || change.write_receipt?.sha256 !== hashes[i]))
      throw Object.assign(new Error("scratch creation unverified; reconcile receipt, do not replay"), {evidence:patch});
    add.forEach(([path],i) => scratch.set(path, hashes[i]));
    return patch;
  };
  const removeScratch = async names => {
    const targets = names === undefined ? [...scratch.keys()] : names.map(scratchPath);
    if (!targets.length) return;
    const remove = targets.map(path => {
      if (!scratch.has(path)) throw new Error("not a scratch create owned by this cell: " + path);
      return [path, scratch.get(path)];
    });
    const patch = await apply_patch_plan({remove});
    if (!patch.success || !patch.changes_exact || patch.outcome !== "committed" ||
        patch.changes.length !== remove.length || patch.changes.some(change => change.kind !== "delete"))
      throw Object.assign(new Error("scratch cleanup unverified; reconcile changed paths"), {evidence:patch});
    targets.forEach(path => scratch.delete(path));
    return patch;
  };
  Object.defineProperty(globalThis, "write_scratch_files", {value:writeScratch});
  Object.defineProperty(globalThis, "remove_scratch_files", {value:removeScratch});
  Object.defineProperty(globalThis, "with_scratch_files", {
    value: async (files, work) => {
      if (typeof work !== "function") throw new TypeError("expected a scratch consumer");
      const batch = files.map(({path,content}) => ({path,content}));
      const names = batch.map(file => file.path);
      await writeScratch(batch);
      const [result] = await Promise.allSettled([Promise.resolve().then(() => work(".local/scratch"))]);
      try { await removeScratch(names); }
      catch (error) {
        throw Object.assign(new Error("scratch cleanup failed; do not replay work", {cause:error}),
          {evidence:{result, cleanup:error.evidence}});
      }
      if (result.status === "rejected") throw result.reason;
      return result.value;
    },
  });

  // Keep bounded row references here and exact historical bytes in the host.
  const originals = new Map();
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
    originals.set(key, {bytes:s.canonical_bytes, row, request:row.path, path:s.path,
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
          if (changed.remaining) file.remaining_changes = changed.remaining.length;
          if (changed.preservation) file.preservation = changed.preservation;
          return registerCommandEvidence.reviewView(file, "changed", changed, change.kind === "update" && changed.complete);
        });
        if (endpoints.size) throw new Error("unmatched publication endpoints");
        // Keep complete, reusable rows available without echoing entire files.
        return registerCommandEvidence.reviewView({operation_id, outcome, environment_id:environment,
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

  Object.defineProperty(globalThis, "verify_published_bytes", {
    value: owned(async (helper, patch, expected) => {
      const noReads = () => Array.isArray(expected) && expected.length <= 32
        ? Array.from(expected, row => ({ path: Array.isArray(row) ? row[0] : undefined, status: "not_read" }))
        : [];
      const fail = (message, details, cause) => Object.assign(new Error(message, { cause }),
        { evidence: { patch, ...details } });
      // Checking native extraction identity also detects edits to the receipt.
      let provenance;
      try {
        ({ provenance } = extract_result(patch, {
          fields: [{ name: "operation_id", pointer: "/operation_id" }], format: "text",
        }));
      } catch (cause) {
        throw fail("an unmodified native apply_patch receipt is required", { readbacks: noReads() }, cause);
      }
      if (provenance.tool?.name !== "apply_patch" || provenance.tool.namespace !== null ||
          patch.historical_receipt === true || patch.success !== true || patch.changes_exact !== true ||
          patch.outcome !== "committed" || !Array.isArray(patch.changes) ||
          typeof patch.environment_id !== "string" || !patch.environment_id)
        throw fail("publication was not confirmed by an exact committed patch; do not retry", {
          provenance, readbacks: noReads(),
        });

      if (!Array.isArray(expected) || !expected.length || expected.length > 32)
        throw fail("expected 1–32 [absolute path, text or bytes] declarations", { provenance });
      const pathIssues = [];
      const declared = new Set();
      const files = Array.from(expected, (row, index) => {
        const path = Array.isArray(row) ? row[0] : undefined;
        const key = publishedPathKey(path);
        if (!Array.isArray(row) || row.length !== 2 || key === undefined) {
          pathIssues.push({ index, path, error: "expected a complete absolute native file path and bytes" });
          return { path, key };
        }
        if (declared.has(key)) pathIssues.push({ index, path, error: "duplicate declared path" });
        declared.add(key);
        const file = { path, key };
        try { file.bytes = smallBytes(row[1]); }
        catch (cause) { pathIssues.push({ index, path, error: cause.message }); }
        return file;
      });

      const changes = new Map();
      for (const [index, change] of patch.changes.entries()) {
        const path = change?.path;
        const key = publishedPathKey(path);
        const write = change?.write_receipt;
        if (key === undefined || change.outcome !== "committed" || change.move_path !== null ||
            (change.kind !== "add" && change.kind !== "update") || !patchHash(write?.sha256) ||
            !Number.isSafeInteger(write.bytes) || write.bytes < 0) {
          pathIssues.push({ index, path, error: "not an exact committed add or update with written bytes" });
          continue;
        }
        if (changes.has(key)) pathIssues.push({ index, path, error: "duplicate native change path" });
        if (!declared.has(key)) pathIssues.push({ index, path, error: "native change was not declared" });
        changes.set(key, change);
      }
      for (const [index, file] of files.entries())
        if (file.key !== undefined && !changes.has(file.key))
          pathIssues.push({ index, path: file.path, error: "declared path has no matching native change" });
      if (pathIssues.length)
        throw fail("committed patch paths do not match the declared files; no readbacks attempted", {
          provenance, pathIssues, readbacks: files.map(({ path }) => ({ path, status: "not_read" })),
        });

      // The caller awaited the patch. Each branch reads the matched native
      // resolved local endpoint, never a guessed lookup path.
      const settled = await Promise.allSettled(files.map(async (file, branch) => {
        const change = changes.get(file.key);
        const readback = await verifyBytes(change.path, file.bytes, helper, branch);
        if (readback.environment_id !== patch.environment_id || publishedPathKey(readback.path) !== file.key)
          throw Object.assign(new Error("readback endpoint differs from the committed endpoint"), { evidence: readback });
        if (readback.bytes !== change.write_receipt.bytes || readback.readback_sha256 !== change.write_receipt.sha256)
          throw Object.assign(new Error("readback bytes differ from the committed write receipt"), { evidence: readback });
        return readback;
      }));
      const readbacks = settled.map((result, i) => result.status === "fulfilled"
        ? { path: files[i].path, status: "verified", readback_sha256: result.value.readback_sha256,
            readback: result.value }
        : { path: files[i].path, status: "unverified",
            error: result.reason?.tool_failure?.message ?? result.reason?.message ?? String(result.reason),
            ...(result.reason?.mismatch ? { mismatch: result.reason.mismatch } : {}),
            evidence: result.reason?.evidence ?? result.reason?.tool_failure ?? result.reason });
      if (readbacks.some(row => row.status !== "verified"))
        throw fail("patch committed; publication readbacks incomplete; do not retry", { provenance, readbacks });
      return { patch, readbacks };
    }, "verify_published_bytes"),
  });
  Object.defineProperty(globalThis, "create_verified_text", {
    value: owned(async (helper, path, content) => {
      if (!patchPath(path) || typeof content !== "string" || !content.isWellFormed())
        throw new TypeError("expected a patch-safe path and well-formed UTF-8 text");
      const bytes = smallBytes(content);
      const patch = await nativeCall(helper, 0, () => apply(exactTextAdd(path, content)));
      if (patch.success !== true || patch.changes_exact !== true || patch.outcome !== "committed")
        throw Object.assign(new Error("create was not confirmed; do not retry"), { evidence: patch });
      try {
        return { patch, readback: await verifyBytes(path, bytes, helper, 0) };
      } catch (cause) {
        throw Object.assign(new Error("create committed; readback did not verify it", { cause }),
          { evidence: { patch, readback: cause.evidence ?? cause } });
      }
    }, "create_verified_text"),
  });

  // Persist one already-selected exact log span without reacquiring the
  // artifact or treating its canonical size as the span's byte length.
  Object.defineProperty(globalThis, "save_selected_text", {
    value: owned(async (helper, selection, path, index = 0) => {
      if (!patchPath(path) || !path.isWellFormed() || !Number.isSafeInteger(index) || index < 0)
        throw new TypeError("expected a patch-safe destination and a native result index");
      const row = selection?.results?.[index];
      const start = row?.canonical_range?.start;
      const end = row?.canonical_range?.end;
      const content = row?.text;
      const fail = (message, cause, extra) => Object.assign(new Error(message, { cause }), {
        evidence: { selection, ...extra },
      });
      if (selection?.retained_artifact_complete !== true || row?.status !== "ok" || row.complete !== true ||
          !["lines", "bytes"].includes(row.selector?.kind) ||
          !Number.isSafeInteger(start) || start < 0 || !Number.isSafeInteger(end) || end < start ||
          end > selection.canonical_bytes || typeof content !== "string" || !content.isWellFormed() ||
          content.length > 1024 * 1024 || end - start > 1024 * 1024)
        throw fail("one exact retained UTF-8 selection of at most 1 MiB is required");

      let provenance;
      try {
        ({ provenance } = extract_result(selection, {
          fields: [{ name: "artifact_id", pointer: "/artifact_id" }], format: "text",
        }));
      } catch (cause) {
        throw fail("an unmodified native read_tool_output receipt is required", cause);
      }
      if (provenance.tool?.name !== "read_tool_output" || provenance.tool.namespace !== null)
        throw fail("an unmodified native read_tool_output receipt is required");

      const bytes = new TextEncoder().encode(content);
      if (bytes.length !== end - start)
        throw fail("selected text does not cover the declared byte span");

      const patch = await nativeCall(helper, 0, () => apply(exactTextAdd(path, content)));
      const change = patch.changes?.[0];
      if (patch.success !== true || patch.changes_exact !== true || patch.outcome !== "committed" ||
          patch.changes?.length !== 1 || change?.kind !== "add" || change.outcome !== "committed" ||
          publishedPathKey(change.path) === undefined ||
          typeof patch.environment_id !== "string" || !patch.environment_id ||
          change.write_receipt?.bytes !== bytes.length || !patchHash(change.write_receipt.sha256))
        throw fail("create was not confirmed by an exact native receipt; do not retry", undefined, { patch });

      let revision, readback, verified_bytes = 0;
      try {
        do {
          const offset = verified_bytes;
          const limit = Math.min(offset + rawByteLimit, bytes.length);
          const expected = Uint8Array.prototype.toHex.call(bytes.subarray(offset, limit));
          readback = await nativeCall(helper, 0, () => tools.read_file({
            path: change.path, encoding: "hex",
            ...(revision === undefined ? {} : { if_file_revision: revision }),
            selectors: [{ kind: "bytes", start: offset, end: Math.max(1, limit) }],
          }));
          const page = readback.results?.[0];
          if (readback.complete !== true || readback.read_mode !== "byte_ranges" ||
              readback.selector_coordinate_space !== "source_bytes" ||
              readback.environment_id !== patch.environment_id || readback.path !== change.path ||
              readback.file_bytes !== bytes.length || typeof readback.file_revision !== "string" ||
              !readback.file_revision || (revision !== undefined && revision !== readback.file_revision) ||
              readback.results?.length !== 1 || page?.status !== "ok" || page.complete !== true ||
              page.canonical_range?.start !== offset || page.canonical_range?.end !== limit ||
              page.exact_bytes !== limit - offset || page.data_hex !== expected)
            throw new Error("raw readback did not match the written span");
          revision = readback.file_revision;
          verified_bytes = limit;
        } while (verified_bytes < bytes.length);
        if (bytes.length <= rawByteLimit && readback.readback_sha256 !== change.write_receipt.sha256)
          throw new Error("complete raw readback digest differs from the write receipt");
      } catch (cause) {
        throw fail("create committed; raw readback did not verify it; do not retry", cause, {
          patch, readback, verified_bytes,
        });
      }
      const source = {
        artifact_id: selection.artifact_id, source_thread_id: selection.source_thread_id,
        canonical_range: { start, end }, historical_authenticity: selection.historical_authenticity,
      };
      return { patch, source, readback: { ...rawIdentity(readback), bytes: verified_bytes } };
    }, "save_selected_text"),
  });

  Object.defineProperty(globalThis, "create_verified_texts", {
    value: owned(async (helper, entries) => {
      if (!Array.isArray(entries) || !entries.length || entries.length > 32)
        throw new TypeError("expected 1–32 [path, text] pairs");
      const seen = new Set();
      let total = 0;
      const files = Array.from(entries, row => {
        if (!Array.isArray(row) || row.length !== 2)
          throw new TypeError("expected [path, text]");
        const [path, content] = row;
        if (!patchPath(path) || seen.has(path) || typeof content !== "string")
          throw new TypeError("expected distinct patch paths and UTF-8 strings");
        const bytes = smallBytes(content);
        total += bytes.length;
        if (total > 64 * 1024) throw new RangeError("batch exceeds 64 KiB");
        seen.add(path);
        return { path, bytes, hunk: exactTextAdd(path, content) };
      });
      const patch = await nativeCall(helper, 0, () => apply(files.map(file => file.hunk).join("")));
      if (patch.success !== true || patch.changes_exact !== true || patch.outcome !== "committed")
        throw Object.assign(new Error("batch create was not confirmed; do not retry"), { evidence: patch });
      if (helper !== undefined) observeHelper("helper_fork_after_patch", helper);
      const settled = await Promise.allSettled(
        files.map((file, branch) => verifyBytes(file.path, file.bytes, helper, branch)),
      );
      const readbacks = settled.map((result, i) => result.status === "fulfilled"
        ? { path: files[i].path, status: "verified", readback_sha256: result.value.readback_sha256,
            readback: result.value }
        : { path: files[i].path, status: "unverified", error: result.reason?.message ?? String(result.reason),
            ...(result.reason?.mismatch ? { mismatch: result.reason.mismatch } : {}),
            evidence: result.reason?.evidence ?? result.reason?.tool_failure ?? result.reason });
      if (readbacks.some(row => row.status !== "verified"))
        throw Object.assign(new Error("batch committed; readbacks incomplete"), { evidence: { patch, readbacks } });
      return { patch, readbacks };
    }, "create_verified_texts"),
  });

  // Explicit compensation for an existing, bounded UTF-8 file. It is a
  // second conditional patch, not a rollback of unknown effects or a transaction.
  Object.defineProperty(globalThis, "replace_with_compensation", {
    value: async function replace_with_compensation({ path, source_sha256, text, guard, check }) {
      if (!patchPath(path) || !patchHash(source_sha256) || typeof check !== "function" ||
          typeof text !== "string" || !text.length || !text.isWellFormed())
        throw new TypeError("expected a path, full source hash, nonempty UTF-8 text and a declared check");
      const newBytes = smallBytes(text);
      if (guard !== undefined && (!Array.isArray(guard) || guard.length > 63))
        throw new TypeError("guard must contain at most 63 read-only dependency rows");
      const guards = guard === undefined ? [] : Array.from(guard, row => Array.isArray(row) ? [...row] : row);
      const source = await readRawHex(path, rawByteLimit);
      if (!completeRawHex(source, source.file_bytes) || source.file_bytes === 0 ||
          source.readback_sha256 !== source_sha256)
        throw Object.assign(new Error("exact nonempty original bytes at the declared revision are required"), {
          evidence: source,
        });
      let preimage;
      try {
        preimage = new TextDecoder("utf-8", {fatal:true, ignoreBOM:true})
          .decode(Uint8Array.fromHex(source.results[0].data_hex));
      } catch (cause) {
        throw Object.assign(new Error("original bytes are not valid UTF-8", {cause}), {evidence: source});
      }
      if (preimage === text) return {status:"unchanged", readback:rawIdentity(source)};

      const committed = (patch, byteLength) => {
        const change = patch.changes?.[0];
        return patch.success === true && patch.changes_exact === true && patch.outcome === "committed" &&
          patch.environment_id === source.environment_id && patch.changes?.length === 1 &&
          change?.kind === "update" && change.move_path == null &&
          patchHash(change.write_receipt?.sha256) && change.write_receipt.bytes === byteLength
          ? change.write_receipt.sha256 : null;
      };
      const patch = await apply_patch_plan({guard:guards, replace:[[path, source_sha256, preimage, text]]});
      const postHash = committed(patch, newBytes.length);
      if (postHash === null)
        throw Object.assign(new Error("write not confirmed; do not retry or compensate"), {evidence: patch});

      let verdict, restore;
      try {
        // Only an explicit false reports the declared failure. A thrown or
        // indeterminate check does not authorize a compensating write.
        verdict = await check();
        if (verdict === true) {
          const readback = await verifyBytes(path, newBytes);
          if (readback.readback_sha256 === postHash && readback.environment_id === source.environment_id)
            return {status:"verified", patch, readback};
          throw Object.assign(new Error("readback does not bind to the committed revision"), {evidence: readback});
        }
        if (verdict !== false) throw new Error("check must return true or the declared failure false");
        restore = await apply_patch_plan({replace:[[path, postHash, text, preimage]]});
        if (committed(restore, source.file_bytes) !== source_sha256)
          throw new Error("compensation not confirmed; do not retry");
        const readback = await verifyBytes(path, smallBytes(preimage));
        if (readback.readback_sha256 !== source_sha256 || readback.environment_id !== source.environment_id)
          throw Object.assign(new Error("readback does not bind to the original revision"), {evidence: readback});
        return {status:"compensated", patch, restore, readback};
      } catch (cause) {
        throw Object.assign(new Error("write committed; workflow unsettled; do not retry", {cause}), {
          evidence: {patch, verdict, restore, failure: cause?.evidence ?? cause?.tool_failure ?? String(cause)},
        });
      }
    },
  });

  // Never substitute a combined display, a decoded pipe or the last poll's suffix.
  Object.defineProperty(globalThis, "save_command_streams", {
    value: async function save_command_streams(r, stdoutPath, stderrPath) {
      const terminal = r?.terminal ?? r;
      const streams = r?.stream_chunks_complete === true ? r : terminal;
      if (terminal?.execution_state !== "exited" || terminal.exit_code !== 0 || terminal.session_id != null ||
          terminal.error != null || terminal.tool_failure != null || terminal.process_exited !== true ||
          terminal.output_drained !== true || streams.streams_complete !== true || terminal.output_encoding != null ||
          streams.stream_chunks_complete !== true || streams.stream_ranges?.length !== 2)
        throw new Error("expected a successful command with complete separate UTF-8 streams");
      const entries = [[stdoutPath, streams.stdout], [stderrPath, streams.stderr]];
      for (const [i, [, content]] of entries.entries()) {
        const range = streams.stream_ranges[i];
        if (typeof content !== "string" || range?.start !== 0 || range.end !== smallBytes(content).length)
          throw new Error("stream text does not cover its original byte range");
      }
      return globalThis.create_verified_texts(entries);
    },
  });

  Object.defineProperty(globalThis, "ensure_json_value", {
    value: async function ensure_json_value({ path, pointer, value }) {
      if (!jsonScalar(value) || typeof path !== "string" || path.trim() !== path ||
          /[\r\n\0]/.test(path))
        throw new TypeError("expected a patch-safe path and a JSON scalar (numbers must be safe integers)");
      const before = await readJsonValue(path, pointer);
      const type = (scalar) => scalar === null ? "null" : typeof scalar;
      if (!jsonScalar(before.value) || type(before.value) !== type(value))
        throw new TypeError("replacement must match the existing JSON scalar type");
      const source_sha256 = before.result.source_sha256;
      if (typeof source_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(source_sha256))
        throw Object.assign(new Error("no current source identity"), { evidence: before.result });
      if (before.value === value) return { status: "unchanged", value, source_sha256 };

      const operation = JSON.stringify([{ op: "replace", path: pointer, value }]);
      const patch = await tools.apply_patch("*** Begin Patch\n*** Update File: " + path +
        "\n@@ codex-json sha256:" + source_sha256 + "\n+" + operation + "\n*** End Patch");
      if (patch.success !== true || patch.changes_exact !== true || patch.outcome !== "committed")
        throw Object.assign(new Error("guarded JSON update was not confirmed"), { evidence: patch });
      // Never retry the completed write, even when readback fails or disagrees.
      try {
        const after = await readJsonValue(path, pointer);
        if (after.value !== value) throw Object.assign(new Error("JSON value changed after update"), { evidence: after.result });
        return { status: "verified", value: after.value, source_sha256: after.result.source_sha256 };
      } catch (cause) {
        throw Object.assign(new Error("guarded JSON update committed; readback did not verify it", { cause }),
          { evidence: { patch, readback: cause.evidence } });
      }
    },
  });
  Object.defineProperty(globalThis, "emit_file_report", {
    value: async function emit_file_report({ path, pointer = "", fields, format = "json" }) {
      if (typeof path !== "string" || !path || !jsonPointer(pointer) || !Array.isArray(fields) ||
          fields.length < 1 || fields.length > 64 ||
          fields.some(field => !field || typeof field.name !== "string" || !jsonPointer(field.pointer)))
        throw new TypeError("expected a file, a JSON pointer, and 1–64 named fields with relative JSON pointers");
      // Ask the native index for each exact lexical address. Selecting only the
      // parent object could collapse duplicate keys before template extraction.
      const addresses = fields.map(field => pointer + field.pointer);
      const selectors = [...new Set(addresses)].map(pointer => ({ kind: "json_pointer", pointer }));
      const result = await tools.read_file({ path, selectors });
      const rows = result.results;
      if (result.complete !== true || rows?.length !== selectors.length ||
          rows.some(row => row.status !== "ok" || row.complete !== true || !Object.hasOwn(row, "value")))
        throw Object.assign(new Error("every report field requires a complete JSON selection"), { evidence: result });
      const indexes = new Map(rows.map((row, index) => [row.selector?.pointer, index]));
      if (addresses.some(address => !indexes.has(address)))
        throw Object.assign(new Error("report selection identity mismatch"), { evidence: result });
      let report;
      try {
        report = extract_result(result, {
          fields: fields.map(({ name }, index) => ({ name, pointer: `/results/${indexes.get(addresses[index])}/value` })),
          format,
        });
      } catch (error) {
        // Rendering failed, not acquisition. Keep the trusted native result
        // so a corrected declaration can use extract_result without another read.
        throw Object.assign(error, { evidence: result });
      }
      text(report.text);
      return report.provenance;
    },
  });
})();
