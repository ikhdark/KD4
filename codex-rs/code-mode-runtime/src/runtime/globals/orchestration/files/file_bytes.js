// Compare whole small files by their exact bytes and prove that paths are absent.
function installFileBytes({nativeCall, patchHash}) {
  const FileWaitStatus = Object.freeze({Matched: "matched"});
  const absenceTimeoutMs = 1000;
  const rawByteLimit = 64 * 1024;
  const smallBytes = content => {
    const bytes = content.length <= rawByteLimit ? new TextEncoder().encode(content) : undefined;
    if (!bytes || bytes.length > rawByteLimit) throw new TypeError("expected at most 64 KiB of UTF-8 text");
    return bytes;
  };
  const verifyBytes = async (path, bytes, helper) => {
    const size = bytes.length;
    // Ask past EOF for the empty file: the native selector itself must be nonempty.
    const r = await nativeCall(helper, 0, () => capability("read_file")({
      path, encoding: "hex", selectors: [{kind: "bytes", start: 0, end: Math.max(1, size)}] }));
    const row = r.results?.[0];
    if (r.read_mode !== ReadMode.ByteRanges || r.selector_coordinate_space !== "source_bytes" || r.complete !== true ||
        r.file_bytes !== size || r.results?.length !== 1 || row == null || !selectorComplete(row) ||
        row.canonical_range?.start !== 0 || row.canonical_range?.end !== size || row.exact_bytes !== size ||
        row.data_hex !== bytes.toHex())
      throw Object.assign(new Error("complete file bytes did not match"), { evidence: r });
    if (!patchHash(r.readback_sha256))
      throw Object.assign(new Error("complete file readback did not return its SHA-256"), { evidence: r });
    return { path: r.path, bytes: r.file_bytes,
      file_revision: r.file_revision, readback_sha256: r.readback_sha256 };
  };
  // A matched native absence probe observes the exact directory entry. A
  // timeout, cancellation or error is unknown, never a proof of absence.
  Object.defineProperty(globalThis, "verify_paths_absent", {
    value: async function verify_paths_absent(paths) {
      if (!Array.isArray(paths) || paths.length < 1 || paths.length > 32 ||
          !Array.from(paths).every(p => typeof p === "string" && p && !p.includes("\0")))
        throw new TypeError("expected 1–32 exact local paths");
      const names = Array.from(paths);
      const observed = await Promise.allSettled(names.map(async path => {
        const result = await capability("inspect_files")({operation: "wait",
          arguments: {path, condition: "absent", timeout_ms: absenceTimeoutMs}});
        if (result.path !== path || result.status !== FileWaitStatus.Matched)
          throw Object.assign(new Error("absence not established for " + path + ": " + result.status), { evidence: result });
        return result;
      }));
      const failed = observed.flatMap((r, i) => r.status === BatchStatus.Rejected ? [i] : []);
      if (failed.length)
        throw Object.assign(new Error("absence not established: " + failed.map(i => names[i]).join(", ")),
          { evidence: observed });
      return observed.map(r => r.value);
    },
  });
  return {smallBytes, verifyBytes};
}
