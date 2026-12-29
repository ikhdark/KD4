// Create one small text file and prove that the committed bytes are on disk.
function installVerifiedFiles({
  owned, nativeCall, patchPath, patchHash, publishedPathKey, apply, exactTextAdd,
}, {smallBytes, verifyBytes}) {
  // Read the native endpoint once and bind its bytes to the committed write, not just the input.
  const verifyWrite = async (patch, change, bytes, helper) => {
    const key = publishedPathKey(change.path);
    const {bytes: size, sha256} = change.write_receipt ?? {};
    if (key === undefined || change.outcome !== PatchOutcome.Committed ||
        change.move_path !== null || !patchHash(sha256) || !Number.isSafeInteger(size) || size < 0)
      throw Object.assign(new Error("missing or mismatched committed write receipt"), { evidence: change });
    const readback = await verifyBytes(change.path, bytes, helper);
    if (publishedPathKey(readback.path) !== key)
      throw Object.assign(new Error("readback endpoint differs from the committed endpoint"), { evidence: readback });
    if (readback.bytes !== size || readback.readback_sha256 !== sha256)
      throw Object.assign(new Error("readback bytes differ from the committed write receipt"), { evidence: readback });
    return readback;
  };

  Object.defineProperty(globalThis, "create_verified_text", {
    value: owned(async (helper, path, content) => {
      if (!patchPath(path) || typeof content !== "string" || !content.isWellFormed())
        throw new TypeError("expected a patch-safe path and well-formed UTF-8 text");
      const bytes = smallBytes(content);
      const patch = await nativeCall(helper, 0, () => apply(exactTextAdd(path, content)));
      if (wroteNothing(patch))
        throw Object.assign(new Error("nothing was written: " + patch.text), { evidence: patch });
      if (!exactCommit(patch) || patch.changes?.length !== 1 || patch.changes[0].kind !== PatchChangeKind.Add)
        throw Object.assign(new Error("create was not confirmed; do not retry"), { evidence: patch });
      try {
        return { patch, readback: await verifyWrite(patch, patch.changes[0], bytes, helper) };
      } catch (cause) {
        throw Object.assign(new Error("create committed; readback did not verify it", { cause }),
          { evidence: { patch, readback: cause.evidence ?? cause } });
      }
    }, "create_verified_text"),
  });
}
