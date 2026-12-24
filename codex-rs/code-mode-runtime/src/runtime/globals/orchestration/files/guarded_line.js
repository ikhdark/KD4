function installGuardedLine({fail, capability}) {
  const LineStatus = Object.freeze({Ambiguous: "AMBIGUOUS", Unchanged: "UNCHANGED", Verified: "VERIFIED"});
  // The same path goes to native read and into the patch's unquoted, trimmed
  // header. Reject ambiguous and non-local spellings, but leave resolution
  // and access checks to the native tools.
  function isGuardedLinePath(path) {
    if (typeof path !== "string" || !path || path !== path.trim() ||
        /[\p{Cc}\p{Cs}\p{Zl}\p{Zp}<>"|?*]/u.test(path))
      return false;
    const local = /^[a-z]:[/\\]/i.test(path) ? path.slice(3) :
      path.startsWith("/") ? path.slice(1) : path;
    if (/^[/\\]|:/.test(local)) return false;
    const parts = local.split(/[/\\]/);
    const leaf = parts.at(-1);
    if (!leaf || leaf === "." || leaf === "..") return false;
    const device = /^(?:con|prn|aux|nul|conin\$|conout\$|com[1-9¹²³]|lpt[1-9¹²³]) *(?:\.|$)/i;
    return parts.every(part => part === "." || part === ".." ||
      (!/[. ]$/.test(part) && !device.test(part)));
  }

  // Exact single-file line replacement: one complete native read as the source
  // guard, one hash-guarded patch, one readback. No retry and no fallback edit form.
  Object.defineProperty(globalThis, "guarded_line", {
    value: async function guarded_line(path, before, after, { expected_source_sha256 } = {}) {
      if (![before, after].every(s => typeof s === "string" && s && !/[\r\n\0]/.test(s)) ||
          before === after || !isGuardedLinePath(path))
        throw new Error("expected one local file path and distinct exact lines");
      if (expected_source_sha256 !== undefined && (typeof expected_source_sha256 !== "string" ||
          !/^[0-9a-f]{64}$/.test(expected_source_sha256))) throw new TypeError("expected a full source SHA-256");
      const get = async () => {
        // Preview delivery is not a failed read. Finish the same bounded
        // snapshot in this cell before checking uniqueness or exact readback.
        const [row] = await globalThis.read_files([path], { full: true });
        const content = globalThis.full_read_text(row);
        const source = row.value.initial;
        if (!/^[0-9a-f]{64}$/.test(source.source_sha256))
          fail("complete native source required", row);
        return [source, content];
      };
      const [source, old] = await get();
      const hash = source.source_sha256;
      if (expected_source_sha256 !== undefined && expected_source_sha256 !== hash)
        fail("source differs from expected identity; no edit attempted", { path: source.path, source_sha256: hash });
      const signature = old.startsWith("\uFEFF") ? "\uFEFF" : "";
      const lines = old.slice(signature.length).split(/(\r\n|\n)/);
      const indices = value => lines.flatMap((line, i) => i % 2 === 0 && line === value ? [i] : []);
      const hit = indices(before), present = indices(after);
      if (hit.length > 1 || (hit.length && present.length) || present.length > 1)
        return { status: LineStatus.Ambiguous, success: false };
      if (!hit.length && present.length === 1)
        return { status: LineStatus.Unchanged, content: old, path: source.path, environment_id: source.environment_id,
          source_sha256: hash };
      if (hit.length !== 1) throw new Error("old line missing");
      lines[hit[0]] = after;
      const n = (hit[0] / 2) + 1;
      const patch = "*** Begin Patch\n*** Update File: " + path + "\n@@ codex-range " + n + ":" + n +
        " sha256:" + hash + "\n+" + after + "\n*** End Patch";
      const p = await capability("apply_patch")(patch);
      if (!exactCommit(p))
        fail("requested edit was not confirmed; inspect the patch receipt, do not retry", p);
      let readback;
      try { readback = await get(); }
      catch (cause) {
        fail("edit committed; readback unavailable; do not retry", { patch: p, cause: cause.evidence ?? cause.message });
      }
      const [result, content] = readback;
      if (content !== signature + lines.join("") || result.path !== source.path || result.environment_id !== source.environment_id)
        fail("edit committed; exact readback differs; do not retry", { patch: p, readback: result });
      return { status: LineStatus.Verified, content, path: result.path, environment_id: result.environment_id,
        before_sha256: hash, source_sha256: result.source_sha256 };
    },
  });
}
