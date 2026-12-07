# KD4 ripgrep source

- Upstream: [ripgrep 16.0.0](https://github.com/BurntSushi/ripgrep/tree/669cb4c755db20b26c3af3d923c042ae224c7496) (commit recorded in the published crate).
- Source artifact: [ripgrep-16.0.0.crate](https://static.crates.io/crates/ripgrep/ripgrep-16.0.0.crate), SHA-256 `bc0622e53bb9c097500ebbd2db7f00e4ec332cd1a2432cad3f127ee21655f41b` (crates.io release metadata).
- Import scope: production command source, embedded completion/help templates, the published lockfile, and upstream license and user docs. The integration test target and test-only source items were omitted. Dependencies retain the published registry pins.
- The KD4 package builder builds the local command for the Windows package target with the upstream `release-lto` profile and static PCRE2. Pass `--rg-bin` only to supply an existing executable explicitly.
