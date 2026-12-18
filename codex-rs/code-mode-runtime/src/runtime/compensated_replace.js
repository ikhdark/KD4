function installCompensatedReplace({patchPath, patchHash}, {
  rawByteLimit, smallBytes, readRawHex, completeRawHex, rawIdentity, verifyBytes,
}) {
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
}
