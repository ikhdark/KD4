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
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time
from typing import Sequence

from scripts.build.cargo_resources import (
    WindowsResources,
    _DIRECT_CARGO_BUILDS,
    _DIRECT_CARGO_SHORTHANDS,
    _direct_cargo_subcommand_index,
    _publication_error,
    run_build,
)
from scripts.build.rust_tool_env import local_rust_env
from scripts.common.atomic_json import write_json_atomic

KD4_ROOT = Path(__file__).resolve().parents[2]


def _selected_profile(args: Sequence[str]) -> str:
    # Only Cargo options count: rustc/clippy arguments after -- do not.
    options = iter(args)
    for argument in options:
        if argument == "--":
            break
        if argument == "--profile":
            return next(options, "dev")
        if argument.startswith("--profile="):
            return argument.partition("=")[2]
        if argument == "--release":
            return "release"
        if argument.startswith("-") and not argument.startswith("--"):
            # Cargo accepts clusters such as -qr. Once a short option takes
            # a value, the rest of this token is its value (e.g. -Fr).
            for index, short in enumerate(argument[1:], start=1):
                if short == "r":
                    return "release"
                if short in "CFjmpZ":
                    if index == len(argument) - 1 and next(options, None) == "--":
                        return "dev"
                    break
                if short not in "qv":
                    break
    return "dev"


def _uses_json_messages(args: Sequence[str]) -> bool:
    value = None
    for index, arg in enumerate(args):
        if arg == "--":
            break
        if arg == "--message-format" and index + 1 < len(args):
            value = args[index + 1]
        elif arg.startswith("--message-format="):
            value = arg.partition("=")[2]
    return value is not None and "json" in value.split(",")


class _CargoBuildOutput:
    """Forward Cargo JSON while retaining only this checkout's executable."""
    def __init__(self, reader, checkout):
        self.reader = reader
        self.checkout = checkout
        self.tail = b""
        self.artifacts = set()
        self.completed = False
        self.malformed = False

    def forward(self):
        while chunk := self.reader.read(64 * 1024):
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            if self.malformed:
                continue
            *lines, self.tail = (self.tail + chunk).split(b"\n")
            if len(self.tail) > 8 * 1024 * 1024:
                self.malformed = True
                self.tail = b""
                continue
            for line in lines:
                try:
                    row = json.loads(line)
                except (UnicodeError, ValueError):
                    self.malformed = True
                    continue
                if not isinstance(row, dict):
                    self.malformed = True
                    continue
                if row.get("reason") == "build-finished":
                    self.completed = row.get("success") is True
                target = row.get("target")
                executable = row.get("executable")
                manifest = row.get("manifest_path")
                if (row.get("reason") == "compiler-artifact" and isinstance(target, dict)
                        and target.get("name") == "cargo-kda" and target.get("kind") == ["bin"]
                        and isinstance(executable, str) and isinstance(manifest, str)
                        and Path(manifest).resolve(strict=False) == self.checkout / "Cargo.toml"):
                    self.artifacts.add(Path(executable))

    def finish(self, result):
        self.forward()
        if result.returncode or not self.artifacts:
            return
        if self.malformed or self.tail or not self.completed or len(self.artifacts) != 1:
            raise ValueError("cannot bind compiler dependencies to one completed KDA Cargo artifact")
        from scripts.build.compiler_dependency_proof import publish_compiler_dependency_proof
        publish_compiler_dependency_proof(self.checkout, next(iter(self.artifacts)))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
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

    started = time.perf_counter()
    record = {
        "schemaVersion": 1, "status": "running", "exitCode": None,
        "command": command, "cwd": str(cwd),
        "cacheClassification": "unknown; conservative cold memory reservation, not a cache invalidation",
        "runnerSources": {
            name: hashlib.sha256((owner / name).read_bytes()).hexdigest()
            for owner, name in (
                (KD4_ROOT, "scripts/build/kda-cargo.ps1"),
                (KD4_ROOT, "scripts/build/kda_cargo_build.py"),
                (KD4_ROOT, "scripts/build/cargo_resources.py"),
                (KD4_ROOT, "scripts/build/build-resources.toml"),
                (KD4_ROOT, "scripts/build/cargo-config.toml"),
                (KD4_ROOT, "scripts/build/compiler_dependency_proof.py"),
                (KD4_ROOT, "scripts/common/process_owner.py"),
                (KD4_ROOT, "scripts/common/atomic_json.py"),
                (KD4_ROOT, "scripts/build/rust_tool_env.py"),
                (checkout, "scripts/build-cargo.ps1"),
            )
        },
        "resources": {},
    }
    if args.timing_json is not None:
        write_json_atomic(args.timing_json, record, exclusive=True)
    try:
        env = os.environ.copy()
        env.update(local_rust_env(env, repo_root=checkout))
        env["RUSTUP_AUTO_INSTALL"] = "0"
        env["KDA_BUILD_SELECTED_PROFILE"] = _selected_profile(command[index + 1:])
        run_options = dict(cwd=cwd, env=env, resource_record=record["resources"],
                           cold=True, direct_cargo=True, stderr=sys.stderr)
        if (cwd == checkout and command[index] in {"build", "b"}
                and _uses_json_messages(command[index + 1:])):
            # The spool forwards unchanged JSON during the build and lets the
            # lease owner bind its depfile before admitting another build.
            evidence_owner = cwd / ".kda" / "analyzer-dependencies"
            evidence_owner.mkdir(parents=True, exist_ok=True)
            if evidence_owner.resolve().parts != evidence_owner.parts:
                raise ValueError("compiler dependency coordination path is aliased")
            # A resource reservation does not serialize two same-checkout
            # builds. Own this proof lane through Cargo exit and collection.
            with (WindowsResources().coordination(evidence_owner, timeout=1800.0),
                  tempfile.TemporaryDirectory(prefix="kda-cargo-output-") as spool):
                output = Path(spool) / "cargo.jsonl"
                with output.open("xb", buffering=0) as writer, output.open("rb") as reader:
                    observer = _CargoBuildOutput(reader, cwd)
                    try:
                        result = run_build(command, stdout=writer, observe_output=observer.forward,
                                           after_output=observer.finish, **run_options)
                    finally:
                        observer.forward()
        else:
            result = run_build(command, stdout=sys.stdout, **run_options)
        record.update(status="complete" if result.returncode == 0 else "failed",
                      exitCode=result.returncode)
        return result.returncode
    except KeyboardInterrupt:
        record.update(status="cancelled", exitCode=130)
        return 130
    except (OSError, RuntimeError, ValueError) as error:
        record.update(status="failed", exitCode=2, error=str(error))
        print(f"managed Cargo compilation failed: {error}", file=sys.stderr)
        return 2
    finally:
        record["totalMs"] = (time.perf_counter() - started) * 1000
        if args.timing_json is not None:
            try:
                write_json_atomic(args.timing_json, record)
            except Exception as error:
                _publication_error(record, "Cargo timing receipt", args.timing_json, error)


if __name__ == "__main__":
    sys.exit(main())
