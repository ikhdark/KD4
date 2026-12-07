# KDA evidence for mandatory completion

KD4's existing validation inventory is the owner of mandatory analysis. It does
not create a second turn-end analysis gate. Declare the exact Safe Rust scan
argv as `validation_argv` on the existing inventory requirement. Run that
analysis through native exec and retain its `validation_receipt_id` from the
terminal response or ordinary final collection. Use the receipt on the
inventory disposition. A process ID, output preview, copied JSON, or scan
status path by itself is not a native receipt.

The retained receipt binds the settled producer's report digest, workspace,
analyzer executable, invocation, and verdict. The existing inventory and
completion reconciler calls KDA's read-only `scan_assess` against that binding.
A current pass satisfies the same exact Safe Rust obligation. A current
denial keeps it open: address the findings, rather than repeating unchanged
analysis. Stale, incomplete, and unreadable evidence cannot satisfy it. The
reconciler does not launch a replacement scan, start a second producer while
one is live, or waive other outstanding validation.

The current native receipt path covers Windows local KD4 turns where
permissions already allow the operation, the installed Cargo-bin analyzer is
used by absolute path, and the scan runs at the turn's Cargo workspace root
with exact piped output and the default all-profile Safe coverage. It does not
change a sandbox, honor alternate executables or shell wrappers, or imply that
a Safe scan covers compiler execution or foreign language checks. Unsupported
or otherwise outstanding requirements stay in the same inventory.

See KDA's `Refrences/scan-reuse.txt` and
`Refrences/gate-reuse-applicability.txt` for freshness and language boundaries.
KDR owns the matched qualification route:
`kdr.cmd benchmark kda-completion-reuse-ab <absolute-manifest> <sha256>`.
