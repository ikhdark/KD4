# `codex-config` loader

This module is the canonical place to **load and describe Codex configuration layers** (user config,
CLI/session overrides, cloud-managed config, and managed config) and to produce:

- An **effective merged** TOML config.
- **Per-key origins** metadata (which layer “wins” for a given key).
- **Per-layer versions** (stable fingerprints) used for optimistic concurrency / conflict detection.

## Public surface

The entry point is `codex_config::loader::load_config_layers_state`. Supporting types and
helpers are re-exported from `codex_config`:

- `load_config_layers_state(fs, codex_home, cwd_opt, cli_overrides, options, thread_config_loader)
  -> io::Result<ConfigLayerStack>` (async)
- `ConfigLayerStack`
  - `effective_config() -> toml::Value`
  - `origins() -> HashMap<String, ConfigLayerMetadata>`
  - `layers_high_to_low() -> Vec<&ConfigLayerEntry>` (enabled layers only)
  - `get_layers(ordering, include_disabled) -> Vec<&ConfigLayerEntry>`
  - `with_user_config(config_toml, user_config) -> ConfigLayerStack`
- `ConfigLayerEntry` (one layer’s `{name, config, version, disabled_reason}`; `name` carries source
  metadata)
- `ConfigLoadOptions` (user-facing load behavior such as strict config validation)
- `LoaderOverrides` (overrides for managed and user config sources)
- `merge_toml_values(base, overlay)` (public helper used elsewhere)

## Layering model

Precedence is **top overrides bottom**:

1. `LegacyManagedConfigTomlFromFile` (`managed_config.toml`, while it is being phased out)
2. `SessionFlags` (CLI overrides, applied as dotted-path TOML writes)
3. `Project` config (`.codex/config.toml`)
4. `User` profile config, when present
5. `User` config (`config.toml`)
6. `CloudSystemOverlay` config bundle layers
7. `EnterpriseManaged` legacy cloud-managed config bundle layers
8. `System` config (`%ProgramData%\OpenAI\Codex\config.toml`)
9. `CloudBaseline` config bundle layers

`ConfigLayerStack` stores layers in the opposite order internally: lowest
precedence first, highest precedence last, so later layers override earlier
layers when folded. Thread config entries supplied by `thread_config_loader` are
inserted according to their translated `ConfigLayerSource` precedence.

Layers with a `disabled_reason` remain in the stack, but are ignored when
computing the effective config and origins metadata. `layers_high_to_low()` also
excludes them. UI callers that need disabled layers must use `get_layers()` with
`include_disabled = true`. Requirement sources are tracked separately and are
not part of ordinary config-layer origins.

An untrusted project contributes only a disabled, empty layer entry; its TOML
contents are not retained in the stack. Enabled project-local config cannot set
credential destinations, providers, `notify`, profile selection, or telemetry
(`otel`). See `sanitize_project_config` in [mod.rs](mod.rs) for the complete
restrictions, including `features.respect_system_proxy` and `debug.config_lockfile`.

### Cloud policy lifetime and trust

Cloud policy is fetched with the selected backend's authenticated credentials.
The legacy `cloud-config-bundle-cache.json` is neither read nor rewritten: its
public HMAC key cannot establish backend provenance. Eligible offline startup
therefore fails closed. Offline reuse requires a backend-signed envelope with a
declared source, identity, revision, and validity contract; no such contract is
assumed by the client.

A successful loader retains its in-process startup snapshot. Identity or plan
changes retire that loader for future work; same-identity token rotation does
not. Existing admitted coding sessions retain their snapshots. Process-level
remote control instead requires current, successfully resolved policy and is
disabled while authority is unresolved or denies it.

Downloaded fragments are candidates, not proof of effective semantic validity.
The complete configuration still validates after higher-priority layers merge,
so legal repairs remain supported. A failed effective build retires that
candidate, allowing a subsequent load to fetch a corrected bundle without an
invalid disk-cache TTL or a permanently memoized successful download.

### Managed marketplace host rules

When `marketplaces.restrict_to_allowed_sources = true`, an entry in
`marketplaces.allowed_sources` with `source = "host_pattern"` matches only
the Git source's hostname (not its port, path, or ref). The `host_pattern`
value is one of:

- `repo.example`: one exact hostname, not its subdomains. Literal hostnames
  are case-insensitive and accept Unicode or ASCII (Punycode) spelling.
- `*.repo.example`: one or more complete subdomain labels, excluding
  `repo.example` itself. The suffix uses the same case and IDN normalization.
  A final DNS root dot is significant in both literal and wildcard rules.
- `regex:<expression>`: an explicit Rust regex over the lowercase ASCII
  hostname. Unanchored expressions intentionally match substrings. Use
  anchors and escaped dots when a regex must match the entire hostname.

To migrate a legacy regex, either replace it with the intended literal or
subdomain rule, or prefix it with `regex:` to opt into regex matching. Review
each plain hostname separately: it no longer admits subdomains without an
explicit wildcard. Invalid active allowlist rules fail closed.

## Typical usage

Most callers want the effective config plus metadata:

```rust
use codex_config::ConfigLayerStackOrdering;
use codex_config::LoaderOverrides;
use codex_config::NoopThreadConfigLoader;
use codex_config::loader::load_config_layers_state;
use codex_exec_server::LOCAL_FS;
use codex_utils_absolute_path::AbsolutePathBuf;
use toml::Value as TomlValue;

let cli_overrides: Vec<(String, TomlValue)> = Vec::new();
let cwd = AbsolutePathBuf::current_dir()?;
let layers = load_config_layers_state(
    LOCAL_FS.as_ref(),
    &codex_home,
    Some(cwd),
    &cli_overrides,
    LoaderOverrides::default(),
    &NoopThreadConfigLoader,
).await?;

let effective = layers.effective_config();
let origins = layers.origins();
let enabled_layers = layers.layers_high_to_low();
let layers_for_ui = layers.get_layers(
    ConfigLayerStackOrdering::HighestPrecedenceFirst,
    true, // include disabled layers for display
);
```

## Internal layout

Implementation is split by concern:

- `mod.rs`: async layer acquisition, project discovery, and requirements composition.
- `../state.rs`: public types (`ConfigLayerEntry`, `ConfigLayerStack`) + merge/origins convenience
  methods.
- `layer_io.rs`: reading `config.toml` and managed config inputs.
- `../overrides.rs`: CLI dotted-path overrides → TOML “session flags” layer.
- `../merge.rs`: recursive TOML merge.
- `../fingerprint.rs`: stable per-layer hashing and per-key origins traversal.
