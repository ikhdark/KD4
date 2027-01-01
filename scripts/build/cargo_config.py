"""Cargo's active configuration paths and byte-bound TOML layers on Windows."""

from __future__ import annotations

import ctypes
from ctypes import wintypes as w
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import sys
import tomllib


def _windows_user_profile() -> Path:
    # Cargo uses the current Windows process token when USERPROFILE is missing.
    # Path.home() instead consults the Python process's environment, including
    # HOMEDRIVE/HOMEPATH, and would not faithfully model a supplied child env.
    get_profile = ctypes.WinDLL("userenv", use_last_error=True, winmode=0x800).GetUserProfileDirectoryW
    get_profile.argtypes = (w.HANDLE, w.LPWSTR, ctypes.POINTER(w.DWORD))
    get_profile.restype = w.BOOL
    profile = ctypes.create_unicode_buffer(32768)
    size = w.DWORD(len(profile))
    if not get_profile(w.HANDLE(-4), profile, ctypes.byref(size)):  # GetCurrentProcessToken()
        raise ctypes.WinError(ctypes.get_last_error())
    return Path(profile.value)


def cargo_home_path(env, cwd: Path) -> Path:
    """Cargo home for the actual launch environment and effective Cargo cwd."""
    env = {key.upper(): value for key, value in env.items()}
    configured = env.get("CARGO_HOME")
    if configured:
        return cwd / Path(configured)
    profile = env.get("USERPROFILE")
    home = Path(profile) if profile else _windows_user_profile()
    return cwd / home / ".cargo"


def cargo_config_paths(env, cwd):
    """Cargo lookup order, from the working directory out to CARGO_HOME."""
    directories = [folder / ".cargo" for folder in (cwd, *cwd.parents)]
    directories.append(cargo_home_path(env, cwd))
    for folder in dict.fromkeys(Path(os.path.abspath(path)) for path in directories):
        legacy = folder / "config"
        # Cargo prefers the extensionless file when both names exist.
        yield legacy if legacy.is_file() else folder / "config.toml"


@dataclass(frozen=True)
class CargoConfigLayer:
    path: Path
    document: dict
    raw: bytes | None

    @property
    def sha256(self) -> str | None:
        return hashlib.sha256(self.raw).hexdigest() if self.raw is not None else None


def cargo_config_layers(
    path: Path, *, optional=False, strict=False, before_read=None, ancestors=frozenset(),
):
    """Yield a file then its includes in descending precedence, retaining missing optional inputs."""
    if before_read is not None:
        before_read()
    identity = path.resolve()
    if identity in ancestors:
        raise ValueError(f"Cargo configuration include cycle at {path}")
    try:
        raw = path.read_bytes()
    except (FileNotFoundError, NotADirectoryError):
        if not optional:
            raise
        yield CargoConfigLayer(path, {}, None)
        return
    document = tomllib.loads(raw.decode("utf-8-sig"))
    yield CargoConfigLayer(path, document, raw)
    includes = document.get("include", [])
    # Older unstable config-include also accepted a single path. Reuse proof
    # requires stable syntax, but admission and publication cover older inputs.
    if not strict and isinstance(includes, str):
        includes = [includes]
    if not isinstance(includes, list):
        raise ValueError(f"Cargo configuration includes must be an array: {path}")
    for entry in reversed(includes):
        child, allow_missing = entry, False
        if isinstance(entry, dict) and (not strict or not set(entry) - {"path", "optional"}):
            child, allow_missing = entry.get("path"), entry.get("optional", False)
        if (
            not isinstance(child, str) or not child
            or (strict and not child.endswith(".toml"))
            or not isinstance(allow_missing, bool)
        ):
            raise ValueError(f"Invalid Cargo configuration include in {path}")
        # Resolve cycles by identity, but relative includes by the original spelling.
        yield from cargo_config_layers(
            Path(os.path.abspath(path.parent / child)), optional=allow_missing, strict=strict,
            before_read=before_read, ancestors=ancestors | {identity},
        )


def publisher_layers(cwd: Path, overrides: list[str]):
    """Expose only selection facts and fingerprints, never general Cargo settings."""
    roots = [(path, True) for path in cargo_config_paths(os.environ, cwd)]
    roots.extend((cwd / path, False) for path in overrides)
    for path, optional in roots:
        for layer in cargo_config_layers(path, optional=optional):
            build = layer.document.get("build", {})
            if not isinstance(build, dict):
                raise ValueError(f"Invalid Cargo build table in {layer.path}")
            targets = build.get("target")
            if isinstance(targets, str):
                targets = [targets]
            elif targets is not None and not (
                isinstance(targets, list) and all(isinstance(item, str) for item in targets)
            ):
                targets = []  # Invalid, not absent. The publisher decides if overridden.
            yield {
                "path": str(layer.path), "sha256": layer.sha256,
                "hasRustc": "rustc" in build, "targets": targets,
            }


if __name__ == "__main__":
    try:
        print(json.dumps({"layers": list(publisher_layers(Path.cwd(), sys.argv[1:]))}))
    except (OSError, ValueError, RuntimeError) as error:
        sys.exit(f"Cannot establish the Cargo configuration graph: {error}")
