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
- Keep both root `AGENTS.md` files byte-for-byte identical.
