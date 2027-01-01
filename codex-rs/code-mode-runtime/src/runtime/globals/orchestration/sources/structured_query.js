// Query saved structured records and check that the whole population was delivered.
Object.defineProperty(globalThis, "query_structured", {
  value: async function query_structured({paths, ...query}) {
    const sources = Array.from(paths);
    const result = await capability("inspect_files")({operation: "query_structured", arguments: {paths: sources, query}});
    // The first page delivers the reduction once. Subsequent pages deliver
    // contiguous ordinary rows, not more groups to add to that reduction.
    const proof = result.feature_evidence;
    if (!proof || proof.feature !== "structured_query.population")
      throw Object.assign(new Error("query producer evidence unavailable"), {evidence: result});
    const prior = query.continuation?.cursor;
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
  },
});
