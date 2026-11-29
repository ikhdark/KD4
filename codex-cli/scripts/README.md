# Local npm packaging

Use `scripts/codex_package/stage_npm_packages.py` from the repository root to
stage local tarballs. This prepares packages; it does not publish them. Publishing
or republishing requires explicit permission.

For a prehydrated canonical vendor tree containing both supported Windows targets
(`x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`):

```powershell
python .\scripts\codex_package\stage_npm_packages.py `
  --release-version 0.0.0-dev `
  --vendor-src C:\path\to\vendor `
  --package codex `
  --package codex-sdk
```

`--package codex` expands to the launcher plus Windows x64 and ARM64 native
packages. `codex-sdk` stages the TypeScript SDK with a matching CLI dependency.
When staged together, the SDK smoke install uses this run's launcher and
host-native tarballs, without resolving the CLI from a registry. The SDK's
other dependencies still use normal npm resolution; for an offline smoke
install, set `NPM_CONFIG_OFFLINE=true` and point `NPM_CONFIG_CACHE` at a prepared
cache containing those dependencies.
Staging `codex-sdk` also runs `pnpm install --frozen-lockfile` (including dependency
lifecycle scripts) and builds the SDK, even with local `--vendor-src`. It may
download dependencies; local staging is not an offline/no-install check. Inspect
the selected workload and obtain any required setup authorization first.
The helper writes tarballs to `dist/npm/` by default; `--output-dir` overrides it.
After an interruption, rerun the original staging command with the same inputs
and output directory. It automatically reads `.npm-activation.json`, reports
the committed tarballs, and starts at the next one without downloading, building,
or packing again. If all tarballs committed, it only finishes cleanup and reports
success. Once success has been reported, a later command starts a new staging
run. Recovery matches the original package order, release version and source
selection, and verifies the exact tarball bytes recorded in the receipt. A
different request or differently prepared tarball does not take over a pending
activation. If a write was in flight, files disagree with the receipt, or an
older journal cannot establish the request identity, the command stops. Keep
the journal, tarballs, and hidden backup/payload files for manual reconciliation;
do not delete the journal to force a retry. An interruption before the
activation journal was created requires staging again.

Native tarballs contain the canonical runtime tree under `vendor/<target>/`;
the launcher and SDK do not embed native payloads.
Current KD4 native packages do not require or build sandbox helpers.

When intentionally reusing GitHub artifacts instead, replace `--vendor-src` with
an explicit `--workflow-url`, or supply `--workflow-name` and, where needed,
`--github-repo`. The corresponding environment settings are
`CODEX_STAGE_WORKFLOW_NAME` and `CODEX_STAGE_GITHUB_REPO`. There is no implicit
workflow name and no fallback to an upstream workflow. Native staging without
vendor input or a workflow selector fails before GitHub repository discovery.
`--vendor-src` cannot be combined with `--workflow-url` or `--workflow-name`,
including a workflow name selected through the environment.
That route downloads artifacts and requires the configured GitHub tooling/access.

`codex-cli/scripts/build_npm_package.py` remains the package-specific entry point.
It accepts `--package`, `--version` (or `--release-version`), `--staging-dir`, and
`--pack-output`; native packages additionally require `--vendor-src` pointing at
a prehydrated canonical vendor tree. Use the root staging helper for a matching
set of CLI, native, and SDK tarballs, or pass both `--cli-tarball` and
`--native-tarball` with `--package codex-sdk --pack-output` when packing the SDK
against an already staged local set.
An SDK pack with no local pair still resolves its dependencies normally.
`--pack-output` runs the smoke install before returning the tarball. For a
no-install diagnostic of the launcher or a prehydrated native package, stage
with `build_npm_package.py --staging-dir` **without** `--pack-output`, then run
`npm pack --ignore-scripts` in that staged directory. Do not use a startup
hook to suppress installation. This route does not qualify smoke behavior.
For CLI installation, follow the
[local install instructions](../README.npm.md).
