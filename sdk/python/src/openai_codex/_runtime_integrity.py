"""Compare the native runtime to a digest inventory supplied by the SDK build."""

from __future__ import annotations

import hashlib
import json
import re
import stat
import sysconfig
from pathlib import Path

PIN_FILENAME = "_runtime-digests.json"
PLATFORMS = {
    "win_amd64": "x86_64-pc-windows-msvc",
    "win_arm64": "aarch64-pc-windows-msvc",
}
NATIVE_FILES = ("codex-package.json", "LICENSE", "NOTICE")
NATIVE_DIRS = ("bin", "codex-path", "codex-resources")


def platform_tag() -> str:
    return sysconfig.get_platform().replace("-", "_").lower()


def _plain_path(path: Path) -> int:
    info = path.lstat()
    if stat.S_ISLNK(info.st_mode) or (
        getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    ):
        raise ValueError(f"Runtime path is a link or reparse point: {path}")
    return info.st_mode


def runtime_inventory(root: Path) -> dict[str, str]:
    """Hash every native file, including helpers and resources, without following links."""
    files = {}

    def collect(path: Path, mode: int) -> None:
        if stat.S_ISDIR(mode):
            for child in path.iterdir():
                collect(child, _plain_path(child))
        elif stat.S_ISREG(mode):
            digest = hashlib.sha256()
            with path.open("rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
            files[path.relative_to(root).as_posix()] = digest.hexdigest()
        else:
            raise ValueError(f"Unexpected runtime file kind: {path}")

    if not stat.S_ISDIR(_plain_path(root)):
        raise ValueError(f"Missing runtime root directory: {root}")
    for name in (*NATIVE_FILES, *NATIVE_DIRS):
        path = root / name
        try:
            mode = _plain_path(path)
        except FileNotFoundError:
            continue
        collect(path, mode)
    if "bin/codex.exe" not in files or "codex-package.json" not in files:
        raise ValueError(f"Incomplete native runtime at {root}")
    return files


def read_pin(path: Path, platform: str, *, version: str | None = None) -> dict[str, str] | None:
    try:
        encoded = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    data = json.loads(encoded)
    if (
        not isinstance(data, dict)
        or type(data.get("format")) is not int
        or data["format"] != 1
        or not isinstance(data.get("runtimeVersion"), str)
        or not data["runtimeVersion"]
        or (version is not None and data["runtimeVersion"] != version)
        or not isinstance(data.get("platforms"), dict)
    ):
        raise ValueError(f"Invalid runtime digest pin: {path}")
    files = data["platforms"].get(platform)
    if not isinstance(files, dict) or not files:
        raise ValueError(f"SDK does not pin a runtime for {platform}: {path}")
    if not all(
        isinstance(digest, str) and re.fullmatch(r"[0-9a-f]{64}", digest)
        for digest in files.values()
    ):
        raise ValueError(f"Invalid runtime digest pin for {platform}: {path}")
    return files


def verify_runtime(root: Path, expected: dict[str, str]) -> None:
    actual = runtime_inventory(root)
    if actual == expected:
        return
    changed = sorted(name for name in actual.keys() | expected.keys()
                     if actual.get(name) != expected.get(name))
    raise ValueError(f"Runtime at {root} does not match the pinned KD4 release: {changed[0]}")
