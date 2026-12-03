#!/usr/bin/env python3

from __future__ import annotations

import shlex
import shutil
import subprocess
import sys
from collections.abc import MutableMapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Never

STRICT_LINTS = [
    "argument-comment-mismatch",
    "uncommented-anonymous-literal-argument",
]
NOISE_LINT = "unknown_lints"
TOOLCHAIN_CHANNEL = "nightly-2025-09-18"

_TARGET_SELECTION_ARGS = {
    "--all-targets",
    "--lib",
    "--bins",
    "--tests",
    "--examples",
    "--benches",
    "--doc",
}
_TARGET_SELECTION_PREFIXES = ("--bin=", "--test=", "--example=", "--bench=")
_TARGET_SELECTION_WITH_VALUE = {"--bin", "--test", "--example", "--bench"}
_PACKAGE_SELECTION_PREFIXES = ("--package=", "-p")


@dataclass
class ParsedWrapperArgs:
    lint_args: list[str]
    cargo_args: list[str]
    has_manifest_path: bool = False
    has_package_selection: bool = False
    has_no_deps: bool = False
    has_library_selection: bool = False
    has_cargo_target_selection: bool = False
    has_fix: bool = False


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def parse_wrapper_args(argv: Sequence[str]) -> ParsedWrapperArgs:
    parsed = ParsedWrapperArgs(lint_args=[], cargo_args=[])
    lint_args, separator, cargo_args = list(argv), False, []
    for i, arg in enumerate(lint_args):
        if arg == "--":
            lint_args, cargo_args, separator = lint_args[:i], lint_args[i + 1 :], True
            break

    manifests: list[str] = []
    workspace = False

    def normalize_selection(args: Sequence[str], *, forwarded: bool) -> list[str]:
        nonlocal workspace
        result: list[str] = []
        offset = 0
        value_options = {"-p", "--package"}
        value_options |= _TARGET_SELECTION_WITH_VALUE if forwarded else {"--lib", "--lib-path"}
        while offset < len(args):
            arg = args[offset]
            offset += 1
            if arg == "--":
                result.extend(args[offset - 1 :])
                break
            if arg == "--manifest-path":
                if offset == len(args) or args[offset].startswith("-"):
                    die("--manifest-path requires a value")
                manifests.append(args[offset])
                offset += 1
                continue
            if arg.startswith("--manifest-path="):
                path = arg.partition("=")[2]
                if not path:
                    die("--manifest-path requires a value")
                manifests.append(path)
                continue
            if arg == "--workspace" or (forwarded and arg == "--all"):
                workspace = True
                parsed.has_package_selection = True
                continue

            result.append(arg)
            if arg in {"-p", "--package"} or arg.startswith(_PACKAGE_SELECTION_PREFIXES):
                parsed.has_package_selection = True
            if forwarded:
                parsed.has_cargo_target_selection |= (
                    arg in _TARGET_SELECTION_ARGS
                    or arg in _TARGET_SELECTION_WITH_VALUE
                    or arg.startswith(_TARGET_SELECTION_PREFIXES)
                )
            else:
                parsed.has_fix |= arg == "--fix"
                parsed.has_no_deps |= arg == "--no-deps"
                parsed.has_library_selection |= (
                    arg in {"--lib", "--lib-path", "--all"}
                    or arg.startswith(("--lib=", "--lib-path="))
                )

            # These options don't consume a separate option-looking token.
            # Cargo in particular allows a forwarded -p without a spec.
            if (
                arg in value_options
                and offset < len(args)
                and not args[offset].startswith("-")
            ):
                result.append(args[offset])
                offset += 1
        return result

    parsed.lint_args = normalize_selection(lint_args, forwarded=False)
    if separator:
        parsed.cargo_args = normalize_selection(cargo_args, forwarded=True)
    if manifests:
        if any(path != manifests[0] for path in manifests[1:]):
            die("Conflicting --manifest-path values")
        parsed.lint_args.extend(["--manifest-path", manifests[0]])
        parsed.has_manifest_path = True
    if workspace:
        parsed.lint_args.append("--workspace")
    return parsed


def build_final_args(parsed: ParsedWrapperArgs, manifest_path: Path) -> list[str]:
    final_args: list[str] = []
    cargo_args = list(parsed.cargo_args)

    if not parsed.has_manifest_path:
        final_args.extend(["--manifest-path", str(manifest_path)])
    if not parsed.has_package_selection and not parsed.has_manifest_path:
        final_args.append("--workspace")
    if not parsed.has_no_deps:
        final_args.append("--no-deps")
    if not parsed.has_fix and not parsed.has_cargo_target_selection:
        cargo_args.append("--all-targets")
    # The pinned lint nightly is older than the rust-version some dependencies
    # declare; the code still checks, so do not let Cargo refuse the run.
    if "--ignore-rust-version" not in cargo_args:
        cargo_args.append("--ignore-rust-version")
    final_args.extend(parsed.lint_args)
    if cargo_args:
        final_args.extend(["--", *cargo_args])
    return final_args


def set_default_lint_env(env: MutableMapping[str, str]) -> None:
    # Dylint's driver splits this variable on whitespace without shell quoting.
    raw_flags = env.get("DYLINT_RUSTFLAGS", "")
    flags = iter(raw_flags.split())
    explicit_lints: set[str] = set()
    allows_noise_lint = False
    short_levels = {"-A", "-W", "-D", "-F"}
    long_levels = {"--allow", "--warn", "--deny", "--forbid", "--force-warn"}
    for flag in flags:
        if flag == "--":
            break
        level, value = flag, None
        if flag in short_levels or flag in long_levels:
            value = next(flags, "")
        elif flag[:2] in short_levels:
            level, value = flag[:2], flag[2:]
        elif flag.partition("=")[0] in long_levels:
            level, _, value = flag.partition("=")
        if value is not None:
            lint = value.replace("_", "-")
            explicit_lints.add(lint)
            allows_noise_lint |= (
                level in {"-A", "--allow"} and lint == NOISE_LINT.replace("_", "-")
            )

    defaults = [f"-D {lint}" for lint in STRICT_LINTS if lint not in explicit_lints]
    if not allows_noise_lint:
        defaults.append(f"-A {NOISE_LINT}")
    if defaults:
        env["DYLINT_RUSTFLAGS"] = " ".join([raw_flags, *defaults]).lstrip()
    if not env.get("CARGO_INCREMENTAL"):
        env["CARGO_INCREMENTAL"] = "0"


def die(message: str) -> Never:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def require_command(name: str, install_message: str | None = None) -> str:
    executable = shutil.which(name)
    if executable is None:
        if install_message is None:
            die(f"{name} is required but was not found on PATH.")
        die(install_message)
    return executable


def run_capture(
    args: Sequence[str], env: MutableMapping[str, str] | None = None
) -> str:
    try:
        completed = subprocess.run(
            list(args),
            capture_output=True,
            check=True,
            env=None if env is None else dict(env),
            text=True,
        )
    except subprocess.CalledProcessError as error:
        command = shlex.join(str(part) for part in error.cmd)
        stderr = error.stderr.strip()
        stdout = error.stdout.strip()
        output = stderr or stdout
        if output:
            die(f"{command} failed:\n{output}")
        die(f"{command} failed with exit code {error.returncode}")
    return completed.stdout.strip()


def ensure_source_prerequisites(env: MutableMapping[str, str]) -> None:
    require_command(
        "cargo-dylint",
        "argument-comment-lint source wrapper requires cargo-dylint and dylint-link.\n"
        "Install them with:\n"
        "  cargo install cargo-dylint dylint-link",
    )
    require_command(
        "dylint-link",
        "argument-comment-lint source wrapper requires cargo-dylint and dylint-link.\n"
        "Install them with:\n"
        "  cargo install cargo-dylint dylint-link",
    )
    require_command(
        "rustup",
        "argument-comment-lint source wrapper requires rustup.\n"
        "Install rustup and make it available on PATH, then rerun this wrapper.\n"
        f"After rustup is available, install the {TOOLCHAIN_CHANNEL} toolchain with:\n"
        f"  rustup toolchain install {TOOLCHAIN_CHANNEL} \\\n"
        "    --component llvm-tools-preview \\\n"
        "    --component rustc-dev \\\n"
        "    --component rust-src",
    )
    toolchains = run_capture(["rustup", "toolchain", "list"], env=env)
    if not any(line.startswith(TOOLCHAIN_CHANNEL) for line in toolchains.splitlines()):
        die(
            "argument-comment-lint source wrapper requires the "
            f"{TOOLCHAIN_CHANNEL} toolchain with rustc-dev support.\n"
            "Install it with:\n"
            f"  rustup toolchain install {TOOLCHAIN_CHANNEL} \\\n"
            "    --component llvm-tools-preview \\\n"
            "    --component rustc-dev \\\n"
            "    --component rust-src"
        )


def exec_command(command: Sequence[str], env: MutableMapping[str, str]) -> Never:
    try:
        completed = subprocess.run(list(command), env=dict(env), check=False)
    except FileNotFoundError:
        die(f"{command[0]} is required but was not found on PATH.")
    raise SystemExit(completed.returncode)
