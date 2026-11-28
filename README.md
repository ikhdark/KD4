# KD4

KD4 is a Windows-only, local fork of [OpenAI Codex](https://github.com/openai/codex).
This checkout contains the Rust harness, CLI and app server, Code Mode runtime,
SDKs, and local build/install tooling. It is not the upstream distribution.
Publishing or republishing requires explicit permission.

KD4 runs commands and file tools with full host access; it does not provide an
OS sandbox. Legacy read-only/workspace sandbox selections remain accepted for
client/config compatibility but do not restrict filesystem or network access.
Approval policy, validation restrictions and project/hook trust remain separate.

## Documentation

| Area | Guide |
| --- | --- |
| Repository instructions and evidence policy | [AGENTS.md](AGENTS.md) |
| Build lanes, frozen bundles and formatting | [Repository scripts](scripts/README.md) |
| Optional local inference presets | [llama.cpp presets](scripts/inference/README.md) |
| Windows installation, local publishing and PGO | [Install scripts](scripts/install/README.md) |
| Non-interactive CLI | [`codex exec` guide](codex-rs/exec/README.md) |
| CLI npm wrapper and package staging | [Wrapper](codex-cli/README.npm.md), [packaging scripts](codex-cli/scripts/README.md) |
| Python SDK | [Overview](sdk/python/README.md), [getting started](sdk/python/docs/getting-started.md), [API reference](sdk/python/docs/api-reference.md), [FAQ](sdk/python/docs/faq.md) |
| TypeScript SDK | [SDK guide](sdk/typescript/README.md) |
| Python CLI runtime package | [Runtime packaging](sdk/python-runtime/README.md) |
| Configuration | [Layer loader](codex-rs/config/src/loader/README.md), [schema generation](codex-rs/runtime-config/src/config/schema.md), [configuration provenance](codex-rs/app-server/README.md#configuration-provenance) |
| Harness instructions and tool delivery | [Instruction architecture](codex-rs/core/instruction-architecture.md) |
| Rust workspace owners and process boundaries | [Rust navigation](codex-rs/README.md) |
| Core runtime ownership and request flow | [Core navigation](codex-rs/core/README.md) |
| App-server service and client API | [App-server guide](codex-rs/app-server/README.md), [protocol navigation](codex-rs/app-server-protocol/README.md) |
| Code Mode ownership and input projection | [Client, host, runtime and contract](codex-rs/README.md#code-mode-client-host-runtime-contract), [input projection recipes](codex-rs/code-mode-protocol/input-projection.md) |
| Turn timing | [Critical-path timing](codex-rs/core/critical-path-timing.md), [response-start timing](codex-rs/core/response-start-timing.md), [wall-clock profile](codex-rs/turn-timing/WALL_CLOCK_PROFILE.md) |
| Runtime metrics and exporter requirements | [Runtime metrics and provider diagnostics](codex-rs/runtime-config/src/config/schema.md#runtime-metrics) |
| App-server queue | [Thread queue](codex-rs/app-server/THREAD_QUEUE.md) |
| Execution service | [Exec server](codex-rs/exec-server/README.md) |
| Session persistence | [Rollout storage](codex-rs/rollout/README.md), [SQLite state and recovery](codex-rs/state/README.md) |
| Process and transport utilities | [Process hardening](codex-rs/process-hardening/README.md), [PTY](codex-rs/utils/pty/README.md), [stdio-to-UDS](codex-rs/stdio-to-uds/README.md) |
| Parsing and rendering utilities | [Stream parser](codex-rs/utils/stream-parser/README.md), [templates](codex-rs/utils/template/README.md) |
| Extension API and skill delivery | [Extension API](codex-rs/ext/extension-api/src/), [how bundled skills are delivered](codex-rs/core/instruction-architecture.md#extensions-skills-apps-and-plugin-guidance) |
| Bundled skill guides (task-specific, not repository policy) | [Image generation](codex-rs/skills/src/assets/samples/imagegen/SKILL.md), [OpenAI docs](codex-rs/skills/src/assets/samples/openai-docs/SKILL.md), [plugin creator](codex-rs/skills/src/assets/samples/plugin-creator/SKILL.md), [skill creator](codex-rs/skills/src/assets/samples/skill-creator/SKILL.md), [skill installer](codex-rs/skills/src/assets/samples/skill-installer/SKILL.md) |
| Argument-comment lint | [Dylint guide](tools/argument-comment-lint/README.md) |
| Vendored integration notes | [Transport diagnostic forks](third_party/transport-forks.txt), [Notify patch](third_party/notify/KD4.md), [Tungstenite](third_party/tungstenite/README.md), [V8](third_party/v8/README.md) |
| Vendored upstream references (not KD4 setup or example commands) | [hyper-rustls](third_party/hyper-rustls/README.md), [hyper-util](third_party/hyper-util/README.md), [Notify](third_party/notify/README.md), [reqwest](third_party/reqwest/README.md) |
| Local workspace and historical KD4 reports (read-only; new reports go to KDR) | [Workspace navigation](.codex/README.md), [historical audit library](.codex/audits/README.md) |

## Local development

Run commands from the checkout root unless a guide says otherwise. The root
[justfile](justfile) runs Cargo recipes from `codex-rs`, where
[rust-toolchain.toml](codex-rs/rust-toolchain.toml) and
[.cargo/config.toml](codex-rs/.cargo/config.toml) select the toolchain and build
flags. A standalone `--manifest-path` does not select those working-directory
settings.

With the required tools already available:

```powershell
just --list
just check-lane codex-core
just cargo-lane cli cargo build -p codex-cli -p codex-code-mode-host
```

Use the target directory emitted by the lane owner; lane names include source
identity and are not literal target paths. See the scripts guide for exact
frozen-build receipts and snapshot reuse. `dev` is the normal development
profile; `release` and `pgo` are documented in the install guide. Windows
builds use native CPU tuning and are not portable distribution binaries.

Node/pnpm requirements are declared in [package.json](package.json); Python
requirements belong to each script/SDK project's manifest. Reuse configured
toolchains and environments rather than provisioning the machine as a side
effect of documentation or source inspection.

## Local credential file size

`$CODEX_HOME/auth.json` has a 16 MiB (16,777,216 byte) limit, inclusive.
The limit applies to the actual file bytes read and to the serialized JSON
written by file storage (including Auto's file fallback). It does not cap
credentials stored in the keyring or held only in memory.

An oversized existing file is not loaded, migrated, replaced, or removed by
KD4 credential operations. To recover, move it to a secure backup outside
`CODEX_HOME`, then log in again. Do not truncate it or paste its contents
into logs. Close processes using that home before moving or editing the file
externally; external writers do not participate in KD4's credential transaction.

## Workflow boundaries

[AGENTS.md](AGENTS.md) owns repository policy and links the shared KDR evidence,
acceptance and benchmark workflows. A documented command or registered runner
does not grant permission to execute it. Inspect delegated workloads and follow
Full .5, the fixed validation policy, including its prohibition on test execution and creation.

Local publishing is a separate, explicitly authorized operation: it can replace
the installed bundle, change Desktop routing, and restart processes. Ordinary
builds and documentation updates do not publish.

For the [external package lane](scripts/install/README.md#local-publishing)
(`-SkipBuild -SourceBundleManifest`), an inventory-listed `build-receipt.json`
beside the package entrypoint travels unchanged with a replaced local bundle
when it is at most 4 MiB and records a successful managed build with matching
executable names, sizes, and hashes. An unlisted sidecar is not trusted, and an
old receipt is not carried into a changed bundle. If the installed binaries are
already current, neither they nor their receipt are replaced; frontend and
Desktop operations are separate. Dry runs validate the input without staging or
activation. The local Cargo lane still uses its
content-bound stamp; that stamp is not a managed build receipt or a record of
the instructions selected by a running session.

Saved-session analysis belongs in [KDR’s documentation and scanner workflow](../KDR/docs/README.md).
Historical reports, source snapshots, receipts, and third-party licenses are
retained records, not current task instructions or material to rewrite during a
documentation refresh.
