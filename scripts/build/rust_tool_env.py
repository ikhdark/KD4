"""Shared Rust compiler-cache and Windows linker environment policy."""

from __future__ import annotations

import os
import shutil
import subprocess
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path

WINDOWS_LLVM_LLD_LINK_DEFAULT = Path("C:/Program Files/LLVM/bin/lld-link.exe")
_SCOOP_LLVM_LLD_LINK = Path("apps/llvm/current/bin/lld-link.exe")
# Keep core compilation in its existing warm lane family.
CORE_BUILD_PACKAGES = ("codex-core",)
# The Cargo settings shared by KD4 and KDA builds live beside this file.
SHARED_RUST_SETTINGS = Path(__file__).resolve().parent
SHARED_CARGO_CONFIG = SHARED_RUST_SETTINGS / "cargo-config.toml"


# CreateProcess accepts at most one process priority class. Keep an explicit caller choice.
def batch_creation_flags(flags: int = 0) -> int:
    if os.name != "nt":
        return flags
    classes = (
        subprocess.IDLE_PRIORITY_CLASS | subprocess.BELOW_NORMAL_PRIORITY_CLASS
        | subprocess.NORMAL_PRIORITY_CLASS | subprocess.ABOVE_NORMAL_PRIORITY_CLASS
        | subprocess.HIGH_PRIORITY_CLASS | subprocess.REALTIME_PRIORITY_CLASS
    )
    return flags if flags & classes else flags | subprocess.BELOW_NORMAL_PRIORITY_CLASS


def lower_batch_process_priority() -> None:
    """Set priority in the real Python entrypoint, after any venv redirector."""
    if os.name != "nt":
        return
    import ctypes
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.GetCurrentProcess.argtypes = ()
    kernel.GetCurrentProcess.restype = wintypes.HANDLE
    kernel.SetPriorityClass.argtypes = (wintypes.HANDLE, wintypes.DWORD)
    kernel.SetPriorityClass.restype = wintypes.BOOL
    if not kernel.SetPriorityClass(kernel.GetCurrentProcess(), subprocess.BELOW_NORMAL_PRIORITY_CLASS):
        raise ctypes.WinError(ctypes.get_last_error())


def compiler_creation_flags(
    command: Sequence[str], cargo_subcommand_index: Callable[[Sequence[str]], int | None], flags: int = 0,
) -> int:
    """Apply background priority only to finite compilation, not cargo run/watch."""
    if os.name != "nt" or not command:
        return flags
    tool = 0
    if Path(command[0]).stem.casefold() == "rustup" and len(command) > 1 and command[1] == "run":
        tool = 4 if len(command) > 2 and command[2] == "--install" else 3
    if tool >= len(command):
        return flags
    program = Path(command[tool]).stem.casefold()
    if program in {"rustc", "rustdoc"}:
        return batch_creation_flags(flags)
    if program == "cargo":
        index = cargo_subcommand_index(command[tool:])
        if index is not None and command[tool + index] in {
            "build", "b", "check", "c", "clippy", "doc", "d", "rustc", "rustdoc",
        }:
            return batch_creation_flags(flags)
    return flags


def direct_compiler_env(env: Mapping[str, str]) -> dict[str, str]:
    """Keep managed compilation independent of the shared sccache daemon."""
    updates: dict[str, str] = {}
    for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
        value = env.get(name, env.get(f"CARGO_BUILD_{name}"))
        if value is None or is_sccache_wrapper(value):
            # Empty overrides Cargo configuration; deleting the variable would
            # allow an inherited rustc-wrapper setting to select sccache again.
            updates[name] = ""
    return updates


def installed_kd4_cargo(env: Mapping[str, str]) -> Path | None:
    """Match the publisher's Get-CodexRustCargoPath without bypassing Rustup."""
    program_files = env.get("ProgramW6432") or env.get("ProgramFiles")
    if program_files and Path(program_files).is_absolute():
        dispatcher = Path(program_files) / "KD4 Cargo" / "cargo.exe"
        if dispatcher.is_file():
            return dispatcher
    return None


def local_rust_env(
    env: Mapping[str, str],
    *,
    repo_root: Path | None = None,
    which: Callable[[str], str | None] = shutil.which,
) -> dict[str, str]:
    """Shared, probe-free defaults for Just, lane and direct Cargo entrypoints."""
    # A build must never install a toolchain as a side effect.
    updates = {**direct_compiler_env(env), "RUSTUP_AUTO_INSTALL": "0"}
    if env.get("CI", "").lower() not in ("", "0", "false", "no"):
        return updates
    if not env.get("CARGO_NET_GIT_FETCH_WITH_CLI"):
        updates["CARGO_NET_GIT_FETCH_WITH_CLI"] = "true"
    missing_linkers = [
        f"CARGO_TARGET_{target}_PC_WINDOWS_MSVC_LINKER"
        for target in ("X86_64", "AARCH64")
        if not env.get(f"CARGO_TARGET_{target}_PC_WINDOWS_MSVC_LINKER")
    ]
    if missing_linkers and (linker := find_windows_lld_link(env, which=which)):
        updates.update(dict.fromkeys(missing_linkers, linker))
    return updates


def cargo_package_specs(args: Sequence[str]) -> list[str]:
    """Read Cargo package selectors before the compiler/test separator."""
    packages: list[str] = []
    tokens = iter(args)
    for token in tokens:
        if token == "--":
            break
        spec = None
        if token in {"-p", "--package"}:
            spec = next(tokens, None)
            if spec == "--":
                break
        elif token.startswith("--package="):
            spec = token[len("--package=") :]
        elif token.startswith("-p"):
            spec = token[2:].removeprefix("=")
        if spec and not spec.startswith("-"):
            packages.append(spec)
    return packages


def is_sccache_wrapper(value: str) -> bool:
    leaf = value.replace("\\", "/").rsplit("/", 1)[-1].casefold()
    return value.casefold() in {"sccache", "sccache.exe"} or leaf in {
        "sccache",
        "sccache.exe",
    }


def windows_lld_link_fallbacks(
    env: Mapping[str, str],
    *,
    default_path: Path = WINDOWS_LLVM_LLD_LINK_DEFAULT,
) -> tuple[Path, ...]:
    candidates: list[Path] = []
    scoop = env.get("SCOOP")
    if scoop:
        candidates.append(Path(scoop) / _SCOOP_LLVM_LLD_LINK)
    user_profile = env.get("USERPROFILE")
    if user_profile:
        candidates.append(Path(user_profile) / "scoop" / _SCOOP_LLVM_LLD_LINK)
    candidates.append(default_path)

    seen: set[str] = set()
    unique: list[Path] = []
    for candidate in candidates:
        key = os.path.normcase(os.path.normpath(str(candidate)))
        if key not in seen:
            seen.add(key)
            unique.append(candidate)
    return tuple(unique)


def find_windows_lld_link(
    env: Mapping[str, str],
    *,
    which: Callable[[str], str | None],
    default_path: Path = WINDOWS_LLVM_LLD_LINK_DEFAULT,
) -> str | None:
    on_path = which("lld-link")
    if on_path:
        return on_path
    for candidate in windows_lld_link_fallbacks(env, default_path=default_path):
        if candidate.is_file():
            return str(candidate)
    return None
