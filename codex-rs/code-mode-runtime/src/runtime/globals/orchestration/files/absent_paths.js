// Proves that local paths do not exist after a deletion or a move.
const FileWaitStatus = Object.freeze({Matched: "matched"});
const absenceTimeoutMs = 1000;

// A matched native absence probe observes the exact directory entry. A
// timeout, cancellation or error is unknown, never a proof of absence.
async function provenAbsent(paths) {
  const observed = await Promise.allSettled(paths.map(async path => {
    const result = await capability("inspect_files")({operation: "wait",
      arguments: {path, condition: "absent", timeout_ms: absenceTimeoutMs}});
    if (result.path !== path || result.status !== FileWaitStatus.Matched)
      throw Object.assign(new Error("absence not established for " + path + ": " + result.status), { evidence: result });
    return result;
  }));
  const failed = observed.flatMap((r, i) => r.status === BatchStatus.Rejected ? [i] : []);
  if (failed.length)
    throw Object.assign(new Error("absence not established: " + failed.map(i => paths[i]).join(", ")),
      { evidence: observed });
  return observed.map(r => r.value);
}