# jsonschema-macros-core

Production source from `0.60.2` (upstream revision
`0b657fa991c9333908e8c51e8a582d602aac5391`); see [LICENSE](LICENSE).
Upstream test and benchmark fixtures are not vendored. KD4's generated-validator
regressions cover [email formats](../jsonschema/tests/audit_generated_email.rs)
and [reference diagnostics](../jsonschema/tests/audit_generated_references.rs).

The local format emitter passes its resolved schema draft to `jsonschema`'s
email format helper.
