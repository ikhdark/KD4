function installFileBytes({owned, nativeCall, patchHash, fileOptions}) {
  const FileWaitStatus = Object.freeze({Matched: "matched"});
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
    capability("read_file")({ path, encoding: "hex", selectors: [{kind:"bytes", start:0, end}] });
  const coversRawHex = (r, size) => {
    const row = r.results?.[0];
    return r.read_mode === ReadMode.ByteRanges && r.selector_coordinate_space === "source_bytes" &&
      r.complete === true && Number.isSafeInteger(size) && size >= 0 && size <= rawByteLimit &&
      Number.isSafeInteger(r.file_bytes) && r.file_bytes >= size && r.results?.length === 1 && row != null &&
      selectorComplete(row) && row.canonical_range?.start === 0 && row.canonical_range?.end === size &&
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
    const mismatch = () => Object.assign(new Error("complete file bytes did not match"), { evidence: r });
    if (!coversRawHex(r, end)) throw mismatch();
    const actual = r.results[0].data_hex;
    if (r.file_bytes !== size || actual !== hex) {
      const error = mismatch();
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
        const result = await capability("inspect_files")({operation: "wait",
          arguments: {path, condition: "absent", timeout_ms}});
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
  Object.defineProperty(globalThis, "verify_file_bytes", {
    value: owned(async (helper, path, expected) =>
      verifyBytes(path, smallBytes(expected), helper, 0), "verify_file_bytes"),
  });
  return {rawByteLimit, smallBytes, readRawHex, completeRawHex, rawIdentity, verifyBytes};
}
