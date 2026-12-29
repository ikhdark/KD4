// Query saved structured records and check that the whole population was delivered.
Object.defineProperty(globalThis, "query_structured", {
  value: async function query_structured({paths, ...query}) {
    const sources = Array.from(paths);
    const result = await capability("inspect_files")({operation: "query_structured", arguments: {paths: sources, query}});
    // This consumer can verify delivery of the reduced population, not
    // semantic correctness of arbitrary field mappings or external traces.
    const proof = result.feature_evidence;
    if (!proof || proof.feature !== "structured_query.population")
      throw Object.assign(new Error("query producer evidence unavailable"), {evidence: result});
    const covered = proof.files === sources.length && sources.every(path => Object.hasOwn(result.pins, path)) &&
      result.groups.reduce((n, group) => n + group.count, 0) === proof.reduced_rows &&
      result.rows.length + result.rows_omitted === result.matched && result.matched === proof.reduced_rows;
    const feature_evidence = {...proof, consumer: "query_structured",
      status: covered ? FeatureStatus.Verified : FeatureStatus.Regressed};
    if (!covered)
      throw Object.assign(new Error("query population changed during delivery"), {evidence: feature_evidence});
    return {...result, feature_evidence};
  },
});
