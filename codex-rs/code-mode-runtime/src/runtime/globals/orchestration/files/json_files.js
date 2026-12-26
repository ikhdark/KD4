function jsonPointer(value) {
  return typeof value === "string" && (value === "" || value.startsWith("/")) && !/~(?:[^01]|$)/.test(value);
}

function installJsonFiles({patchHash, apply}) {
  const jsonScalar = (value) => value === null || typeof value === "string" ||
    typeof value === "boolean" || Number.isSafeInteger(value);
  const readJsonValue = async (path, pointer) => {
    if (typeof path !== "string" || !path || !jsonPointer(pointer))
      throw new TypeError("expected a file path and an RFC 6901 JSON pointer");
    const result = await capability("read_file")({ path, selectors: [{ kind: "json_pointer", pointer }] });
    const row = result.results?.[0];
    if (result.complete !== true || result.results?.length !== 1 ||
        row == null || !selectorComplete(row) || !Object.hasOwn(row, "value"))
      throw Object.assign(new Error(fileReadFailure(result, "one complete JSON selection is required")), { evidence: result });
    return { result, value: row.value };
  };

  Object.defineProperty(globalThis, "ensure_json_value", {
    value: async function ensure_json_value({ path, pointer, value, expected_source_sha256 }) {
      if (!jsonScalar(value) || typeof path !== "string" || path.trim() !== path ||
          /[\r\n\0]/.test(path))
        throw new TypeError("expected a patch-safe path and a JSON scalar (numbers must be safe integers)");
      if (expected_source_sha256 !== undefined && !patchHash(expected_source_sha256))
        throw new TypeError("expected a full source SHA-256");
      const before = await readJsonValue(path, pointer);
      const type = (scalar) => scalar === null ? "null" : typeof scalar;
      if (!jsonScalar(before.value) || type(before.value) !== type(value))
        throw new TypeError("replacement must match the existing JSON scalar type");
      const source_sha256 = before.result.source_sha256;
      if (!patchHash(source_sha256))
        throw Object.assign(new Error("no current source identity"), { evidence: before.result });
      if (expected_source_sha256 !== undefined && source_sha256 !== expected_source_sha256)
        throw Object.assign(new Error("JSON source differs from expected identity; no edit attempted"), { evidence: before.result });
      if (before.value === value) return { status: EditStatus.Unchanged, value, source_sha256 };

      const operation = JSON.stringify([{ op: "replace", path: pointer, value }]);
      const patch = await apply("*** Update File: " + path +
        "\n@@ codex-json sha256:" + source_sha256 + "\n+" + operation + "\n");
      if (!exactCommit(patch))
        throw Object.assign(new Error("guarded JSON update was not confirmed"), { evidence: patch });
      // Never retry the completed write, even when readback fails or disagrees.
      try {
        const after = await readJsonValue(path, pointer);
        if (after.value !== value || !matchesUpdatedSource(patch, before.result, after.result))
          throw Object.assign(new Error("JSON readback differs from the committed update"), { evidence: after.result });
        return { status: EditStatus.Verified, value: after.value, source_sha256: after.result.source_sha256 };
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
      const result = await capability("read_file")({ path, selectors });
      const rows = result.results;
      if (result.complete !== true || rows?.length !== selectors.length ||
          rows.some(row => !selectorComplete(row) || !Object.hasOwn(row, "value")))
        throw Object.assign(new Error(fileReadFailure(result, "every report field requires a complete JSON selection")), { evidence: result });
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
}
