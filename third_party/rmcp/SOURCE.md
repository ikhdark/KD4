# RMCP 3.12.1 source provenance

- Upstream: https://github.com/modelcontextprotocol/rust-sdk
- Release: rmcp-v3.12.1, commit f68d901718a0df0d05ac8d205bc883d93f09aa3e
- Crates.io checksum: cd5a841e76c67fd1268613d8117baaf6b021019b07bc152b2dca77865865fc2d
- Vendored library and build sources, with the upstream production dependencies from the registry manifest. Standalone test targets and dev-only dependencies are not included.
- Local patch: preserve exact JSON number bounds in typed MCP elicitation forms, retaining public floating-point projections. KD4 validates and forwards the exact bounds without a separate setting.
