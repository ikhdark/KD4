# Dependency reconciliation

The native `apply_patch` owner, including shell-intercepted patches, reconciles
dependencies automatically before publishing the operation's result. No flag or
additional model call is needed.

- Explicit moves and unique, nonempty byte-identical add/delete pairs establish
  file transitions. A directory reference is redirected only if the checkout
  inventory proves the complete corresponding subtree transition.
- The owner examines supported checkout-local text references (including live
  documentation, script paths and configuration). It writes only unambiguous
  changes through the existing patch authority and exact source guards.
- Historical records, build outputs, vendored files and other excluded inputs
  are not automatic edit targets. A separately observed unrelated defect is
  reported apart from affected references and is not repaired by this operation.
- After commit, the owner checks the observed eligible inventory and exact
  postimages. Incomplete coverage or unavailable authority, ambiguous
  declarations and consumers, and verification failures are explicit
  diagnostics. A successful file-write receipt is not a global integrity result.
  Dynamic, external and semantic consumers are not certified by the static scan.
- Managed Windows shell execution does not grant write access to managed source.
  The native launcher applies process-level restrictions before the command
  runs, regardless of its spelling or exit code. Use the native patch tool to
  publish source changes.
- Direct compiler invocations can use an authorized fresh output lane under
  the checkout's existing `target` directory. That lane is writable to the
  confined process; it does not authorize writes to siblings or source files.
  Launches that cannot establish confinement are refused rather than retried
  without it.
- The native patch owner journals mutation intent before publication, then
  records the exact committed byte identities or a native no-effect result.
  The turn checks current references and postimages before reporting success;
  an applicable registered runtime probe must also match current inputs.
  Interrupted or uncertain attempts retain their obligations. A tool result
  or warning is not a reconciliation receipt.
- The write boundary controls the harness's Windows command launches, not
  unrelated processes already running outside it. It is local write
  containment, not a network sandbox.

Use [the KDR benchmark driver](../../../../../../../KDR/scripts/harness/tools/dependency_reconciliation_benchmark.rs)
from the KDR checkout to compare isolated, receipt-bound Windows CLI/Code Mode
host pairs on the same native operations. Compare state and diagnostics before
interpreting elapsed time.
