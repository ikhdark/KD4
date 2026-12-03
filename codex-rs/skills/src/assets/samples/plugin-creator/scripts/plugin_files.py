"""Filesystem and naming rules shared by the plugin workflow."""

from __future__ import annotations

import json
import os
import re
import stat
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path


MAX_PLUGIN_NAME_LENGTH = 64
PLUGIN_NAME_RE = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
WINDOWS_DEVICE_RE = re.compile(r"(?:con|prn|aux|nul|com[1-9]|lpt[1-9])")


def validate_plugin_name(name: str) -> None:
    if len(name) > MAX_PLUGIN_NAME_LENGTH or PLUGIN_NAME_RE.fullmatch(name) is None:
        raise ValueError("Plugin name must be lowercase hyphen-case and at most 64 characters.")
    if WINDOWS_DEVICE_RE.fullmatch(name):
        raise ValueError(f"Plugin name '{name}' is a reserved Windows device name.")


def reject_json_constant(value: str) -> None:
    raise json.JSONDecodeError(f"invalid JSON constant {value}", value, 0)


@contextmanager
def lock_destination(path: Path):
    """Serialize a read/modify/replace sequence across cooperating processes."""
    path = path.resolve()
    path.parent.mkdir(parents=True, exist_ok=True)
    # Keep the lock pathname stable; unlinking it lets waiters lock different files.
    with path.with_name(f".{path.name}.lock").open("a+b") as lock:
        if os.name == "nt":
            import msvcrt

            lock.seek(0)
            msvcrt.locking(lock.fileno(), msvcrt.LK_LOCK, 1)
            try:
                yield
            finally:
                lock.seek(0)
                msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl

            deadline = time.monotonic() + 10
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.05)
            try:
                yield
            finally:
                fcntl.flock(lock, fcntl.LOCK_UN)


def write_json_atomically(path: Path, data: dict, *, replace: bool) -> None:
    # Serialize and validate before opening any writable file.
    content = json.dumps(data, indent=2, allow_nan=False) + "\n"
    if replace:
        path = path.resolve()
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        mode = stat.S_IMODE(path.stat().st_mode) if replace else None
    except FileNotFoundError:
        mode = None
    fd, temporary_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.")
    temporary = Path(temporary_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(content)
            handle.flush()
            os.fsync(handle.fileno())
        if mode is not None:
            temporary.chmod(mode)
        if replace:
            os.replace(temporary, path)
        elif os.name == "nt":
            # Windows rename refuses an occupied destination, even on volumes
            # that do not support hard links.
            os.rename(temporary, path)
        else:
            # POSIX rename overwrites; link complete bytes without clobbering.
            os.link(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)
