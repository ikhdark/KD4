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
      let page = initial;
      const reject = message => {
        // Aggregation streams successful pages, but the rejected cursor and
        // its native receipt must survive without replaying earlier rows.
        if (consume && page !== initial && !evidence.cause) arrayPush(evidence.pages, page);
        fail("read_structured_rows: " + message, evidence);
      };
      let pageCount = 1;
      let start;
      let request;
      for (;;) {
        const part = page.results?.[0];
        const { selector: echoed, value, continuation } = part ?? {};
        if (page.complete !== true || page.results?.length !== 1 || part == null ||
            !selectorComplete(part) || echoed?.kind !== "structured" ||
            !Number.isSafeInteger(echoed.start_row) || echoed.start_row < 1 ||
            (start !== undefined && start !== echoed.start_row) ||
            value?.coverage_complete !== true || !nativeIsArray(value.rows) ||
            !nativeIsArray(value.errors) || typeof value.rows_exhausted !== "boolean" ||
            !Number.isSafeInteger(value.rows_scanned) || value.rows_scanned < 0 ||
            !Number.isSafeInteger(value.malformed_rows) || value.malformed_rows < value.errors.length ||
            value.rows.length + value.malformed_rows > value.rows_scanned ||
            !Number.isSafeInteger(evidence.rows_scanned + value.rows_scanned))
          reject(fileReadFailure(page, "incomplete structured page"));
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
          reject(fileReadFailure(page, "missing or non-advancing structured continuation"));
        if (initial.retained_artifact_complete !== true || typeof artifact_id !== "string" ||
            !artifact_id || typeof canonical_sha256 !== "string" ||
            !/^[a-f0-9]{64}$/.test(canonical_sha256) || !Number.isSafeInteger(canonical_bytes) ||
            canonical_bytes < 0)
          reject("continuation has no authenticated retained snapshot");
        const next = retainedReadArguments(initial, [{ ...request, start_row: start }], 1024 * 1024);
        const locator = consume ? "error.evidence.current" : "error.evidence";
        if (pageCount >= max_pages)
          rejectAtRetainedReadLimit(evidence, reject, "structured page limit reached", next, locator);
        try {
          page = await capability("read_tool_output")(next);
        } catch (cause) {
          rejectRetainedReadFailure(evidence, reject, "retained structured continuation failed", next, cause, locator);
        }
        ++pageCount;
        if (!consume) arrayPush(evidence.pages, page);
        if (!sameSnapshotPage(page, artifact_id, canonical_sha256, canonical_bytes) ||
            page.historical_authenticity !== Authenticity.Authenticated ||
            page.retained_artifact_complete !== true)
          reject("retained page identity or retention changed");
        if (page.delivered_selection_complete !== true)
          reject(fileReadFailure(page, "incomplete retained structured page"));
      }
    };
  Object.defineProperty(globalThis, "read_structured_rows", {
    value: async function read_structured_rows(path, selector, options = {}) {
      return walkStructured(path, selector, options);
    },
  });
  installBatchWorkflows(walkStructured);
}
