# KD4 and KDR

- Windows only; maintain only Windows build and run workflows.
- KD4 owns the harness, the backend, and the shared Windows and Cargo build tooling in `scripts/build/`; other projects keep only thin entrypoints and their own Cargo configuration. KDR is a separate project that owns offline rollout metrics and matched A/B benchmarks; the harness never calls it, and it never gates or verifies work. Fix defects in the owning repo and trace both sides of cross-repo changes.
- Run KDR from its root with `.\kdr.cmd`; `catalog` lists its commands.
- No opt-ins: behavior applies automatically when its conditions are met. Keep explicit authorization and safety gates.
- Write new KDR code in Rust. Do not add Python scripts or extend legacy Python.
- Make narrow, additive edits that preserve existing code and behavior; create code only where none exists for the need.
- Keep KDR outputs in the checkout and temporary work in `.local/scratch/`, not Windows Temp, unless the user names a destination. Leave read-only inputs untouched.
- README's are not allowed. Keep both root `AGENTS.md` files byte-identical.
- Bug fixes need the affected path reproduced and verified, not a benchmark. A claimed improvement needs a live benchmark of the affected path on a representative workload, meeting criteria set beforehand and preserving required behavior.
- Use an A/B when the claim is comparative: run both arms live on the same workload with matched controls. Report unrun or inconclusive comparisons as such, never as gains.

## Resolve competing fixes
- Evaluate existing and proposed fixes using current requirements and the actual code path. Give neither automatic priority; do not depend on historical context.
- Trace relevant callers, inputs, state changes, edge cases, and failure paths. Determine what each fix resolves, preserves, and could break.
- Keep, replace, or combine fixes according to correctness and task-relevant benefits. When results are equivalent, prefer the smallest complete change. Do not rewrite correct logic without a concrete benefit.
- Apply the chosen solution and verify the affected behavior within the same turn. If a regression appears, revise the solution and continue until resolved.
- Resolve implementation conflicts internally. Do not ask the user to select a fix, pause for routine confirmation, or return a plan instead of completing the work.


"C:\Users\kuh\Desktop\Codex-Fork" is KD4's frontend.