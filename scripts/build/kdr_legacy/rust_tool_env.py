"""Direct Rust compiler and Windows linker environment policy."""

from __future__ import annotations

import os
import subprocess
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path

from scripts.build.managed_cargo.paths import REPO_ROOT

WINDOWS_LLVM_LLD_LINK_DEFAULT = Path("C:/Program Files/LLVM/bin/lld-link.exe")
_SCOOP_LLVM_LLD_LINK = Path("apps/llvm/current/bin/lld-link.exe")
# Keep core compilation in its existing warm lane family.
CORE_BUILD_PACKAGES = ("codex-core",)
# KD4 owns the Cargo settings shared by KD4, KDR and KDA builds; KDR keeps no copy.
_kd4 = REPO_ROOT.parent / "KD4"
SHARED_RUST_SETTINGS = _kd4 / "scripts" / "build"
if not (SHARED_RUST_SETTINGS / "cargo-config.toml").is_file():
    SHARED_RUST_SETTINGS = _kd4 / "codex-rs" / "rust-settings"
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


def local_rust_env(
    env: Mapping[str, str],
    *,
    repo_root: Path | None = None,
    which: Callable[[str], str | None] | None = None,
) -> dict[str, str]:
    """Shared, probe-free defaults for Just, lane and direct Cargo entrypoints."""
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


def _lld_link_on_path(env: Mapping[str, str]) -> str | None:
    # shutil.which accepts a PATH override, but reads PATHEXT and the default
    # current-directory policy from the ambient process on Windows.
    env = {name.upper(): value for name, value in env.items()}
    path = env.get("PATH", os.defpath)
    if not path:
        return None
    folders = path.split(os.pathsep)
    if "NODEFAULTCURRENTDIRECTORYINEXEPATH" not in env:
        folders.insert(0, os.curdir)
    extensions = (env.get("PATHEXT") or ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC").split(os.pathsep)
    suffixes = (ext.rstrip(".") for ext in extensions)
    names = ["lld-link", *("lld-link" + suffix for suffix in suffixes if suffix)]
    seen: set[str] = set()
    for folder in folders:
        key = os.path.normcase(folder)
        if key in seen:
            continue
        seen.add(key)
        for name in names:
            candidate = os.path.join(folder, name)
            if os.path.isfile(candidate) and os.access(candidate, os.X_OK):
                return candidate
    return None


def find_windows_lld_link(
    env: Mapping[str, str],
    *,
    which: Callable[[str], str | None] | None = None,
    default_path: Path = WINDOWS_LLVM_LLD_LINK_DEFAULT,
) -> str | None:
    on_path = _lld_link_on_path(env) if which is None else which("lld-link")
    if on_path:
        return on_path
    for candidate in windows_lld_link_fallbacks(env, default_path=default_path):
        if candidate.is_file():
            return str(candidate)
    return None
