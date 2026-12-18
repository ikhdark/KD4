function installStructuredReads({fail, integer, capability, nativeIsArray, arrayPush}) {
  // Select and filter at the native producer, then follow only its advancing
  // row cursor on the same snapshot. Parser failures remain distinct from no
  // matching rows. The result keeps the underlying receipts for recovery.
  const walkStructured = async (path, selector, { max_pages = 32 } = {}, consume) => {
      if (typeof path !== "string" || !path || selector?.kind !== "structured")
        throw new TypeError("expected a file path and a structured selector");
      integer(max_pages, 1, 64, "max_pages");
      const initial = await capability("read_file")({
        path, selectors: [{ malformed_rows: "report", ...selector }],
      });
      const { artifact_id, canonical_sha256, canonical_bytes } = initial;
      const evidence = { initial, pages: [], rows: [], errors: [], rows_scanned: 0,
        malformed_rows: 0, rows_exhausted: false, diagnosis_complete: false };
      const reject = message => fail("read_structured_rows: " + message, evidence);
      let page = initial;
      let pageCount = 1;
      let start;
      let request;
      for (;;) {
        const part = page.results?.[0];
        const { selector: echoed, value, continuation } = part ?? {};
        if (page.complete !== true || page.results?.length !== 1 || part?.status !== "ok" ||
            part.complete !== true || echoed?.kind !== "structured" ||
            !Number.isSafeInteger(echoed.start_row) || echoed.start_row < 1 ||
            (start !== undefined && start !== echoed.start_row) ||
            value?.coverage_complete !== true || !nativeIsArray(value.rows) ||
            !nativeIsArray(value.errors) || typeof value.rows_exhausted !== "boolean" ||
            !Number.isSafeInteger(value.rows_scanned) || value.rows_scanned < 0 ||
            !Number.isSafeInteger(value.malformed_rows) || value.malformed_rows < value.errors.length ||
            value.rows.length + value.malformed_rows > value.rows_scanned ||
            !Number.isSafeInteger(evidence.rows_scanned + value.rows_scanned))
          reject("incomplete structured page");
        request ??= echoed;
        evidence.rows_scanned += value.rows_scanned;
        evidence.malformed_rows += value.malformed_rows;
        if (consume) {
          try { consume(value.rows); }
          catch (cause) {
            throw Object.assign(new Error(cause.message, { cause }), { evidence: { initial, page } });
          }
        } else {
          for (const row of value.rows) arrayPush(evidence.rows, row);
        }
        for (const error of value.errors) arrayPush(evidence.errors, error);
        if (value.rows_exhausted === true && continuation == null) {
          evidence.rows_exhausted = true;
          evidence.diagnosis_complete = evidence.malformed_rows === 0;
          return evidence;
        }
        start = continuation?.start_row;
        if (value.rows_exhausted !== false || continuation?.kind !== "structured" ||
            !Number.isSafeInteger(start) || start <= echoed.start_row ||
            start !== echoed.start_row + value.rows_scanned ||
            (request.end_row != null && start > request.end_row))
          reject("missing or non-advancing structured continuation");
        if (initial.retained_artifact_complete !== true || typeof artifact_id !== "string" ||
            !artifact_id || typeof canonical_sha256 !== "string" ||
            !/^[a-f0-9]{64}$/.test(canonical_sha256) || !Number.isSafeInteger(canonical_bytes) ||
            canonical_bytes < 0)
          reject("continuation has no authenticated retained snapshot");
        if (pageCount >= max_pages) reject("structured page limit reached");
        try {
          page = await capability("read_tool_output")({
            artifact_id, selectors: [{ ...request, start_row: start }], max_bytes: 1024 * 1024,
          });
        } catch (cause) {
          evidence.cause = cause;
          reject("retained continuation failed");
        }
        ++pageCount;
        if (!consume) arrayPush(evidence.pages, page);
        if (page.artifact_id !== artifact_id || page.canonical_sha256 !== canonical_sha256 ||
            page.canonical_bytes !== canonical_bytes || page.historical_authenticity !== "authenticated" ||
            page.retained_artifact_complete !== true || page.delivered_selection_complete !== true)
          reject("retained page identity or coverage changed");
      }
    };
  Object.defineProperty(globalThis, "read_structured_rows", {
    value: async function read_structured_rows(path, selector, options = {}) {
      return walkStructured(path, selector, options);
    },
  });
  installBatchWorkflows(walkStructured);
}
