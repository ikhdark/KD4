function installVerifiedFiles({
  owned, nativeCall, patchPath, patchHash, publishedPathKey, apply, exactTextAdd,
}, {smallBytes, verifyBytes, rawByteLimit, rawIdentity}) {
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
}

function installStreamSave({smallBytes}) {
  // Never substitute a combined display, a decoded pipe or the last poll's suffix.
  Object.defineProperty(globalThis, "save_command_streams", {
    value: async function save_command_streams(r, stdoutPath, stderrPath) {
      const terminal = r?.terminal ?? r;
      const streams = r?.stream_chunks_complete === true ? r : terminal;
      if (terminal?.execution_state !== "exited" || terminal.exit_code !== 0 || terminal.session_id != null ||
          r.ok === false || r.success === false || terminal.success === false || terminal.status_only === true ||
          terminal.session_capabilities?.shutdown === "shutdown_confirmed" ||
          (terminal.pending_deferred_completions != null && (!Array.isArray(terminal.pending_deferred_completions) ||
            terminal.pending_deferred_completions.length !== 0)) ||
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
}
