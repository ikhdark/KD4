// Private receipt adapter shared by graph and collection. Never send arbitrary
// receipt objects or stream data through the native exit classifier.
function closedCommand(receipt) {
  return receipt?.execution_state === ExecutionState.Exited && receipt.process_exited === true &&
    receipt.session_id == null;
}

function commandNeedsDecision(receipt) {
  if (!receipt) return true;
  // A native crash diagnostic is repeated on the terminal receipt. Drain
  // its remaining bytes first; unrelated interaction errors still stop.
  if (receipt.error != null && !(receipt.process_exited === true &&
      receipt.execution_state === ExecutionState.Exited && receipt.session_id != null &&
      receipt.session_capabilities?.polling === true && receipt.tool_failure == null &&
      receipt.exit_code != null && receipt.exit_code !== 0 &&
      typeof receipt.error === "string" && receipt.error.startsWith(EnvironmentCrashPrefix))) return true;
  // Root exit cannot settle uncertain tree shutdown. Polling the same
  // handle cannot retire that owner, even after both pipes reach EOF.
  if (shutdownStatus(receipt) === ExecShutdownStatus.ShutdownUncertain ||
      (receipt.session_id == null && shutdownStatus(receipt) != null && !shutdownConfirmed(receipt)))
    return true;
  const pending = receipt.pending_deferred_completions;
  return pending != null && (!Array.isArray(pending) || pending.length !== 0);
}

function shutdownStatus(receipt) {
  return receipt.session_capabilities?.shutdown ?? receipt.shutdown;
}

function shutdownConfirmed(receipt) {
  return shutdownStatus(receipt) === ExecShutdownStatus.ShutdownConfirmed;
}

function expectedNonzeroExit(receipt) {
  return receipt.exit_code !== 0 && classifyCommandExit(
    receipt.exit_code, receipt.search_no_match, receipt.outcome, receipt.success);
}
