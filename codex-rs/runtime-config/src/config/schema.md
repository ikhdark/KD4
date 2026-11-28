# Config JSON Schema

We generate a JSON Schema for `~/.codex/config.toml` from the `ConfigToml` type
and commit it at `codex-rs/core/config.schema.json` for editor integration.

When you change any fields included in `ConfigToml` (or nested config types),
regenerate the schema:

```text
just cargo-lane auto cargo run -p codex-core --bin codex-write-config-schema
```

Run this from the repository root when schema generation is authorized. The retained
generator writes `codex-rs/core/config.schema.json` directly.

## Validation policy

`validation_mode` is a compatibility field. `full.5` is the only policy; saved
`benchmark`, `off`, `compile`, and `full` values all decode as `full.5`.

## Auto-compaction budget

`model_auto_compact_token_limit_scope` defaults to `"body_after_prefix"`, which
charges sampled output and later growth after the carried prefix against the
soft auto-compaction limit. Set it to `"total"` to count the full active context
instead. The full usable model context window remains a separate hard limit
in either mode.

## SQLite state directory

`sqlite_home` overrides the `CODEX_SQLITE_HOME` fallback. The fallback ignores a
blank or whitespace-only value; relative environment paths are resolved from
the effective working directory. Without a usable override, use the Codex home.
See [state and recovery](../../../state/README.md) for database ownership.

## Runtime metrics

Runtime metric snapshots are available by default whenever an OpenTelemetry
metrics exporter is active. There is no separate `features.runtime_metrics`
switch. The default Statsig exporter still follows analytics consent and is
disabled in debug builds. Explicit OTLP export still uses its own settings.
The runtime metrics reader is separate from the owner journals configured in
the [turn timing guide](../../../turn-timing/README.md#opt-in-owner-journals-and-client-hooks).

Built-in OpenAI Responses WebSocket upgrades request provider timing by default.
The request alone does not mean the provider supplied any measurements.

For built-in OpenAI GPT-5.6+ non-Lite Responses, HTTP and WebSocket generation
requests with managed, request-bound authentication can compare against the
model client's latest eligible admitted completion, but only if its request
scope matches. A first request, a scope mismatch, and non-generating warmups
omit the comparison. KD4 adds neither diagnostic to custom providers.

## Custom provider hosted search

Custom Responses providers no longer advertise hosted web search by default.
If a gateway implements the Responses `web_search` tool, opt in explicitly:

```toml
[model_providers.my_gateway]
name = "My gateway"
base_url = "https://gateway.example/v1"
supports_hosted_web_search = true
```

This declaration does not enable search by itself. The normal search setting
and model/tool policy still apply; client-executed standalone search is separate.
