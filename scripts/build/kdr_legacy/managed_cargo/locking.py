"""Probe Cargo locks and own lane-coordination and reservation file locks."""

from __future__ import annotations

from contextlib import ExitStack, contextmanager
import errno
import json
import math
import msvcrt
import os
from pathlib import Path
import re
import stat
import time
from typing import BinaryIO
from typing import Iterator
from typing import Sequence
from typing import TextIO

from scripts.common.process_owner import check_operation

from .paths import _observation_is_indirect, is_cargo_artifact_dir, is_indirect_directory


_CARGO_LAYOUT_LOCK_NAMES = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")


def cargo_lock_is_busy(
    target_dir: Path, *, profile: str | None = None, for_admission: bool = False,
) -> bool:
    if _binary_file_lock_is_busy(target_dir / ".rust-test-runner.lock"):
        return True
    if any(_cargo_lock_file_is_busy(target_dir / name) for name in _CARGO_LAYOUT_LOCK_NAMES):
        return True
    return _cargo_profile_locks_are_busy(target_dir, profile=profile, for_admission=for_admission)


def _is_v8_gn_source_link(path: Path) -> bool:
    """Recognize the cross-volume V8 build artifact without following its link."""
    if path.name != "gn_root" or not path.is_symlink():
        return False
    target = path.readlink()
    parts = target.parts
    if not (target.is_absolute() and len(parts) >= 5
            and parts[-4:-2] == ("registry", "src")
            and re.fullmatch(r"[\w.-]+-[a-f0-9]{16}", parts[-2])
            and re.fullmatch(r"v8-\d+\.\d+\.\d+(?:[-+][\w.-]+)?", parts[-1])):
        return False
    # This is a member of a built Cargo profile, not the profile itself.
    siblings = (path.with_name(name) for name in ("gn_out", ".fingerprint", "deps"))
    return all(not is_indirect_directory(sibling) and sibling.is_dir() for sibling in siblings)


def _cargo_profile_locks_are_busy(
    target_dir: Path, *, profile: str | None = None, for_admission: bool = False,
) -> bool:
    # Cargo locks each profile directory, optionally below a target triple.
    # Inspect only those two levels; never follow junctions into other trees.
    # Admission can ignore unrelated Cargo profiles; lane reservation/pruning
    # must keep the default whole-target probe. Legacy runner leases remain
    # exclusive for their whole invocation, including all child processes.
    try:
        for child in target_dir.iterdir():
            if not child.is_dir():
                continue
            if is_indirect_directory(child):
                return True
            if (profile is None or child.name == profile) and any(
                _cargo_lock_file_is_busy(child / name) for name in _CARGO_LAYOUT_LOCK_NAMES
            ):
                return True
            profiles = child.iterdir() if profile is None else (child / profile,)
            for candidate in profiles:
                if candidate.is_dir():
                    if is_indirect_directory(candidate):
                        if for_admission and _is_v8_gn_source_link(candidate):
                            continue
                        return True
                    if any(_cargo_lock_file_is_busy(candidate / name) for name in _CARGO_LAYOUT_LOCK_NAMES):
                        return True
    except OSError:
        # A disappearing child does not prove the remaining profiles are idle.
        return True
    return False


def _cargo_lock_file_is_busy(lock_path: Path) -> bool:
    try:
        info = lock_path.lstat()
        if _observation_is_indirect(info) or not stat.S_ISREG(info.st_mode):
            return True
    except FileNotFoundError:
        return False
    except OSError:
        # Cleanup is destructive. If an existing lock cannot be inspected,
        # conservatively treat its target as busy instead of pruning it.
        return True
    handle: TextIO | None = None
    try:
        handle = lock_path.open("r+")
        try:
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
            return False
        except OSError:
            return True
    except OSError:
        return True
    finally:
        if handle is not None:
            handle.close()


def cargo_profile_dirs(
    target_dir: Path, *, include_unlocked_artifacts: bool = False,
) -> Iterator[Path]:
    """Find direct Cargo profiles, optionally below a target triple."""
    def direct_profile(path: Path) -> bool:
        return any(_direct_cargo_lock(path / name) for name in _CARGO_LAYOUT_LOCK_NAMES) or (
            include_unlocked_artifacts and is_cargo_artifact_dir(path, direct_only=True)
        )

    for child in target_dir.iterdir():
        if (child.name.casefold() == "test-runner-logs" or not child.is_dir()
                or is_indirect_directory(child)):
            continue
        if direct_profile(child):
            yield child
            # Its child directories are outputs, not target-triple profiles.
            continue
        for profile in child.iterdir():
            if profile.is_dir() and not is_indirect_directory(profile) and direct_profile(profile):
                yield profile


def _direct_cargo_lock(path: Path) -> bool:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    return stat.S_ISREG(info.st_mode) and not _observation_is_indirect(info)


def has_cargo_layout_lock(directory: Path) -> bool:
    """True if a Cargo lock slot exists, or its absence cannot be established."""
    for name in _CARGO_LAYOUT_LOCK_NAMES:
        try:
            (directory / name).lstat()
        except (FileNotFoundError, NotADirectoryError):
            continue
        except OSError:
            return True
        return True
    return False


@contextmanager
def hold_cargo_layout_locks(directory: Path) -> Iterator[bool]:
    """Try to own the stable Cargo lock slots; never rename or unlink a slot.

    Older and newer Cargo may use different lock names in the same layout.
    Reserve absent slots too before moving anything, so a newly arriving
    writer or a waiter with an already-open descriptor uses the same inode.
    The caller must validate the directory and hold the managed coordination
    lock; a nonparticipating Cargo invocation is serialized by these handles.
    """
    with ExitStack() as stack:
        paths_and_handles = []
        try:
            for name in _CARGO_LAYOUT_LOCK_NAMES:
                path = directory / name
                try:
                    info = path.lstat()
                except FileNotFoundError:
                    pass
                else:
                    if not stat.S_ISREG(info.st_mode) or _observation_is_indirect(info):
                        raise OSError(f"not a direct Cargo lock file: {path}")
                handle = stack.enter_context(path.open("a+b"))
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                paths_and_handles.append((path, handle))
            for path, handle in paths_and_handles:
                info = path.lstat()
                if (not stat.S_ISREG(info.st_mode) or _observation_is_indirect(info)
                        or not os.path.samestat(info, os.fstat(handle.fileno()))):
                    raise OSError(f"Cargo lock changed during acquisition: {path}")
        except OSError:
            yield False
        else:
            yield True


def locked_lane_names(lane_dirs: Sequence[Path]) -> set[str]:
    return {
        path.name
        for path in lane_dirs
        if cargo_lock_is_busy(path) or lane_active_lock_is_held(path)
    }


def lane_active_lock_is_held(lane_dir: Path) -> bool:
    try:
        if (lane_dir / ".lane-cleanup-unconfirmed").exists():
            return True
    except OSError:
        # Python 3.11 raises for an unreadable marker; unknown means busy.
        return True
    lock_path = lane_dir / ".lane-active.lock"
    try:
        if not stat.S_ISREG(lock_path.stat().st_mode):
            return False
    except FileNotFoundError:
        return False
    except OSError:
        return True
    handle: TextIO | None = None
    try:
        try:
            handle = lock_path.open("a", encoding="utf-8")
        except PermissionError:
            # cargo-lane.ps1 holds the lock open with FileShare::None, so a
            # sharing violation at open means the lane is ACTIVE. Treating it
            # as "not held" here would mark a live lane prunable.
            return True
        handle.seek(0)
        try:
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError:
            return True
        _release_binary_file_lock(handle)
        return False
    except OSError:
        return True
    finally:
        if handle is not None:
            handle.close()


def _is_file_lock_contention(exc: OSError) -> bool:
    return getattr(exc, "winerror", None) in {32, 33, 36} or exc.errno in {
        errno.EACCES,
        errno.EAGAIN,
    }


def _lock_open_denial(lock_path: Path) -> OSError | None:
    """The open failure when it is an access denial rather than a holder.

    Windows open() reports a sharing holder and a read-only or ACL-denied file
    alike (EACCES, no winerror); CreateFile with the CRT's read/write access and
    sharing tells them apart (32/33/36 = held).
    """
    import _winapi

    try:
        _winapi.CloseHandle(_winapi.CreateFile(str(lock_path), 0xC0000000, 3, 0, 4, 0x80, 0))
    except OSError as probe:
        return None if getattr(probe, "winerror", None) in {32, 33, 36} else probe
    return None  # The holder released it meanwhile.


class LaneCoordinationTimeout(TimeoutError):
    """One acquisition grace expired; names the recorded holder when known."""

    def __init__(
        self, lock_path: Path, waited_seconds: float, open_error: OSError | None = None,
    ) -> None:
        self.lock_path = lock_path
        self.waited_seconds = waited_seconds
        self.access_denied: OSError | None = None
        try:
            if open_error is not None:
                self.access_denied = _lock_open_denial(lock_path)
            self.holder = (
                f"access denied opening the lock file, not held by another process ({self.access_denied})"
                if self.access_denied is not None else describe_lane_coordination_holder(lock_path)
            )
        except Exception as exc:  # Attribution must never change the timeout's type.
            self.holder = f"holder unknown ({type(exc).__name__}: {exc})"
        super().__init__(
            f"timed out waiting for lane coordination lock {lock_path} after "
            f"{waited_seconds:.1f}s; {self.holder}"
        )


def _process_is_running(pid: int) -> bool | None:
    import ctypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenProcess.restype = ctypes.c_void_p
    handle = kernel32.OpenProcess(0x1000, False, pid)  # QUERY_LIMITED_INFORMATION
    if not handle:
        return False if ctypes.get_last_error() == 87 else None  # invalid parameter
    try:
        code = ctypes.c_ulong()
        if not kernel32.GetExitCodeProcess(ctypes.c_void_p(handle), ctypes.byref(code)):
            return None
        return code.value == 259  # STILL_ACTIVE
    finally:
        kernel32.CloseHandle(ctypes.c_void_p(handle))


def describe_lane_coordination_holder(lock_path: Path) -> str:
    """Read the holder record that follows the locked first byte (best effort)."""
    try:
        with lock_path.open("rb") as handle:
            handle.seek(1)
            raw = handle.read(1024)
    except OSError as exc:
        if _is_file_lock_contention(exc):
            return "holder opened the lock file exclusively (KD4 PowerShell lane owner or another process)"
        return f"holder unknown ({exc})"
    try:
        record = json.loads(raw.decode("utf-8"))
        pid, purpose = int(record["pid"]), str(record["purpose"])
        acquired_at = float(record["acquiredAt"])
        if not 0 < pid < 2**32 or not math.isfinite(acquired_at):
            raise ValueError(pid)
        age = max(0.0, time.time() - acquired_at)
    except (KeyError, TypeError, ValueError, OverflowError, UnicodeError):
        return "holder not recorded (an older runner or another process holds it)"
    running = _process_is_running(pid)
    state = "" if running else (" (recorded pid not running; record is stale)" if running is False
                                else " (pid state unknown)")
    return f"last recorded holder pid {pid} ({purpose}) acquired {age:.1f}s ago{state}"


def _write_lane_coordination_holder(handle: BinaryIO, purpose: str | None) -> None:
    # Byte 0 is the lock; the holder record is additive and ignored by older
    # runners. Truncating to 1 keeps the locked byte; the append-mode
    # descriptor writes at 1. Unbuffered descriptor calls leave nothing pending
    # for the release seek/unlock, so a failure here never fails the lock path.
    try:
        os.ftruncate(handle.fileno(), 1)
        if purpose is not None:
            os.write(handle.fileno(), json.dumps({
                "pid": os.getpid(), "purpose": purpose, "acquiredAt": time.time(),
            }).encode("utf-8"))
    except OSError:
        pass  # Attribution only; never fail or extend the locked work for it.


@contextmanager
def cargo_lane_coordination_lock(
    lane_root: Path,
    *,
    timeout_seconds: float = 30.0,
    purpose: str = "lane coordination",
) -> Iterator[None]:
    """Serialize lane creation with the final prune check and rename."""

    lock_path = lane_root / ".lane-coordination.lock"
    started = time.monotonic()
    deadline = started + timeout_seconds
    handle = None
    retry_delay = 0.002
    while handle is None:
        check_operation()
        try:
            handle = lock_path.open("a+b")
        except OSError as exc:
            if not _is_file_lock_contention(exc):
                raise
            if time.monotonic() >= deadline:
                raise LaneCoordinationTimeout(lock_path, time.monotonic() - started, exc)
            time.sleep(min(retry_delay, max(0.0, deadline - time.monotonic())))
            retry_delay = min(0.02, retry_delay * 2)
    acquired = False
    try:
        handle.seek(0, os.SEEK_END)
        if handle.tell() == 0:
            handle.write(b"\0")
            handle.flush()
        handle.seek(0)
        while True:
            check_operation()
            try:
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                acquired = True
                break
            except OSError as exc:
                if not _is_file_lock_contention(exc):
                    raise
                if time.monotonic() >= deadline:
                    raise LaneCoordinationTimeout(lock_path, time.monotonic() - started)
                time.sleep(min(retry_delay, max(0.0, deadline - time.monotonic())))
                retry_delay = min(0.02, retry_delay * 2)
        _write_lane_coordination_holder(handle, purpose)
        yield
    finally:
        try:
            if acquired:
                _write_lane_coordination_holder(handle, None)
                _release_binary_file_lock(handle)
        finally:
            handle.close()


def _release_binary_file_lock(handle: BinaryIO) -> None:
    handle.seek(0)
    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)


def _try_acquire_binary_file_lock(path: Path) -> BinaryIO | None:
    try:
        handle = path.open("a+b")
    except OSError as exc:
        if _is_file_lock_contention(exc):
            denial = _lock_open_denial(path)
            if denial is not None:
                raise denial from exc
            return None
        raise
    acquired = False
    try:
        handle.seek(0, os.SEEK_END)
        if handle.tell() == 0:
            handle.write(b"\0")
            handle.flush()
        handle.seek(0)
        try:
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
        except OSError as exc:
            if _is_file_lock_contention(exc):
                return None
            raise
        acquired = True
        return handle
    finally:
        if not acquired:
            handle.close()


def _binary_file_lock_is_busy(path: Path) -> bool:
    """An existing, uninspectable lease is busy; a missing lease is not."""
    try:
        if not stat.S_ISREG(path.stat().st_mode):
            return True
    except FileNotFoundError:
        return False
    except OSError:
        return True
    try:
        handle = _try_acquire_binary_file_lock(path)
        if handle is None:
            return True
        try:
            _release_binary_file_lock(handle)
        finally:
            handle.close()
        return False
    except OSError:
        return True
