# KD4 and KDR

- KD4 and KDR are Windows-only repositories. Maintain Windows build and run
  workflows only.
- KD4 owns the harness and backend. KDR owns offline session analysis,
  verification, replay, and benchmarks. Fix defects in the owning repo and
  trace both sides of cross-repo changes.
- Read the owning README where present. READMEs are for usage and navigation
  only. State agent requirements and when they apply in `AGENTS.md`. Keep
  optional guidance out of both files; put it in separate reference docs.
- Run KDR from its root with `.\kdr.cmd`. Use the launcher's `catalog` to
  find commands.
- Opt-ins are forbidden. Apply behavior automatically when its stated
  conditions are met, without requiring an enablement flag, setting, or
  separate command. Preserve explicit authorization and safety gates.
- Put KDR-owned outputs and scratch in the KDR checkout by default. Use
  `.local/scratch/` for temporary work, not Windows Temp. Preserve explicit user
  destinations and keep read-only inputs untouched.
- Write new KDR code in Rust. Do not add new Python scripts or extend legacy
  Python implementations; put new behavior in the owning Rust component.
- Keep Windows build and Cargo tooling and shared settings in KD4's
  `scripts/build/`. KD4, KDR, KDA, and KDvUP use that owner; keep only thin
  entrypoints and project-specific Cargo configuration in the consumers.
- Keep both root `AGENTS.md` files byte-for-byte identical.
- When creating or editing code, preserve existing surrounding code and behavior. Make narrowly scoped, additive modifications. Do not replace, restructure, or rewrite existing code when the required functionality can be added to it. If the necessary functionality or script does not exist, you are authorized to create it.