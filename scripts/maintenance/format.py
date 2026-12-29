#!/usr/bin/env python3
"""Format repository sources or check that they are already formatted."""

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import argparse
import shlex
import shutil
import sys
import tempfile
from collections.abc import Sequence
from concurrent.futures import as_completed
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.common.process_owner import (  # noqa: E402 - direct script bootstrap above
    OwnedThreadPoolExecutor as ThreadPoolExecutor,
)
from scripts.common.process_owner import run_finite  # noqa: E402
from scripts.common.tool_versions import RUSTFMT_TOOLCHAIN  # noqa: E402

PRETTIER_TARGETS = (
    "*.json",
    "*.md",
    "**/*.js",
    "pnpm-workspace.yaml",
    "sdk/typescript/**/*.ts",
)
OUTPUT_PREVIEW_BYTES = 4096
FORMATTER_NAMES = ("just", "rust", "prettier", "python-sdk", "python-scripts")
# The others run only when --only names them or with --all.
DEFAULT_FORMATTERS = ("just", "rust")


@dataclass(frozen=True)
class Command:
    args: tuple[str, ...]
    cwd: Path = REPO_ROOT
    continue_on_changes: bool = False


@dataclass(frozen=True)
class FormatterGroup:
    name: str
    commands: tuple[Command, ...]


@dataclass(frozen=True)
class FormatterResult:
    name: str
    output: str
    returncode: int


def just_formatter_group(*, check: bool) -> FormatterGroup:
    args = ["just", "--unstable", "--fmt"]
    if check:
        args.append("--check")
    return FormatterGroup("Just", (Command(tuple(args)),))


def rust_formatter_group(
    *, check: bool, packages: Sequence[str] = ()
) -> FormatterGroup:
    # Invoke Rustup explicitly so formatting does not depend on `cargo` being
    # the Rustup proxy (for example, Scoop may place its own cargo shim first).
    args = [
        "pwsh", "-NoProfile", "-File", str(REPO_ROOT / "scripts/maintenance/format-rust.ps1"),
        RUSTFMT_TOOLCHAIN,
    ]
    if check:
        args.append("--check")
    for package in dict.fromkeys(packages):
        args.extend(["--package", package])
    command = Command(
        tuple(args),
        REPO_ROOT / "codex-rs",
    )
    return FormatterGroup("Rust", (command,))


def prettier_formatter_group(*, check: bool) -> FormatterGroup:
    mode = "--check" if check else "--write"
    return FormatterGroup(
        "Prettier",
        (Command((shutil.which("pnpm") or "pnpm", "exec", "prettier", mode, *PRETTIER_TARGETS)),),
    )


def python_sdk_formatter_group(*, check: bool) -> FormatterGroup:
    # Each `--project` retains its local dependency and Ruff configuration context.
    uv_run_args = [
        "uv",
        "run",
        "--frozen",
        "--project",
        "sdk/python",
        "--only-group",
        "format",
    ]
    format_args = [
        *uv_run_args,
        "ruff",
        "format",
    ]
    if check:
        format_args.append("--check")
        # `ruff check --diff` reports lint-driven rewrites without changing files.
        # It is the check-mode counterpart of `--fix --fix-only`, not a full lint gate.
        lint_args = ["ruff", "check", "--diff"]
    else:
        # Ruff's lint fixer and formatter are separate passes: the first applies
        # fixable lint rewrites, while the second formats source layout.
        lint_args = ["ruff", "check", "--fix", "--fix-only"]

    return FormatterGroup(
        "Python SDK",
        (
            Command(
                (*uv_run_args, *lint_args, "sdk/python"), continue_on_changes=check
            ),
            Command((*format_args, "sdk/python")),
        ),
    )


def python_scripts_formatter_group(*, check: bool) -> FormatterGroup:
    args = ["uv", "run", "--frozen", "--project", "scripts", "ruff", "format"]
    if check:
        args.append("--check")
    args.append("scripts")
    return FormatterGroup("Python scripts", (Command(tuple(args)),))


def formatter_groups(
    *, check: bool, names: Sequence[str], rust_packages: Sequence[str]
) -> tuple[FormatterGroup, ...]:
    create = {
        "just": lambda: just_formatter_group(check=check),
        "rust": lambda: rust_formatter_group(check=check, packages=rust_packages),
        "prettier": lambda: prettier_formatter_group(check=check),
        "python-sdk": lambda: python_sdk_formatter_group(check=check),
        "python-scripts": lambda: python_scripts_formatter_group(check=check),
    }
    return tuple(create[name]() for name in FORMATTER_NAMES if name in names)


def run_formatter_group(group: FormatterGroup) -> FormatterResult:
    """Run one formatter group sequentially and return its buffered output."""
    output: list[str] = []
    returncode = 0
    for command in group.commands:
        output.append(f"$ {shlex.join(command.args)}\n")
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            newline="",
            prefix="codex-formatter-",
            suffix=".log",
            delete=False,
        ) as log:
            log_path = Path(log.name)
            try:
                process = run_finite(command.args, cwd=command.cwd, observe=log.write)
            except BaseException:
                print(f"Full formatter log: {log_path}", file=sys.stderr)
                raise
        preview = process.stdout
        preview_bytes = preview.encode("utf-8")
        if process.output_truncated or len(preview_bytes) > OUTPUT_PREVIEW_BYTES:
            output.append(f"[output preview: final {OUTPUT_PREVIEW_BYTES} bytes at most]\n")
            output.append(f"Full formatter log: {log_path}\n")
            # Discard a partial leading UTF-8 sequence after applying the byte cap.
            preview = preview_bytes[-OUTPUT_PREVIEW_BYTES:].decode("utf-8", errors="ignore")
        else:
            log_path.unlink()
        if process.status not in {"passed", "failed"}:
            output.append(f"[{process.status}]\n")
        output.append(preview)
        if preview and not preview.endswith("\n"):
            output.append("\n")
        if process.returncode != 0:
            if process.returncode == 1 and command.continue_on_changes:
                returncode = 1
                continue
            return FormatterResult(group.name, "".join(output), process.returncode)

    return FormatterResult(group.name, "".join(output), returncode)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--check",
        action="store_true",
        help="check formatting without modifying files",
    )
    mode.add_argument(
        "--write",
        action="store_true",
        help="write formatting changes (the default when no mode is provided)",
    )
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument(
        "--all",
        action="store_true",
        help="run every formatter group, including both SDKs and the Python scripts",
    )
    selection.add_argument(
        "--only",
        action="append",
        choices=FORMATTER_NAMES,
        help="run only the named formatter group; repeatable "
        f"(default: {', '.join(DEFAULT_FORMATTERS)})",
    )
    parser.add_argument(
        "--rust-package",
        action="append",
        default=[],
        metavar="PACKAGE",
        help="limit Rust formatting to a Cargo package; repeat for multiple packages",
    )
    args = parser.parse_args(argv)
    names = FORMATTER_NAMES if args.all else args.only or DEFAULT_FORMATTERS
    if args.rust_package and "rust" not in names:
        parser.error("--rust-package requires the Rust formatter to be selected")
    groups = formatter_groups(
        check=args.check, names=names, rust_packages=args.rust_package
    )

    failures: list[str] = []
    with ThreadPoolExecutor(max_workers=len(groups)) as executor:
        futures = {}
        for group in groups:
            print(f"Starting {group.name} formatter...", flush=True)
            futures[executor.submit(run_formatter_group, group)] = group.name
        for future in as_completed(futures):
            result = future.result()
            print(f"==> {result.name} formatter finished")
            print(result.output, end="")
            if result.returncode != 0:
                failures.append(result.name)

    if failures:
        print(f"Formatting failed: {', '.join(failures)}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
