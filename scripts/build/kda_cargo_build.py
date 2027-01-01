"""Run a Windows Cargo compilation with the shared development-build budget.

This build adapter is independent of KDA's Rust product and analysis runtime.
It does not install tools, publish executables, change Cargo profiles or select
another target directory. Compiler JSON stays on stdout; telemetry is on stderr.
"""
from __future__ import annotations

if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path
    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))

import argparse
import contextlib
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import sys
import tempfile
import time
import tomllib
from typing import Sequence

from scripts.build.cargo_resources import (
    WindowsResources,
    _DIRECT_CARGO_BUILDS,
    _DIRECT_CARGO_SHORTHANDS,
    _direct_cargo_subcommand_index,
    _publication_error,
    cargo_build_option,
    cargo_short_release,
    run_build,
)
from scripts.build.rust_tool_env import local_rust_env
from scripts.common.atomic_json import write_json_atomic
from scripts.common.process_owner import CleanupFailed, retain_primary_failure

KD4_ROOT = Path(__file__).resolve().parents[2]
KD4_TOOLCHAIN = "codex-rs/rust-toolchain.toml"
KD4_CARGO_CONFIG = "scripts/build/cargo-config.toml"


def _read_toolchain():
    source = (KD4_ROOT / KD4_TOOLCHAIN).read_bytes()
    channel = tomllib.loads(source.decode("utf-8"))["toolchain"]["channel"]
    if not isinstance(channel, str) or not re.fullmatch(r"[A-Za-z0-9_.-]+", channel):
        raise ValueError("expected a named Rust toolchain channel")
    return channel, source


def _delivery_recipe(preview: Path) -> dict:
    """Prepare the shared recipe for an owned, relocated KDA source snapshot."""
    if (not preview.is_absolute() or preview.name != "src" or preview.resolve(strict=True) != preview
            or not (preview / "Cargo.toml").is_file()):
        raise ValueError("expected the absolute src directory of a private delivery snapshot")
    config = KD4_ROOT / KD4_CARGO_CONFIG
    raw = config.read_bytes()
    args = [] if os.environ.get("RUSTUP_TOOLCHAIN") else [f"+{_read_toolchain()[0]}"]
    # Cargo reads a mandatory project include even with an explicit --config.
    # Supply the identical bytes at that relative path in the owned scratch
    # container; do not edit the snapshotted project config or add the same
    # flags twice. Former KDA layouts still receive the explicit config.
    staged = None
    local = preview / ".cargo/config"
    if not local.is_file():
        local = local.with_suffix(".toml")
    if local.is_file():
        document = tomllib.loads(local.read_text(encoding="utf-8"))
        if {"path": "../../kd4/scripts/build/cargo-config.toml"} in document.get("include", []):
            owner = preview.parent / "kd4"
            owner.mkdir()
            staged = owner / KD4_CARGO_CONFIG
            staged.parent.mkdir(parents=True)
            with staged.open("xb") as handle:
                handle.write(raw)
    if staged is None:
        args.extend(["--config", str(config)])
    return {"args": args, "configSha256": hashlib.sha256(raw).hexdigest(),
            "stagedConfig": None if staged is None else str(staged)}


def _cargo_options(args: Sequence[str]):
    """Yield Cargo options and their values without inspecting forwarded argv."""
    index = 0
    while index < len(args) and args[index] != "--":
        token = args[index]
        try:
            parsed = cargo_build_option(args, index)
        except ValueError:
            # Leave invalid argv to managed Cargo's validation/settlement.
            return
        flag, value, width = parsed if parsed is not None else (token, None, 1)
        yield token, flag, value
        index += width


def _selected_profile(options) -> str:
    for token, flag, value in options:
        if flag == "--profile":
            return value
        if flag == "--release" or cargo_short_release(token):
            return "release"
    return "dev"


_JSON_MESSAGE_FORMATS = {
    "json", "json-render-diagnostics", "json-diagnostic-short",
    "json-diagnostic-rendered-ansi",
}
_TARGET_SELECTORS = {
    "--lib", "--bin", "--bins", "--example", "--examples",
    "--test", "--tests", "--bench", "--benches", "--all-targets",
}
_CARGO_FRAME_LIMIT = 8 * 1024 * 1024


def _uses_json_messages(options) -> bool:
    # Cargo appends repeat occurrences, splits commas, and each JSON
    # modifier independently selects JSON output.
    return any(
        _JSON_MESSAGE_FORMATS.intersection(value.lower().split(","))
        for _, flag, value in options if flag == "--message-format"
    )


def _required_artifact(command, index, options, checkout):
    """Require an artifact when the invocation unambiguously builds KDA's bin."""
    if any(flag == "-C" for _, flag, _ in _cargo_options(command[1:index])):
        return False
    manifest = checkout / "Cargo.toml"
    packages = []
    for _, flag, value in options:
        if flag in {"-C", "--exclude", "--compile-time-deps"}:
            return False
        if flag in {"--package", "-p"}:
            packages.append(value)
        if flag == "--manifest-path":
            try:
                if (checkout / value).resolve() != manifest:
                    return False
            except (OSError, RuntimeError, ValueError):
                return False  # Cargo owns validation of alternate paths.
    if packages:
        # An explicit selector for this package still requires its artifact.
        # Leave qualified paths and patterns to Cargo; they do not prove a
        # selection here, but a matching artifact is still observed if emitted.
        try:
            package = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
            name = package["name"]
            version = package.get("version")
        except (OSError, ValueError, KeyError, TypeError):
            return False
        selectors = {name} if isinstance(name, str) else set()
        if selectors and isinstance(version, str):
            selectors.update((f"{name}@{version}", f"{name}:{version}"))
        if selectors.isdisjoint(packages):
            return False
    return (
        not any(flag in _TARGET_SELECTORS for _, flag, _ in options)
        or any(flag in {"--bins", "--all-targets"} or (flag, value) == ("--bin", "cargo-kda")
               for _, flag, value in options)
    )


def _proof_skip_reason(cwd, checkout, subcommand, options):
    if cwd != checkout:
        return "working-directory-is-not-kda-checkout-root"
    if subcommand not in {"build", "b"}:
        return "subcommand-does-not-build-kda-executable"
    if not _uses_json_messages(options):
        return "cargo-message-format-is-not-json"
    if any(flag in {"--unit-graph", "--help"} or re.match(r"^-[qvr]*h", token)
           for token, flag, _ in options):
        return "cargo-request-does-not-compile"
    return None


class _CargoBuildOutput:
    """Forward stdout bytes, independently validating completed Cargo frames."""
    def __init__(self, reader, checkout, record, required_artifact):
        self.reader = reader
        self.checkout = checkout
        self.record = record
        self.required_artifact = required_artifact
        self.tail = bytearray()
        self.artifacts = set()
        self.completed = None
        self.issue = None

    def _observe_line(self, line):
        try:
            row = json.loads(line)
        except (UnicodeError, ValueError, RecursionError):
            self.issue = "malformed-cargo-json"
            return
        if not isinstance(row, dict) or not isinstance(row.get("reason"), str):
            self.issue = "malformed-cargo-record"
            return
        if self.completed is not None:
            self.issue = "record-after-build-finished"
            return
        if row["reason"] == "build-finished":
            success = row.get("success")
            if type(success) is not bool:
                self.issue = "invalid-build-finished-record"
            else:
                self.completed = success
        elif row["reason"] == "compiler-artifact":
            target = row.get("target")
            profile = row.get("profile")
            manifest = row.get("manifest_path")
            if (not isinstance(target, dict) or target.get("name") != "cargo-kda"
                    or target.get("kind") != ["bin"]
                    or (isinstance(profile, dict) and profile.get("test") is True)
                    or not isinstance(manifest, str)):
                return
            try:
                if Path(manifest).resolve() != self.checkout / "Cargo.toml":
                    return
                executable = row.get("executable")
                if not isinstance(executable, str) or not executable:
                    self.issue = "missing-kda-artifact-path"
                    return
                self.artifacts.add(Path(executable))
            except (OSError, RuntimeError, ValueError):
                self.issue = "invalid-kda-artifact-path"

    def _observe_chunk(self, chunk):
        start = 0
        while self.issue is None and start < len(chunk):
            newline = chunk.find(b"\n", start)
            end = len(chunk) if newline < 0 else newline
            if len(self.tail) + end - start > _CARGO_FRAME_LIMIT:
                self.issue = "oversized-cargo-record"
                self.tail.clear()
                break
            if newline < 0:
                self.tail.extend(chunk[start:])
                break
            if self.tail:
                self.tail.extend(chunk[start:end])
                self._observe_line(self.tail)
                self.tail.clear()
            else:
                self._observe_line(chunk[start:end])
            start = end + 1

    def forward(self):
        while chunk := self.reader.read(64 * 1024):
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            self._observe_chunk(chunk)

    def finish(self, result):
        self.forward()
        state = self.record["resources"]["compilerDependencyProof"]
        if result.returncode:
            state.update(status="skipped", reason="cargo-exited-unsuccessfully")
            return
        issue = self.issue
        if issue is None:
            if self.tail:
                issue = "unterminated-cargo-record"
            elif self.completed is not True:
                issue = "missing-successful-build-finished"
            elif len(self.artifacts) > 1:
                issue = "multiple-kda-artifacts"
            elif not self.artifacts and self.required_artifact:
                issue = "missing-kda-artifact"
        if issue is not None:
            state.update(status="failed", reason=issue)
            raise ValueError(f"cannot bind compiler dependencies to a completed KDA artifact: {issue}")
        if not self.artifacts:
            state.update(status="skipped", reason="no-kda-executable-selected")
            return
        from scripts.build.compiler_dependency_proof import publish_compiler_dependency_proof
        executable = next(iter(self.artifacts))
        state.update(status="failed", reason="dependency-proof-not-published")
        proof = publish_compiler_dependency_proof(self.checkout, executable)
        # Bind the bytes observed under build custody before handing this
        # mutable Cargo path to a consumer such as update-local.ps1.
        self.record["cargoArtifact"] = {"path": str(executable), "sha256": proof.stem}
        state.update(status="published")
        del state["reason"]


@contextlib.contextmanager
def _cargo_output_spool():
    spool = tempfile.TemporaryDirectory(prefix="kda-cargo-output-")
    try:
        yield spool.name
    finally:
        with retain_primary_failure(sys.exception(), "Cargo output spool cleanup"):
            spool.cleanup()


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    parser = argparse.ArgumentParser(description=__doc__)
    if argv[:1] == ["--delivery-preview"]:
        parser.add_argument("--delivery-preview", required=True, type=Path)
        try:
            print(json.dumps(_delivery_recipe(parser.parse_args(argv).delivery_preview)))
        except (OSError, ValueError, KeyError, TypeError) as error:
            parser.error(f"cannot prepare the shared KDA delivery recipe: {error}")
        return 0
    parser.add_argument("--repo-root", type=Path, required=True,
                        help="Absolute KDA checkout root supplied by the KDA launcher.")
    parser.add_argument("--cwd", type=Path,
                        help="Cargo working directory (default: the KDA checkout).")
    parser.add_argument("--timing-json", type=Path,
                        help="New wrapper timing JSON; never overwrite an existing file.")
    parser.add_argument("cargo_args", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    if not args.repo_root.is_absolute():
        parser.error("--repo-root must name an absolute KDA checkout")
    checkout = args.repo_root.resolve(strict=True)
    launcher = checkout / "scripts/build-cargo.ps1"
    if not launcher.is_file() or not (checkout / "Cargo.toml").is_file():
        parser.error("--repo-root must name a KDA checkout")
    cargo_args = args.cargo_args[1:] if args.cargo_args[:1] == ["--"] else args.cargo_args
    cargo = shutil.which("cargo")
    if cargo is None:
        parser.error("an existing Cargo executable is required; no provisioning")
    command = [cargo, *cargo_args]
    index = _direct_cargo_subcommand_index(command)
    if index is None or _DIRECT_CARGO_SHORTHANDS.get(command[index], command[index]) not in _DIRECT_CARGO_BUILDS:
        parser.error("select a direct Cargo compilation after -- (build, check, clippy, rustc or doc)")
    cwd = (checkout if args.cwd is None else args.cwd).resolve(strict=True)
    if not cwd.is_dir():
        parser.error("--cwd must name an existing directory")

    # Keep explicit Cargo/rustup selections and preserve the foreign
    # checkout's toolchain for --cwd build workloads.
    toolchain_source = None
    if (cwd.is_relative_to(checkout) and not command[1].startswith("+")
            and not os.environ.get("RUSTUP_TOOLCHAIN")):
        try:
            channel, toolchain_source = _read_toolchain()
        except (OSError, ValueError, KeyError, TypeError) as error:
            parser.error(f"cannot read the shared Rust pin in {KD4_ROOT / KD4_TOOLCHAIN}: {error}")
        command.insert(1, f"+{channel}")
        index += 1

    started = time.perf_counter()
    record = {
        "schemaVersion": 1, "status": "running", "exitCode": None, "cargoExitCode": None,
        "command": command, "cwd": str(cwd),
        "cacheClassification": "unknown; conservative cold memory reservation, not a cache invalidation",
        # The resource owner records policySource from the actual parsed bytes.
        "resources": {},
    }
    if args.timing_json is not None:
        # These identities describe a requested timing receipt. Ordinary builds
        # should not depend on reading timing-only inputs.
        record["runnerSources"] = {
            name: hashlib.sha256((owner / name).read_bytes()).hexdigest()
            for owner, name in (
                (KD4_ROOT, "scripts/build/kda-cargo.ps1"),
                (KD4_ROOT, "scripts/build/kda_cargo_build.py"),
                (KD4_ROOT, "scripts/build/cargo_resources.py"),
                (KD4_ROOT, "scripts/build/cargo_config.py"),
                (KD4_ROOT, "scripts/build/cargo-config.toml"),
                (KD4_ROOT, "scripts/build/compiler_dependency_proof.py"),
                (KD4_ROOT, "scripts/common/process_owner.py"),
                (KD4_ROOT, "scripts/common/windows_process.py"),
                (KD4_ROOT, "scripts/common/atomic_json.py"),
                (KD4_ROOT, "scripts/build/rust_tool_env.py"),
                (checkout, "scripts/build-cargo.ps1"),
            )
        }
        if toolchain_source is not None:
            record["runnerSources"][KD4_TOOLCHAIN] = hashlib.sha256(toolchain_source).hexdigest()
        write_json_atomic(args.timing_json, record, exclusive=True)
    try:
        env = os.environ.copy()
        env.update(local_rust_env(env))
        options = tuple(_cargo_options(command[index + 1:]))
        env["KDA_BUILD_SELECTED_PROFILE"] = _selected_profile(options)
        resources = record["resources"]
        run_options = dict(cwd=cwd, env=env, resource_record=resources,
                           cold=True, direct_cargo=True, stderr=sys.stderr)
        skip_reason = _proof_skip_reason(cwd, checkout, command[index], options)
        resources["compilerDependencyProof"] = (
            {"status": "skipped", "reason": skip_reason} if skip_reason else
            {"status": "not-complete", "reason": "cargo-output-not-finalized"}
        )
        if skip_reason is None:
            required_artifact = _required_artifact(command, index, options, checkout)
            # The spool forwards unchanged JSON during the build and lets the
            # lease owner bind its depfile before admitting another build.
            evidence_owner = cwd / ".kda" / "analyzer-dependencies"
            evidence_owner.mkdir(parents=True, exist_ok=True)
            if evidence_owner.resolve().parts != evidence_owner.parts:
                raise ValueError("compiler dependency coordination path is aliased")
            # A resource reservation does not serialize two same-checkout
            # builds. Own this proof lane through Cargo exit and collection.
            with (WindowsResources().coordination(evidence_owner, timeout=1800.0),
                  _cargo_output_spool() as spool):
                output = Path(spool) / "cargo.jsonl"
                with output.open("xb", buffering=0) as writer, output.open("rb") as reader:
                    observer = _CargoBuildOutput(reader, cwd, record, required_artifact)
                    try:
                        result = run_build(command, stdout=writer, observe_output=observer.forward,
                                           after_output=observer.finish, **run_options)
                    except BaseException as primary:
                        with retain_primary_failure(primary, "Cargo output forwarding"):
                            observer.forward()
                        raise
        else:
            result = run_build(command, stdout=sys.stdout, **run_options)
        record.update(status="complete" if result.returncode == 0 else "failed",
                      exitCode=result.returncode)
    except KeyboardInterrupt:
        record.update(status="cancelled", exitCode=130)
    except (OSError, RuntimeError, ValueError) as error:
        cargo_exit = record["resources"].get("cargoExitCode")
        # Spool/proof errors must not replace an ordinary Cargo failure.
        # An unconfirmed process cleanup is still authoritative.
        exit_code = cargo_exit if cargo_exit and not isinstance(error, CleanupFailed) else 2
        record.update(status="failed", exitCode=exit_code, error=str(error))
        if notes := getattr(error, "__notes__", None):
            record["errorNotes"] = list(notes)
        with contextlib.suppress(Exception):
            print(f"managed Cargo compilation failed: {error}", file=sys.stderr)
    finally:
        record["cargoExitCode"] = record["resources"].get("cargoExitCode")
        record["totalMs"] = (time.perf_counter() - started) * 1000
        if args.timing_json is not None:
            try:
                write_json_atomic(args.timing_json, record)
            except Exception as error:
                _publication_error(record, "Cargo timing receipt", args.timing_json, error)
                if record["exitCode"] == 0:
                    # The child succeeded, but its requested timing deliverable
                    # did not; never turn another primary failure into success.
                    record.update(status="failed", exitCode=2)
    return record["exitCode"]


if __name__ == "__main__":
    sys.exit(main())
