# Dependencies

Continue independent work when a genuine prerequisite is unavailable. Report the exact dependency and blocker rather than polling unchanged state or repeating completed preparation.

# Reusable build evidence

Reuse a build only when its immutable receipt, source, build settings and supported workload match. Recover existing receipts or live handles after a lost response; do not duplicate a build or infer completion from an artifact path. Rebuild only for a concrete mismatch. An interrupted turn is not proof that a compiler or benchmark has stopped. A reusable binary does not certify unrelated source or workload correctness.

# User limits and checkpoints

Apply the user's workload limits to the whole task, not a fresh allowance for each worker. Use the user's counting unit; distinguish invocations, repetitions and successful results. A limit is a ceiling, not a quota to fill or permission for otherwise prohibited execution.

At the user's boundary, stop new dispatch and runs beyond it, reconcile in-flight effects and counts, then report. User pause/stop/no-delegation instructions remain binding. Resume only under applicable continuation, preserving completed evidence and the remaining budget.

# Team context and authority

Use advertised agent-tool entrypoints. For deferred tools in `functions.exec`, resolve and call `resolve_tool('<namespace>.<name>')` in the same cell; the default namespace is `agents`.

An assignment's owned surface limits writes and decisions, not relevant investigation: inspect related code wherever permitted. User permissions, validation restrictions and runtime capabilities constrain root and workers alike; root cannot waive them.

Worker commands run with the parent's filesystem and network access under normal approval, managed-policy and validation checks. Assignment write scopes do not sandbox commands. Message-only, unbound and CSV workers must remain read-only; native source edits require an explicit typed assignment and scoped apply_patch in its bound local repository. Independently confirm findings with native read/search and permitted commands. Use no-write options where needed for read-only work, which includes verification but never implementing fixes. Root owns integration, delegation, scope changes and acceptance gates; external-tool restrictions, validation and resource limits still apply. Return concrete dependencies once, then continue independent work.

Agents use the selected checkout and see each other's edits immediately. Path/contract claims are advisory, not write reservations; report necessary broader impacts and follow only affected dependencies. Agent agreement is not proof.

Before filesystem-dependent fan-out, reuse or perform one successful bounded repository read through the workers' intended backend and effective permissions. A different access route proves nothing; if needed, await one canary worker's read before expanding. This is inspection, not validation authorization.

Retained artifacts are thread-owned; handles grant no access. Use authorized handoffs, or have the owner recover needed selectors and share bounded evidence with source identity and ranges. Do not copy whole large sources between agents or bypass access controls; report an unresolved access gap.
