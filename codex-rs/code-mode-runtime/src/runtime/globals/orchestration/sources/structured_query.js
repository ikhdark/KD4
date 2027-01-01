// Queries structured records, follows the pages and checks that the whole population was delivered.
const queriedRowLimit = 5000;
const queriedPageRows = 1000;
const queriedByteLimit = 4 * 1024 * 1024;
const printedRows = 20;

Object.defineProperty(globalThis, "query_structured", {
  value: async function query_structured({paths, path, ...query}) {
    const sources = [].concat(paths ?? path ?? []);
    if (!sources.length || sources.some(source => typeof source !== "string"))
      throw new TypeError("query_structured needs paths, an array of record files");
    query.format ??= sources.every(source => /\.json$/i.test(source)) ? "json" : "jsonl";
    // A caller who names a page size, a cursor or groups decides about further rows.
    const complete = query.limit === undefined && !query.continuation && !query.group_by;
    if (complete) query.limit = queriedPageRows;
    const page = async continuation => {
      const asked = continuation ? {...query, continuation} : query;
      const result = await capability("inspect_files")({operation: "query_structured", arguments: {paths: sources, query: asked}});
      // The first page delivers the reduction once. Subsequent pages deliver
      // contiguous ordinary rows, not more groups to add to that reduction.
      const proof = result.feature_evidence;
      if (!proof || proof.feature !== "structured_query.population")
        throw Object.assign(new Error("query producer evidence unavailable"), {evidence: result});
      const prior = asked.continuation?.cursor;
      const next = result.continuation?.cursor;
      const end = result.row_start + result.rows.length;
      const first = result.rows[0]?.locator;
      const covered = proof.files === sources.length && sources.every(path => Object.hasOwn(result.pins, path)) &&
        result.groups.reduce((n, group) => n + group.count, 0) === proof.reduced_rows &&
        (prior ? proof.reduced_rows === 0 && result.population_sha256 === prior.population_sha256 &&
          result.row_start === prior.row_start && result.matched === prior.totals.matched &&
          first?.source === sources[prior.next.source_index] && first.byte_start === prior.next.byte_start :
          result.row_start === 0 && result.matched === proof.reduced_rows) &&
        result.rows.length + result.rows_omitted === result.matched && end <= result.matched &&
        (query.limit !== 0 && end < result.matched ?
          next?.row_start === end && next.population_sha256 === result.population_sha256 :
          result.continuation === null);
      const feature_evidence = {...proof, consumer: "query_structured",
        status: covered ? FeatureStatus.Verified : FeatureStatus.Regressed};
      if (!covered)
        throw Object.assign(new Error("query population changed during delivery"), {evidence: feature_evidence});
      return {...result, feature_evidence};
    };
    const first = await page(query.continuation);
    if (!complete) return first;
    const rows = [...first.rows];
    let size = utf8Length(JSON.stringify(rows)), continuation = first.continuation;
    while (continuation && rows.length < queriedRowLimit && size < queriedByteLimit) {
      const next = await page(continuation);
      rows.push(...next.rows);
      size += utf8Length(JSON.stringify(next.rows));
      continuation = next.continuation;
    }
    const result = {...first, rows, rows_omitted: first.matched - rows.length, continuation};
    if (rows.length > printedRows)
      printing.display(result, () => ({...result, rows: rows.slice(0, printedRows), rows_not_printed: rows.length - printedRows}));
    return result;
  },
});