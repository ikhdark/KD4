# Path/layout diagnostics for native completion

KD4 uses verified native patch preimages to detect supported default changes
and checkout moves. Its existing guarded reconciler repairs references it can
prove and inventories the remaining checkout-local dependencies. Completion
runs that diagnostic again on the current tree. Candidate output is withheld
while reconciliation or either runtime probe is missing; the authorized turn
can continue to repair or run its diagnostics.

The harness cannot infer a project's runtime launcher or override interface from
a path literal. Before the layout operation, supply the owning project's
diagnostic contract in `.codex/path-layout-diagnostics.json` at the checkout
root. This specifies the mandatory observations; it does not enable the gate,
grant command permissions, or authorize data migration. Missing or ambiguous
contracts leave the operation incomplete. A proven whole-directory relocation
requires a diagnostic even when no default declaration changed. The contract
may name the outer directory or a consumer's proven file move within it. A
standalone file rename without a path/layout contract still gets static
reconciliation, not invented runtime probes.

```json
{
  "version": 1,
  "operations": [
    {
      "from": "state/legacy",
      "to": "state/current",
      "default": ["C:/example/tool.exe", "resolve-state"],
      "explicit": ["C:/example/tool.exe", "resolve-state", "--location", "private-state"],
      "override_path": "private-state",
      "preserve": ["state/legacy/records.json", "private-state/records.json"]
    }
  ]
}
```

Register the actual consuming executable and branch-specific arguments, not
a command that echoes expected output. Each probe is an ordinary, synchronous
direct `exec_command` (or nested Code Mode `program`/`args` call) in the
selected checkout root. Exit zero, complete streams, empty stderr, and one
stdout line equal to the resolved path are required. Use no override for the
first probe and pass the exact explicit path as a separate argument for the
second. `preserve` lists bounded, ordinary checkout-relative data files
whose bytes must remain identical. No branch is credited to a build, a
checkout search, a model's assertion, or a historical tool result.

Scope limits: computed defaults, unowned changes, and a project's data or
consumers beyond the checkout scope aren't proven by this gate. Application
owners should register an isolated read-only diagnostic that reaches the
actual resolver and consumers, preserve valid existing data, and avoid
shell wrappers or execution that depends on mutable external inputs.
