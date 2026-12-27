// Replace one bounded file and compensate only on an explicit negative verdict.
function installCompensatedReplace({patchPath, patchHash, publishPlan}, {
  rawByteLimit, smallBytes, readRawHex, completeRawHex, rawIdentity, verifyBytes,
}, applyInverse) {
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
      if (preimage === text) return {status:EditStatus.Unchanged, readback:rawIdentity(source)};

      const committed = (patch, byteLength) => {
        const change = patch.changes?.[0];
        return exactCommit(patch) &&
          patch.environment_id === source.environment_id && patch.changes?.length === 1 &&
          change?.kind === PatchChangeKind.Update && change.move_path == null &&
          patchHash(change.write_receipt?.sha256) && change.write_receipt.bytes === byteLength
          ? change.write_receipt.sha256 : null;
      };
      const patch = await publishPlan({guard:guards, replace:[[path, source_sha256, preimage, text]]});
      const postHash = committed(patch, newBytes.length);
      if (postHash === null)
        throw Object.assign(new Error("write not confirmed; do not retry or compensate"), {evidence: patch});

      const [endpoint, object] = patch.changes[0].write_receipt.publication ?? [];
      let verdict, restore;
      try {
        // Only an explicit false reports the declared failure. A thrown or
        // indeterminate check does not authorize a compensating write.
        verdict = await check();
        if (verdict === true) {
          const readback = await verifyBytes(path, newBytes);
          if (readback.readback_sha256 === postHash && readback.environment_id === source.environment_id)
            return {status:EditStatus.Verified, patch, readback};
          throw Object.assign(new Error("readback does not bind to the committed revision"), {evidence: readback});
        }
        if (verdict !== false) throw new Error("check must return true or the declared failure false");
        if (!endpoint || !object) throw new Error("missing native object identity; refusing compensation");
        restore = await applyInverse({replace:[[path, postHash, text, preimage]]},
          new Map([[path, [endpoint, object]]]));
        if (committed(restore, source.file_bytes) !== source_sha256)
          throw new Error("compensation not confirmed; do not retry");
        const readback = await verifyBytes(path, smallBytes(preimage));
        if (readback.readback_sha256 !== source_sha256 || readback.environment_id !== source.environment_id)
          throw Object.assign(new Error("readback does not bind to the original revision"), {evidence: readback});
        return {status:EditStatus.Compensated, patch, restore, readback};
      } catch (cause) {
        throw Object.assign(new Error("write committed; workflow unsettled; do not retry", {cause}), {
          evidence: {patch, verdict, restore, failure: cause?.evidence ?? cause?.tool_failure ?? String(cause)},
        });
      }
    },
  });
}
