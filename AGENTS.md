- Windows only; maintain only Windows build and run workflows.
- No opt-ins: behavior applies automatically when its conditions are met.
- Make narrow, additive edits that preserve existing code and behavior; create code only where none exists for the need.
- README's are not allowed. 
- Use `.local/scratch/` for verification and diag.
- Use "C:\Users\kuh\Desktop\KDR" for a/b benchmarks. Ask before adding any new code to KDR.

## Resolve competing edits
- Evaluate existing and proposed edits using current requirements and the actual code path.
- Trace relevant callers, inputs, state changes, edge cases, and failure paths. Determine what each fix resolves, preserves, and could break.
- Keep, replace, or combine edits according to correctness and task-relevant benefits. When results are equivalent, prefer the smallest complete change. Do not rewrite correct logic without a concrete benefit.
- If two agents are editing the same file, keep the best verison of the edit and move on.


"C:\Users\kuh\Desktop\Codex-Fork" is KD4's frontend.