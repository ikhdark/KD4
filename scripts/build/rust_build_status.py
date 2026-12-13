#!/usr/bin/env python3

from __future__ import annotations

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import argparse
import codecs
import ctypes
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from contextlib import ExitStack
from dataclasses import dataclass
from dataclasses import field
import errno
import functools
import hashlib
import json
import math
import ntpath
import os
import platform
from pathlib import Path
from pathlib import PureWindowsPath
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import uuid
from typing import BinaryIO
from typing import Callable
from typing import Iterator
from typing import Mapping
from typing import Sequence
from typing import TextIO

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.common.process_owner import run_owned, CleanupFailed, check_operation  # noqa: E402
from scripts.build.cargo_resources import (  # noqa: E402
    BuildLease,
    CARGO_COMPILING_COMMANDS,
    CARGO_NEXTEST_COMMANDS,
    NEXTEST_GLOBAL_OPTIONS_WITH_VALUES,
    _cargo_global_option,
    _cargo_program_index,
    _cargo_watch_arg_edits,
    _cargo_watch_execs,
    _cargo_watch_words,
    _direct_cargo_subcommand_index as _cargo_subcommand_index,
    _inherited_lease,
    cargo_build_option,
    cargo_home_path,
    cargo_short_release,
    host_logical_processor_count,
    run_build,
)
from scripts.build.cargo_check_inputs import CheckInputTracker  # noqa: E402
from scripts.common.atomic_json import write_bytes_atomic, write_json_atomic  # noqa: E402
from scripts.common.file_digest import sha256_file as _file_sha256  # noqa: E402
from scripts.common.generated_output_lock import repository_lock  # noqa: E402

from scripts.common.tool_versions import cargo_lane_patterns  # noqa: E402
from scripts.build.rust_tool_env import cargo_package_specs, local_rust_env  # noqa: E402

from scripts.build.rust_build_status_support import (  # noqa: E402
    BYTES_PER_GIB as BYTES_PER_GIB,
    BYTES_PER_KIB as BYTES_PER_KIB,
    BYTES_PER_MIB as BYTES_PER_MIB,
    DEFAULT_LANE_SIZE_WORKERS,
    DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    DEFAULT_PRUNE_MAX_AGE_DAYS,
    DEFAULT_TARGET_WARN_BYTES,
    MAX_LANE_SIZE_WORKERS as MAX_LANE_SIZE_WORKERS,
    add_prune_arguments,
    bounded_size_workers,
    bytes_from_gib,
    directory_size_bytes,
    directory_sizes_bytes,
    format_bytes,
    lane_report,
    lane_report_lines,
    max_lane_bytes_from_args,
    max_total_lane_bytes_from_args,
    max_total_target_bytes_from_args,
    non_negative_int,
    positive_float,
    positive_int,
    target_disk_report,
    target_disk_report_lines,
    target_non_lane_size_bytes,
    target_optimize_report,
    warn_bytes_from_gib,
)

__all__ = [
    "add_prune_arguments",
    "bounded_size_workers",
    "bytes_from_gib",
    "directory_size_bytes",
    "directory_sizes_bytes",
    "format_bytes",
    "lane_report",
    "lane_report_lines",
    "max_lane_bytes_from_args",
    "max_total_lane_bytes_from_args",
    "max_total_target_bytes_from_args",
    "non_negative_int",
    "positive_float",
    "positive_int",
    "target_disk_report",
    "target_disk_report_lines",
    "target_non_lane_size_bytes",
    "target_optimize_report",
    "warn_bytes_from_gib",
]


_CARGO_LANE_PATTERNS = cargo_lane_patterns()
LANE_RE = re.compile(str(_CARGO_LANE_PATTERNS["lane_path_pattern"]), re.IGNORECASE)
SCRIPT_LANE_RE = re.compile(str(_CARGO_LANE_PATTERNS["script_lane_pattern"]))
JUST_LANE_RE = re.compile(str(_CARGO_LANE_PATTERNS["just_lane_pattern"]))
JUST_FIXED_LANE_RE = re.compile(str(_CARGO_LANE_PATTERNS["just_fixed_lane_pattern"]))
JUST_FIXED_LANE_NAMES = dict(_CARGO_LANE_PATTERNS["just_fixed_lane_names"])
RUST_PROCESS_NAMES = (
    "cargo",
    "cargo-clippy",
    "cargo-nextest",
    "clippy-driver",
    "rustc",
    "rustup",
)
RUST_WRAPPER_PROCESS_NAMES = (
    "just",
    "powershell",
    "pwsh",
)
RUST_PROCESS_CANDIDATE_NAMES = frozenset({
    *RUST_PROCESS_NAMES,
    *RUST_WRAPPER_PROCESS_NAMES,
    "python", "python3", "pythonw", "sh", "bash", "zsh", "cmd",
})
TIMESTAMPED_LANE_RE = re.compile(r"^(?P<base>.+)-\d{14}$")
# Reservations create siblings `<base>-2` through `<base>-65` only. A wider
# match would group names like `cargo-12345678` (an all-digit auto-lane
# digest) as siblings and let the warm budget prune them before they expire.
LANE_SUFFIX_RE = re.compile(r"^(?P<base>.+)-(?P<suffix>[2-9]|[1-5][0-9]|6[0-5])$")
# Pruning renames a lane to `<name>.trash-<17 digits>` before deleting it.
LANE_TRASH_RE = re.compile(r"\.trash-\d{17}$", re.IGNORECASE)
WINDOWS_RUST_PROCESS_FILTER = " OR ".join(
    f"Name = '{name}.exe'"
    for name in sorted(RUST_PROCESS_CANDIDATE_NAMES)
)
WINDOWS_PROCESS_SCAN_TIMEOUT_SECONDS = 10
LANE_LAST_USED_STAMP = ".lane-last-used"
CARGO_LANES_ROOT_MARKER = ".codex-cargo-lanes-root"
CARGO_LANES_ROOT_MARKER_CONTENT = "codex-kd cargo lanes root v1"
PROTECTED_TARGET_DIR_NAMES = frozenset(
    {
        "debug",
        "dev-small",
        "doc",
        "lanes",
        "nextest",
        "package",
        "release",
    }
)
PROTECTED_TARGET_DIR_PREFIXES = ("ci-test", "publish-")
RUST_PROCESS_TOKEN_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])(?:cargo|cargo-clippy|cargo-nextest|clippy-driver|rustc|rustup)(?:\.exe)?(?![A-Za-z0-9_.-])",
    re.IGNORECASE,
)
RUST_MIN_STACK_BYTES = "8388608"
LANE_COORDINATION_GRACE_SECONDS = 1.0
LANE_COORDINATION_RETRY_FLOOR_SECONDS = 0.05
# A reservation stops retrying once opening the lock file has been refused for
# a non-sharing reason (read-only, ACL) this long; no holder will release that.
LANE_COORDINATION_DENIED_LIMIT_SECONDS = 30.0
# Lanes of one family (`core-tests`, `core-tests-2`, ...) that may build at
# once when cold overflow is allowed. Each lane holds a whole Cargo target, so
# the bound limits memory and disk; maintenance keeps as many lanes warm.
DEFAULT_MAX_ACTIVE_LANES_PER_BASE = 8
# In-place builds of one checkout share its source, not a Cargo target, so
# requests for a busy lane family queue behind each other. A request queued
# this long starts a sibling lane, up to this many building at once. A sibling
# compiles cold once and then stays warm for later requests.
IN_PLACE_SIBLING_WAIT_SECONDS = 60.0
IN_PLACE_MAX_ACTIVE_LANES_PER_BASE = 3


def max_active_lanes_per_base(
    env: Mapping[str, str] = os.environ, *, default: int = DEFAULT_MAX_ACTIVE_LANES_PER_BASE
) -> int:
    """`CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE`, at least one lane."""
    try:
        value = int(env.get("CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE", "").strip())
    except ValueError:
        return default
    return max(1, value)







class CargoLanesRootValidationError(ValueError):
    pass


class RustProcessScanError(RuntimeError):
    """Process discovery failed: Rust activity is unknown, not absent."""


def default_cargo_lanes_root(repo_root: Path = REPO_ROOT) -> Path:
    return (repo_root / "codex-rs" / "target" / "lanes").absolute()


def cargo_lanes_root(
    repo_root: Path = REPO_ROOT,
    env: Mapping[str, str] = os.environ,
) -> Path:
    raw = env.get("CODEX_CARGO_LANES_ROOT", "").strip()
    if not raw:
        return default_cargo_lanes_root(repo_root)
    path = Path(raw).expanduser()
    if not path.is_absolute():
        path = repo_root / path
    return path.absolute()


def _short_cargo_lanes_root(repo_root: Path) -> Path:
    checkout = hashlib.sha256(source_root_identity(repo_root).encode("utf-8")).hexdigest()[:12]
    return Path.home() / ".kd4-lanes" / checkout


def cargo_lanes_roots(repo_root: Path = REPO_ROOT, *, validate: bool = False) -> tuple[Path, ...]:
    """Include the owned automatic fallback; explicit roots still select one pool."""
    primary = validate_cargo_lanes_root(repo_root) if validate else cargo_lanes_root(repo_root)
    if os.name != "nt" or os.environ.get("CODEX_CARGO_LANES_ROOT", "").strip():
        return (primary,)
    try:
        fallback = _checked_cargo_lanes_path(_short_cargo_lanes_root(repo_root))
        _validate_lane_marker(fallback / CARGO_LANES_ROOT_MARKER)
    except (OSError, CargoLanesRootValidationError):
        return (primary,)
    return (primary, fallback) if fallback != primary else (primary,)


def _checked_cargo_lanes_path(path: Path) -> Path:
    # Inspect the original spelling, including ancestors, before resolving it.
    # Otherwise a default-path junction can authorize cleanup of its destination.
    path = path.expanduser().absolute()
    for component in (path, *path.parents):
        observation = _lane_path_observation(component)
        if observation is not None and _observation_is_indirect(observation):
            raise CargoLanesRootValidationError(
                f"refusing indirect Cargo lanes root {path}: {component}"
            )
    return path.resolve()


def validate_cargo_lanes_root(
    repo_root: Path = REPO_ROOT,
    env: Mapping[str, str] = os.environ,
) -> Path:
    lane_root = _checked_cargo_lanes_path(cargo_lanes_root(repo_root, env))
    if lane_root == default_cargo_lanes_root(repo_root):
        return lane_root

    marker = lane_root / CARGO_LANES_ROOT_MARKER
    try:
        marker_is_valid = (
            lane_root.is_dir()
            and not marker.is_symlink()
            and stat.S_ISREG(marker.stat().st_mode)
            and marker.read_text(encoding="utf-8").strip()
            == CARGO_LANES_ROOT_MARKER_CONTENT
        )
    except (OSError, UnicodeError):
        marker_is_valid = False
    if not marker_is_valid:
        raise CargoLanesRootValidationError(
            f"refusing to prune unrecognized Cargo lanes root {lane_root}; "
            f"custom roots require the {CARGO_LANES_ROOT_MARKER} marker"
        )
    return lane_root


@dataclass(frozen=True)
class RustProcessClassification:
    is_rust: bool
    lane_name: str | None
    target_dir: str | None = None
    checkout_root: str | None = None
    rustc_output: str | None = None


@dataclass(frozen=True)
class RustProcess:
    pid: int
    name: str
    command_line: str
    cwd: str | None = None
    classification: RustProcessClassification = field(
        init=False,
        compare=False,
        repr=False,
    )

    def __post_init__(self) -> None:
        object.__setattr__(self, "classification", _classify_rust_process(self))


def rust_process_key(process: RustProcess) -> tuple[int, str, str]:
    return process.pid, process.name, process.command_line


@dataclass
class BuildStatusSnapshot:
    repo_root: Path
    processes: list[RustProcess]
    lane_dirs: list[Path]
    lane_names_by_process: dict[tuple[int, str, str], str]
    active_lanes: set[str]
    stale_lanes: list[Path]
    _lane_mtime: Callable[[Path], float] = field(repr=False)
    # Set when process evidence is missing; lanes then cannot be proven idle.
    process_scan_error: str | None = None
    # Kept in active_lanes for safety, but reported as quarantined, not active.
    quarantined_lanes: set[str] = field(default_factory=set)
    _lane_mtimes: dict[Path, float] = field(default_factory=dict, repr=False)
    _lane_generations: dict[Path, tuple[int, ...] | None] = field(
        default_factory=dict, repr=False
    )
    _lane_sizes: dict[Path, tuple[int, int]] = field(default_factory=dict, repr=False)
    _non_lane_sizes: dict[Path, tuple[int, int]] = field(
        default_factory=dict, repr=False
    )
    _target_size: tuple[int, int] | None = field(default=None, repr=False)
    active_lane_paths: set[str] | None = field(default=None, repr=False)

    @classmethod
    def collect(
        cls,
        *,
        repo_root: Path = REPO_ROOT,
        processes: Sequence[RustProcess] | None = None,
        lane_mtime: Callable[[Path], float] | None = None,
    ) -> "BuildStatusSnapshot":
        process_scan_error = None
        if processes is None:
            try:
                processes = active_rust_processes()
            except RustProcessScanError as exc:
                processes, process_scan_error = [], str(exc)
        process_list = list(processes)
        # A hidden command line (e.g. an elevated cargo) could name any lane.
        hidden = [
            process.pid
            for process in process_list
            if process.classification.is_rust and not process.command_line.strip()
        ]
        if hidden and process_scan_error is None:
            process_scan_error = (
                "command line unreadable for Rust process id(s) "
                + ", ".join(str(pid) for pid in sorted(hidden))
            )
        lane_dirs = [path for root in cargo_lanes_roots(repo_root) for path in existing_lane_dirs(root)]
        lanes_by_target: dict[str, Path] | None = None
        observed_active_paths: set[str] = set()
        output_lanes: tuple[tuple[str, Path], ...] | None = None
        unqualified_names = env_active_lane_names()
        lane_names_by_process: dict[tuple[int, str, str], str] = {}
        for process in process_list:
            lane_name = lane_name_for_process(process)
            observation = process.classification
            target = observation.target_dir
            root = observation.checkout_root
            unresolved_target = False
            if target is not None:
                absolute = Path(target).is_absolute() or PureWindowsPath(target).is_absolute()
                if not absolute and process.cwd:
                    target = str(Path(process.cwd) / target)
                    absolute = True
                if absolute:
                    if lanes_by_target is None:
                        lanes_by_target = {}
                        for path in lane_dirs:
                            lanes_by_target.setdefault(_process_path_key(path), path)
                    active_path = lanes_by_target.get(_process_path_key(target))
                    lane_name = active_path.name if active_path is not None else None
                    if active_path is not None:
                        observed_active_paths.add(str(active_path))
                else:
                    lane_name = None
                    unresolved_target = True
            elif observation.rustc_output is not None:
                if output_lanes is None:
                    try:
                        roots = set(cargo_lanes_roots(repo_root, validate=True))
                    except (OSError, CargoLanesRootValidationError):
                        roots = set()
                    output_lanes = tuple(
                        (_process_path_key(path), path) for path in lane_dirs if path.parent in roots
                    )
                output = observation.rustc_output
                if not (Path(output).is_absolute() or PureWindowsPath(output).is_absolute()) and process.cwd:
                    output = str(Path(process.cwd) / output)
                matching = []
                if Path(output).is_absolute() or PureWindowsPath(output).is_absolute():
                    key = _process_path_key(output)
                    matching = [path for base, path in output_lanes if key.startswith(base + "/")]
                if len(matching) == 1:
                    active_path = matching[0]
                    observed_active_paths.add(str(active_path))
                    target, lane_name = str(active_path), active_path.name
                else:
                    lane_name, unresolved_target = None, True
            elif root is None or _process_path_key(root) != _process_path_key(repo_root):
                lane_name = None
            if lane_name is not None:
                lane_names_by_process[rust_process_key(process)] = lane_name
                if target is None:
                    unqualified_names.add(lane_name)
            elif observation.is_rust and (unresolved_target or target is None and root is None) and process_scan_error is None:
                process_scan_error = "Rust process checkout/target ownership is unknown; pruning remains unavailable"
        # Match names conservatively when the process did not report a target.
        # A real lock or known target applies only to its owning pool.
        unqualified_folded = {name.casefold() for name in unqualified_names}
        active_paths = {
            str(path) for path in lane_dirs
            if (str(path) in observed_active_paths or path.name.casefold() in unqualified_folded
                or cargo_lock_is_busy(path) or lane_active_lock_is_held(path))
        }
        active_lanes = unqualified_names | set(lane_names_by_process.values()) | {
            path.name for path in lane_dirs if str(path) in active_paths
        }
        stale_lanes = [path for path in lane_dirs if str(path) not in active_paths]
        return cls(
            repo_root=repo_root,
            processes=process_list,
            lane_dirs=lane_dirs,
            lane_names_by_process=lane_names_by_process,
            active_lanes=active_lanes,
            stale_lanes=stale_lanes,
            _lane_mtime=(lane_last_used_mtime if lane_mtime is None else lane_mtime),
            _lane_generations={
                path: _lane_prune_generation(path) for path in lane_dirs
            },
            process_scan_error=process_scan_error,
            active_lane_paths=active_paths,
            quarantined_lanes={
                path.name
                for path in lane_dirs
                if os.path.exists(path / ".lane-cleanup-unconfirmed")
            },
        )

    def lane_mtime(self, path: Path) -> float:
        if path not in self._lane_mtimes:
            self._lane_mtimes[path] = self._lane_mtime(path)
        return self._lane_mtimes[path]

    def target_size(self) -> tuple[int, int]:
        if self._target_size is not None:
            return self._target_size
        target_root = (self.repo_root / "codex-rs" / "target").resolve()
        lane_root = cargo_lanes_root(self.repo_root).resolve()
        sizes = {
            path: (0, 0)
            for path in self.lane_dirs
            if path.resolve().is_relative_to(target_root)
        }
        partitions: dict[Path, tuple[int, int]] = {}
        result = directory_size_bytes(
            target_root,
            subtree_sizes=sizes,
            partition_sizes=partitions,
            partition_exclude=lane_root,
        )
        self._lane_sizes.update(sizes)
        self._non_lane_sizes[lane_root] = (
            sum(size for size, _ in partitions.values()),
            sum(errors for _, errors in partitions.values()),
        )
        self._target_size = result
        return result

    def non_lane_size(self, lane_root: Path, *, size_workers: int) -> tuple[int, int]:
        lane_root = lane_root.resolve()
        if lane_root not in self._non_lane_sizes:
            self._non_lane_sizes[lane_root] = target_non_lane_size_bytes(
                repo_root=self.repo_root, lane_root=lane_root, size_workers=size_workers
            )
        return self._non_lane_sizes[lane_root]

    def lane_sizes(
        self,
        paths: Sequence[Path],
        *,
        size_workers: int,
        lane_size: Callable[[Path], tuple[int, int]] | None = None,
    ) -> dict[Path, tuple[int, int]]:
        missing = [path for path in paths if path not in self._lane_sizes]
        if missing:
            size_func = directory_size_bytes if lane_size is None else lane_size
            self._lane_sizes.update(
                directory_sizes_bytes(
                    missing,
                    size_workers=size_workers,
                    size_func=size_func,
                )
            )
        return {path: self._lane_sizes[path] for path in paths}


def active_rust_processes() -> list[RustProcess]:
    if os.name != "nt":
        raise RustProcessScanError("Rust process discovery requires Windows")
    return active_rust_processes_windows()


def active_rust_processes_windows() -> list[RustProcess]:
    shell = shutil.which("pwsh") or shutil.which("powershell") or "powershell"
    command = (
        "$selfPid = $PID; "
        f'Get-CimInstance Win32_Process -Filter "({WINDOWS_RUST_PROCESS_FILTER}) '
        'AND ProcessId != $selfPid" -ErrorAction Stop | '
        # CIM can retain a row after exit while its command line is already gone.
        # Requery only ambiguous rows; a still-hidden process remains fail-closed.
        "ForEach-Object { if ([string]::IsNullOrWhiteSpace($_.CommandLine)) { "
        'Get-CimInstance Win32_Process -Filter "ProcessId=$($_.ProcessId)" -ErrorAction Stop '
        "} else { $_ } } | "
        "Select-Object Name,ProcessId,CommandLine | ConvertTo-Json -Compress"
    )
    try:
        result = subprocess.run(
            [shell, "-NoProfile", "-Command", command],
            check=True,
            capture_output=True,
            text=True,
            timeout=WINDOWS_PROCESS_SCAN_TIMEOUT_SECONDS,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
        )
    except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
        raise RustProcessScanError(f"Windows Rust process scan failed: {exc}") from exc

    if not result.stdout.strip():
        return []
    try:
        payload = json.loads(result.stdout)
    except json.JSONDecodeError as exc:
        raise RustProcessScanError(
            f"Windows Rust process scan returned invalid JSON: {exc}"
        ) from exc
    rows = payload if isinstance(payload, list) else [payload]
    processes = []
    for row in rows:
        if not isinstance(row, dict):
            continue
        name = str(row.get("Name") or "")
        command_line = str(row.get("CommandLine") or "")
        try:
            pid = int(row.get("ProcessId"))
        except (TypeError, ValueError):
            continue
        process = RustProcess(pid=pid, name=name, command_line=command_line)
        if process.classification.is_rust:
            processes.append(process)
    return processes


def _lane_name_from_command_line(command_line: str) -> str | None:
    if match := LANE_RE.search(command_line):
        return match.group(1)
    if match := SCRIPT_LANE_RE.search(command_line):
        return match.group(1)
    if match := JUST_LANE_RE.search(command_line):
        return match.group(1)
    if match := JUST_FIXED_LANE_RE.search(command_line):
        return JUST_FIXED_LANE_NAMES[match.group(1)]
    return None


def _process_path_key(path: str | Path) -> str:
    value = str(path)
    if PureWindowsPath(value).is_absolute():
        return ntpath.normpath(value).replace("\\", "/").rstrip("/").casefold()
    return str(Path(value).resolve()).replace("\\", "/").rstrip("/")


def _process_command_tokens(command_line: str) -> list[str]:
    if os.name != "nt":
        try:
            return [token.strip('"') for token in shlex.split(command_line, posix=False)]
        except ValueError:
            return []
    if not command_line.strip():
        return []
    # CIM reports a native Windows command line. In particular, shlex splits
    # --out-dir="C:\\path with spaces" in the middle of the value.
    split = ctypes.WinDLL("shell32", winmode=0x800).CommandLineToArgvW
    split.argtypes = (ctypes.c_wchar_p, ctypes.POINTER(ctypes.c_int))
    split.restype = ctypes.POINTER(ctypes.c_wchar_p)
    count = ctypes.c_int()
    argv = split(command_line, ctypes.byref(count))
    if not argv:
        return []
    free = ctypes.WinDLL("kernel32", winmode=0x800).LocalFree
    free.argtypes = (ctypes.c_void_p,)
    free.restype = ctypes.c_void_p
    try:
        return argv[:count.value]
    finally:
        free(argv)


def _classify_rust_process(process: RustProcess) -> RustProcessClassification:
    executable = process.name.lower().removesuffix(".exe")
    if executable not in RUST_PROCESS_CANDIDATE_NAMES:
        return RustProcessClassification(False, None)
    tokens = _process_command_tokens(process.command_line)
    scripts = {"rust_build_status.py"}
    script = None
    if executable in {"python", "python3", "pythonw", "powershell", "pwsh"}:
        for token in tokens[1:]:
            if token.lower() in {"-command", "-c", "-encodedcommand"}:
                break
            if Path(token.replace("\\", "/")).name.lower() in scripts:
                script = token
                break
    is_rust = executable in RUST_PROCESS_NAMES or script is not None or (
        executable == "just"
        and (JUST_LANE_RE.search(process.command_line) is not None
             or JUST_FIXED_LANE_RE.search(process.command_line) is not None)
    )
    if executable in {*RUST_WRAPPER_PROCESS_NAMES, "sh", "bash", "zsh", "cmd"}:
        candidates = tokens
        for index, token in enumerate(tokens):
            if token.lower() in {"-command", "-c", "/c"} and index + 1 < len(tokens):
                try:
                    candidates = shlex.split(tokens[index + 1].strip("\"'"))[:1]
                except ValueError:
                    candidates = []
                break
        is_rust = is_rust or any(
            Path(token.replace("\\", "/")).name.lower().removesuffix(".exe")
            in RUST_PROCESS_NAMES
            for token in candidates
        )
    if not is_rust:
        return RustProcessClassification(False, None)
    target = output = None
    for index, token in enumerate(tokens):
        if token == "--":
            break
        if token == "--target-dir" and index + 1 < len(tokens):
            target = tokens[index + 1]
        elif token.startswith("--target-dir="):
            target = token.split("=", 1)[1].strip('"')
        elif executable == "rustc" and token == "--out-dir" and index + 1 < len(tokens):
            output = tokens[index + 1]
        elif executable == "rustc" and token.startswith("--out-dir="):
            output = token.split("=", 1)[1].strip('"')
    root = None
    if script and (Path(script).is_absolute() or PureWindowsPath(script).is_absolute()):
        root = str((PureWindowsPath(script) if PureWindowsPath(script).is_absolute() else Path(script)).parents[2])
    return RustProcessClassification(is_rust, _lane_name_from_command_line(process.command_line), target, root, output)


def lane_name_for_process(process: RustProcess) -> str | None:
    return process.classification.lane_name


CARGO_LOCK_NAMES = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")


def cargo_lock_is_busy(
    target_dir: Path, *, profile: str | None = None, for_admission: bool = False,
) -> bool:
    if (_binary_file_lock_is_busy(target_dir / ".rust-test-runner.lock")
            or any(_cargo_lock_file_is_busy(target_dir / name) for name in CARGO_LOCK_NAMES)):
        return True
    return _cargo_profile_locks_are_busy(target_dir, profile=profile, for_admission=for_admission)


def _is_v8_gn_source_link(path: Path) -> bool:
    """Recognize the cross-volume V8 build artifact without following its link."""
    if os.name != "nt" or path.name != "gn_root" or not path.is_symlink():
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
                _cargo_lock_file_is_busy(child / name) for name in CARGO_LOCK_NAMES
            ):
                return True
            profiles = child.iterdir() if profile is None else (child / profile,)
            for candidate in profiles:
                if candidate.is_dir():
                    if is_indirect_directory(candidate):
                        if for_admission and _is_v8_gn_source_link(candidate):
                            continue
                        return True
                    if any(_cargo_lock_file_is_busy(candidate / name) for name in CARGO_LOCK_NAMES):
                        return True
    except OSError:
        # A disappearing child does not prove the remaining profiles are idle.
        return True
    return False


def _cargo_lock_file_is_busy(lock_path: Path) -> bool:
    try:
        if not stat.S_ISREG(lock_path.stat().st_mode):
            return False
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
            import msvcrt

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


def lane_active_lock_is_held(lane_dir: Path, *, distinguish_denial: bool = False) -> bool:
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
    except PermissionError:
        return not distinguish_denial
    except OSError:
        return True
    handle: TextIO | None = None
    try:
        try:
            handle = lock_path.open("a", encoding="utf-8")
        except PermissionError as exc:
            # PowerShell can hold the file with FileShare::None. Cleanup
            # protects all unreadable locks; admission distinguishes denial.
            if distinguish_denial and _lock_open_denial(lock_path, exc) is not None:
                return False
            return True
        handle.seek(0)
        try:
            import msvcrt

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


def _lock_open_denial(lock_path: Path, _exc: OSError) -> OSError | None:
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
                self.access_denied = _lock_open_denial(lock_path, open_error)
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
    if os.name != "nt":
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except (OSError, OverflowError):  # OverflowError: pid beyond signed pid_t
            return None
        return True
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
            try:
                import msvcrt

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
    import msvcrt

    msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)


def _try_acquire_binary_file_lock(path: Path) -> BinaryIO | None:
    try:
        handle = path.open("a+b")
    except OSError as exc:
        if _is_file_lock_contention(exc):
            denial = _lock_open_denial(path, exc)
            if denial is not None:
                raise denial from exc if denial is not exc else None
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
            import msvcrt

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





def _safe_lane_name(value: str) -> str:
    if (
        not value
        or re.fullmatch(r"[A-Za-z0-9_.-]+", value) is None
        or re.fullmatch(r"\.+", value) is not None
        or LANE_TRASH_RE.search(value) is not None
    ):
        raise ValueError(f"invalid Cargo lane name {value!r}")
    return value


def source_root_identity(repo_root: Path) -> str:
    return os.path.normcase(os.path.abspath(repo_root))


def source_lane_name(base_lane: str, source_identity: str) -> str:
    """Qualify a lane family by the source it compiles (`<base>-ws-<sha256>`)."""
    source_key = hashlib.sha256(source_identity.encode("utf-8")).hexdigest()
    return _safe_lane_name(f"{_safe_lane_name(base_lane)}-ws-{source_key}")


def _layout_config_layers(path: Path, included: frozenset[Path] = frozenset()) -> Iterator[object]:
    resolved = path.resolve()
    if resolved in included:
        raise ValueError(f"Cargo configuration include cycle at {path}")
    with path.open("rb") as config:
        document = tomllib.load(config)
    includes = document.get("include", ())
    if isinstance(includes, (str, dict)):
        includes = (includes,)
    for include in includes:
        child = include.get("path") if isinstance(include, dict) else include
        if not isinstance(child, str) or not child:
            raise ValueError(f"invalid Cargo configuration include in {path}")
        candidate = path.parent / child
        if isinstance(include, dict) and include.get("optional") is True and not candidate.exists():
            continue
        yield from _layout_config_layers(candidate, included | {resolved})
    build = document.get("build")
    if isinstance(build, dict) and "target" in build:
        yield build["target"]


def _configured_layout_targets(
    cwd: Path, env: Mapping[str, str], overrides: Sequence[str],
) -> list[str]:
    def targets(value: object) -> list[str]:
        values = [value] if isinstance(value, str) else value
        if not isinstance(values, list) or not all(isinstance(item, str) and item for item in values):
            raise ValueError(f"invalid Cargo build.target: {value!r}")
        return values

    def merge(current: object, value: object) -> object:
        return current + value if isinstance(current, list) and isinstance(value, list) else value

    cargo_home = cargo_home_path(env, cwd)
    discovered = _effective_cargo_configs(cwd, cargo_home)
    effective: object = None
    for path in dict.fromkeys([discovered[0], *reversed(discovered[1:])]):
        if path.is_file():
            for value in _layout_config_layers(path):
                effective = merge(effective, value)
    if "CARGO_BUILD_TARGET" in env:
        effective = env["CARGO_BUILD_TARGET"]
    for override in overrides:
        config_path = cwd / override
        if "=" not in override:
            for value in _layout_config_layers(config_path):
                effective = merge(effective, value)
        else:
            document = tomllib.loads(override)
            build = document.get("build")
            if isinstance(build, dict) and "target" in build:
                effective = merge(effective, build["target"])
    return targets(effective) if effective is not None else []


def _cargo_native_layouts(
    command: Sequence[str], cwd: Path, env: Mapping[str, str],
) -> list[tuple[str, list[str]]]:
    index = _cargo_launch_subcommand(command)
    if index is None:
        return [("debug", [])]
    subcommand = command[index]
    cargo_offset = _cargo_launch_offset(command)
    assert cargo_offset is not None
    profile = {"bench": "release", "install": "release"}.get(subcommand, "debug")
    profiles = [] if subcommand == "watch" else _cargo_profile_options(command)
    if profiles:
        selected = profiles[-1]
        profile = {"dev": "debug", "test": "debug", "bench": "release"}.get(selected, selected)
    targets, overrides = [], []
    for option, value in _cargo_global_values(command, cargo_offset + 1, index):
        if option == "-C":
            cwd /= value
        elif option == "--config":
            overrides.append(value)
    args = iter(command[index + 1:] if subcommand != "watch" else ())
    for token in args:
        if token == "--":
            break
        if token == "-C":
            cwd /= next(args, "")
        elif token.startswith("-C") and len(token) > 2:
            cwd /= token[2:]
        elif token == "--debug" and subcommand == "install" and not profiles:
            profile = "debug"
        elif token in {"--target", "--config"}:
            (targets if token == "--target" else overrides).append(next(args, ""))
        elif token.startswith(("--target=", "--config=")):
            opt, value = token.split("=", 1)
            (targets if opt == "--target" else overrides).append(value)
        elif token in {
            "--bin", "--example", "--test", "--bench", "--exclude", "--features", "-F",
            "--package", "-p", "--jobs", "-j", "--target-dir", "--manifest-path",
            "-Z", "--color", "--profile", "--cargo-profile", "-P", "--config-file",
            "--tool-config-file", "--user-config-file", "--message-format",
        }:
            next(args, None)
    if subcommand == "watch":
        watch = list(command[cargo_offset:])
        execs, _, watch_cwd, shell = _cargo_watch_execs(watch, index - cargo_offset, working_dir=cwd)
        layouts = []
        for _, _, value in execs or [(0, "", "check")]:
            embedded = [word for word, _, _ in _cargo_watch_words(value, shell=shell)]
            layouts.extend(_cargo_native_layouts(["cargo", *embedded], watch_cwd, env))
        return layouts
    return [(profile, targets or _configured_layout_targets(cwd, env, overrides))]


def cargo_lane_native_output_path(
    target_dir: Path, command: Sequence[str], build_context: Mapping[str, object] | None = None,
    *, layouts: Sequence[tuple[str, list[str]]] | None = None,
) -> Path:
    """Representative longest MSVC assembler output, including cross-target layout."""
    if layouts is None:
        settings = (build_context or {}).get("environment", {})
        env = {**os.environ, **settings} if isinstance(settings, dict) else os.environ
        layouts = _cargo_native_layouts(command, Path.cwd(), env)
    prefixes = []
    for profile, targets in layouts:
        prefixes.append(target_dir / profile)
        for target in targets:
            # A custom spec contributes its basename, not its defining path.
            name = PureWindowsPath(target).stem if target.endswith(".json") else target
            prefixes.append(target_dir / name / profile)
    suffix = Path("build") / ("blake3-" + "f" * 16) / "out" / (
        "f" * 16 + "-blake3_sse41_x86-64_windows_msvc.o"
    )
    return max((prefix / suffix for prefix in prefixes), key=lambda path: len(str(path).encode("utf-16-le")))


def cargo_needs_native_output_preflight(command: Sequence[str]) -> bool:
    """Skip assembler budgeting only when Cargo is known not to compile."""
    index = _cargo_launch_subcommand(command)
    if index is None:
        # Opaque wrappers can invoke Cargo and use the reserved target. Keep
        # their existing conservative check.
        return True
    # These are built-in Cargo commands, not user-configurable aliases or
    # plugins. Keep budgeting for unknown or delegated subcommands.
    return command[index] not in {
        "add", "clean", "fetch", "generate-lockfile", "help", "info", "init",
        "locate-project", "login", "logout", "metadata", "new", "owner",
        "read-manifest", "remove", "report", "search", "tree", "uninstall",
        "update", "vendor", "verify-project", "version", "yank",
    }


def cargo_lane_root_for_build(
    repo_root: Path, lane_root: Path | None, base_lane: str, command: Sequence[str],
    build_context: Mapping[str, object] | None = None,
) -> Path:
    """Select a private short default, or reject an explicit overlong root before Cargo."""
    root = _checked_cargo_lanes_path(lane_root or cargo_lanes_root(repo_root))
    if os.name != "nt" or not cargo_needs_native_output_preflight(command):
        return root
    settings = (build_context or {}).get("environment", {})
    env = {**os.environ, **settings} if isinstance(settings, dict) else os.environ
    layouts = _cargo_native_layouts(command, Path.cwd(), env)

    def native_output(candidate: Path) -> Path:
        return cargo_lane_native_output_path(candidate / (base_lane + "-65"), command, layouts=layouts)

    output = native_output(root)
    if (len(str(output).encode("utf-16-le")) // 2 >= 260 and lane_root is None
            and not os.environ.get("CODEX_CARGO_LANES_ROOT", "").strip()):
        root = _checked_cargo_lanes_path(_short_cargo_lanes_root(repo_root))
        output = native_output(root)
    if len(str(output).encode("utf-16-le")) // 2 >= 260:
        raise CargoLanesRootValidationError(
            f"native assembler output path exceeds the Windows 259 UTF-16-unit budget: {output}; "
            "use a shorter --lanes-root/-LanesRoot and lane name; the lane owner initializes its ownership marker"
        )
    return root


def _cargo_profile_options(command: Sequence[str]) -> list[str]:
    """Cargo artifact profile only; never Nextest policy or program arguments."""
    if len(command) >= 4 and Path(command[0]).stem.lower() == "rustup" and command[1] == "run":
        cargo_index = 4 if command[2] == "--install" else 3
        if cargo_index < len(command) and Path(command[cargo_index]).stem.lower() == "cargo":
            return _cargo_profile_options(command[cargo_index:])
    cargo_index = _cargo_subcommand_index(command) if command and Path(command[0]).stem.lower() == "cargo" else None
    subcommand = command[cargo_index] if cargo_index is not None else None
    nextest = subcommand == "nextest"
    profile: list[str] = []
    start = cargo_index + 1 if cargo_index is not None else 1
    consumed = 0
    tokens = iter(enumerate(command[start:], start))
    for index, token in tokens:
        if index < consumed:
            continue
        if token == "--":
            break
        if subcommand == "watch" and token.startswith("-") and not token.startswith("--"):
            short = token[1:]
            flags = len(short) - len(short.lstrip("cqNhV"))
            if short[flags:flags + 1] == "x":
                token = "-" + short[flags:]
        if subcommand == "watch" and (token in {"--exec", "-x"} or token.startswith(("--exec=", "-x"))):
            value = next(tokens, (0, ""))[1] if token in {"--exec", "-x"} else token.split("=", 1)[1] if token.startswith("--exec=") else token[2:].removeprefix("=")
            embedded = shlex.split(value)
            profile = _cargo_profile_options(["cargo", *embedded]) or profile
        elif subcommand not in (None, "watch"):
            option = cargo_build_option(command, index, additional_options={"-P", "--cargo-profile"})
            if option is not None:
                name, value, width = option
                consumed = index + width
                if name == ("--cargo-profile" if nextest else "--profile"):
                    profile = ["--profile", value]
            if token == "--release" or cargo_short_release(token):
                profile = ["--profile", "release"]
        elif token in {"--release", "-r"}:
            profile = ["--profile", "release"]
        elif token in {"--profile", "-P", "--config", "--target", "--features", "-F", "-p", "--package", "--target-dir", "--manifest-path", "-C", "-Z", "--watch", "-w", "--shell", "-s", "--workdir", "--ignore", "-i", "--env", "-E", "--env-file", "--delay", "-d"}:
            value = next(tokens, (0, ""))[1]
            if token == "--profile":
                profile = ["--profile", value]
        elif token.startswith("--profile="):
            profile = ["--profile", token.split("=", 1)[1]]
    return profile


def _auto_lane_base(command: Sequence[str]) -> str:
    signature = " ".join(command).strip()
    release = _cargo_profile_options(command) == ["--profile", "release"]
    from scripts.build.rust_tool_env import CORE_BUILD_PACKAGES, cargo_package_specs

    # Affinity also covers Cargo watch's embedded --exec/-x command strings.
    packages = cargo_package_specs(signature.split())
    if packages:
        base = (
            "core-tests"
            if any(package in packages for package in CORE_BUILD_PACKAGES)
            else packages[0]
        )
    elif command:
        program = Path(command[0]).stem
        # Job count and run/test/bench arguments do not select compiled
        # artifacts. Keep compiler/plugin arguments in the affinity signature.
        subcommand = _cargo_subcommand_index(command)
        if (
            program == "cargo"
            and subcommand is not None
            and command[subcommand]
            in {
                "build",
                "b",
                "check",
                "c",
                "test",
                "t",
                "clippy",
                "doc",
                "d",
                "rustc",
                "rustdoc",
                "bench",
                "run",
                "r",
            }
        ):
            normalized = []
            tokens = iter(command)
            for token in tokens:
                if token == "--":
                    if command[subcommand] not in {"test", "t", "bench", "run", "r"}:
                        normalized.extend([token, *tokens])
                    break
                if token in {"--jobs", "-j"}:
                    next(tokens, None)
                    continue
                if token.startswith("--jobs=") or re.fullmatch(r"-j=?(?:[+-]?\d+|default)", token):
                    continue
                if token in {"--quiet", "-q", "--verbose", "-v", "-vv"}:
                    continue
                if token == "--color":
                    next(tokens, None)
                    continue
                if token.startswith("--color="):
                    continue
                normalized.append(token)
                if token in {
                    "--config",
                    "-C",
                    "-Z",
                    "--manifest-path",
                    "--target-dir",
                    "--target",
                    "--profile",
                    "--features",
                    "-F",
                    "--bin",
                    "--example",
                    "--test",
                    "--bench",
                    "--message-format",
                    "--exclude",
                    "--package",
                    "-p",
                }:
                    normalized.append(next(tokens, ""))
            signature = " ".join(normalized).strip()
        digest = hashlib.sha1(signature.encode("utf-8")).hexdigest()[:8]
        base = f"{program}-{digest}"
    else:
        base = "auto"
    safe = re.sub(r"[^A-Za-z0-9_.-]", "-", base).strip("-") or "auto"
    return f"{safe}-release" if release else safe


def initialize_cargo_lanes_root(repo_root: Path, lane_root: Path) -> Path:
    lane_root = _checked_cargo_lanes_path(lane_root)
    default_root = default_cargo_lanes_root(repo_root)
    marker = lane_root / CARGO_LANES_ROOT_MARKER
    if os.path.lexists(marker):
        # Reading an already-published immutable marker needs no sibling write.
        _validate_lane_marker(marker)
        return lane_root
    # Keep the lock outside the directory whose ownership is in question.
    lock_path = lane_root.with_name(f".{lane_root.name}.lane-init.lock")
    with repository_lock(lock_path, "Cargo lane initialization", timeout=30):
        lane_root = _checked_cargo_lanes_path(lane_root)
        lane_root.mkdir(parents=True, exist_ok=True)
        _write_or_validate_lane_marker(lane_root, default_root)
    return lane_root


def _validate_lane_marker(marker: Path) -> None:
    try:
        observation = marker.lstat()
        valid_marker = (
            not _observation_is_indirect(observation)
            and stat.S_ISREG(observation.st_mode)
            and marker.read_text(encoding="utf-8").strip()
            == CARGO_LANES_ROOT_MARKER_CONTENT
        )
    except (OSError, UnicodeError):
        valid_marker = False
    if not valid_marker:
        raise CargoLanesRootValidationError(f"invalid Cargo lanes root marker {marker}")


def _write_or_validate_lane_marker(lane_root: Path, default_root: Path) -> None:
    marker = lane_root / CARGO_LANES_ROOT_MARKER
    if os.path.lexists(marker):
        _validate_lane_marker(marker)
    else:
        entries = list(lane_root.iterdir())
        if lane_root != default_root and entries:
            raise CargoLanesRootValidationError(
                f"custom Cargo lanes root must be empty or contain {CARGO_LANES_ROOT_MARKER}: "
                f"{lane_root}"
            )
        with tempfile.TemporaryDirectory(dir=lane_root.parent, prefix=f".{lane_root.name}.marker-") as stage:
            candidate = Path(stage) / marker.name
            candidate.write_text(f"{CARGO_LANES_ROOT_MARKER_CONTENT}\n", encoding="utf-8")
            os.replace(candidate, marker)


@dataclass(frozen=True)
class LaneReservationCandidate:
    name: str
    path: Path
    observation: os.stat_result | None


def _observation_is_indirect(observation: os.stat_result) -> bool:
    file_attributes = getattr(observation, "st_file_attributes", 0) or 0
    return stat.S_ISLNK(observation.st_mode) or bool(
        file_attributes & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    )


def _lane_path_observation(path: Path) -> os.stat_result | None:
    try:
        return os.lstat(path)
    except FileNotFoundError:
        return None


def _lane_prune_generation(path: Path) -> tuple[int, ...] | None:
    """Bind eligibility to both the directory and its last reservation."""
    observed = _lane_path_observation(path)
    if observed is None:
        return None
    stamp = _lane_path_observation(path / LANE_LAST_USED_STAMP)
    return (
        observed.st_dev,
        observed.st_ino,
        observed.st_ctime_ns,
        observed.st_mtime_ns,
        *(
            ()
            if stamp is None
            else (
                stamp.st_dev,
                stamp.st_ino,
                stamp.st_mtime_ns,
                stamp.st_ctime_ns,
                stamp.st_size,
            )
        ),
    )


_CARGO_PROFILE_CACHE_DIRS = frozenset({".fingerprint", "build", "deps", "examples", "incremental"})


def _has_cargo_layout_lock(path: Path) -> bool:
    return any(_lane_path_observation(path / name) is not None for name in CARGO_LOCK_NAMES)


def _prunable_cargo_profiles(
    path: Path, *, include_unlocked_artifacts: bool = False,
) -> Iterator[Path]:
    def is_profile(directory: Path) -> bool:
        return _has_cargo_layout_lock(directory) or (
            include_unlocked_artifacts and is_cargo_artifact_dir(directory)
        )

    for child in path.iterdir():
        if (child.name.casefold() == "test-runner-logs" or is_indirect_directory(child)
                or not child.is_dir()):
            continue
        if is_profile(child):
            yield child
            continue
        for profile in child.iterdir():
            if not is_indirect_directory(profile) and profile.is_dir() and is_profile(profile):
                yield profile


@contextmanager
def _hold_cargo_layout_locks(path: Path) -> Iterator[bool]:
    """Claim Cargo's existing or absent lock slots without replacing them."""
    import msvcrt

    with ExitStack() as stack:
        slots = []
        try:
            for name in CARGO_LOCK_NAMES:
                slot = path / name
                before = _lane_path_observation(slot)
                if before is not None and (
                    _observation_is_indirect(before) or not stat.S_ISREG(before.st_mode)
                ):
                    raise OSError(f"indirect or non-file Cargo lock: {slot}")
                handle = stack.enter_context(slot.open("a+b"))
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                slots.append((slot, handle))
            for slot, handle in slots:
                after = slot.lstat()
                if (_observation_is_indirect(after) or not stat.S_ISREG(after.st_mode)
                        or not os.path.samestat(after, os.fstat(handle.fileno()))):
                    raise OSError(f"Cargo lock slot changed: {slot}")
        except OSError:
            yield False
        else:
            yield True


def _profile_cache_entries(profile: Path) -> Iterator[Path]:
    for entry in profile.iterdir():
        info = entry.lstat()
        if _observation_is_indirect(info):
            continue
        if (stat.S_ISDIR(info.st_mode) and entry.name in _CARGO_PROFILE_CACHE_DIRS
                and not _has_cargo_layout_lock(entry)) or (
            stat.S_ISREG(info.st_mode) and not entry.name.startswith(".")
        ):
            yield entry


def _has_prunable_cargo_cache(path: Path) -> bool:
    try:
        return any(
            next(_profile_cache_entries(profile), None) is not None
            for profile in _prunable_cargo_profiles(path, include_unlocked_artifacts=True)
        )
    except OSError:
        return False


def _reclaimable_cargo_cache_size(path: Path) -> tuple[int, int]:
    # A retained lane/profile skeleton and unrelated evidence are not savings.
    size, errors = 0, 0
    try:
        pending = [
            entry for profile in _prunable_cargo_profiles(path, include_unlocked_artifacts=True)
            for entry in _profile_cache_entries(profile)
        ]
    except OSError:
        return 0, 1
    while pending:
        entry = pending.pop()
        try:
            info = entry.lstat()
            if _observation_is_indirect(info):
                continue
            if stat.S_ISDIR(info.st_mode):
                pending.extend(entry.iterdir())
            elif stat.S_ISREG(info.st_mode) and info.st_nlink == 1:
                size += info.st_size
        except OSError:
            errors += 1
    return size, errors


def _detach_expendable_lane_cache(path: Path, trash: Path) -> bool:
    """Detach Cargo-owned cache entries while keeping every lock slot stable."""
    detached = False
    # The managed lane coordinator does not serialize raw Cargo. Hold its
    # actual profile and root locks (including absent slots) across each move.
    with _hold_cargo_layout_locks(path) as root_held:
        if not root_held:
            return False
        for profile in _prunable_cargo_profiles(path, include_unlocked_artifacts=True):
            if next(_profile_cache_entries(profile), None) is None:
                continue
            with _hold_cargo_layout_locks(profile) as held:
                if not held:
                    continue
                for entry in _profile_cache_entries(profile):
                    if not detached:
                        trash.mkdir(exist_ok=False)
                    destination = trash / entry.relative_to(path)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    entry.replace(destination)
                    detached = True
    return detached


def _lane_reservation_candidates(
    lane_root: Path,
    base_lane: str,
) -> list[LaneReservationCandidate]:
    candidates: list[LaneReservationCandidate] = []
    pattern = re.compile(rf"^{re.escape(base_lane)}(?:-\d+)?$")
    warm: list[LaneReservationCandidate] = []
    with os.scandir(lane_root) as entries:
        for entry in entries:
            if pattern.fullmatch(entry.name) is None:
                continue
            try:
                observation = entry.stat(follow_symlinks=False)
            except OSError:
                continue
            if not stat.S_ISDIR(observation.st_mode) or _observation_is_indirect(
                observation
            ):
                continue
            warm.append(
                LaneReservationCandidate(
                    name=entry.name,
                    path=Path(entry.path),
                    observation=observation,
                )
            )

    def warm_sort_key(
        candidate: LaneReservationCandidate,
    ) -> tuple[float, str, str]:
        assert candidate.observation is not None
        return (
            -lane_last_used_mtime(candidate.path),
            candidate.name.casefold(),
            candidate.name,
        )

    warm.sort(key=warm_sort_key)
    candidates.extend(warm)
    observed_names = {candidate.name for candidate in candidates}
    for name in [base_lane, *(f"{base_lane}-{index}" for index in range(2, 66))]:
        if name not in observed_names:
            candidates.append(
                LaneReservationCandidate(
                    name=name,
                    path=lane_root / name,
                    observation=None,
                )
            )
            observed_names.add(name)
    return candidates


def _nonnegative_wait_seconds(value: str | float) -> float:
    seconds = float(value)
    if not math.isfinite(seconds) or seconds < 0:
        raise ValueError("wait must be a finite nonnegative number")
    return seconds


def _lane_compile_kind(command: Sequence[str]) -> str | None:
    index = _cargo_launch_subcommand(command)
    return {"build": "build", "b": "build", "check": "check", "c": "check"}.get(command[index]) if index is not None else None


def _lane_duration_samples(path: Path) -> dict[str, float]:
    """Advisory durations only; lane and resource locks still own admission."""
    try:
        row = json.loads((path / ".lane-build-duration.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    if not isinstance(row, dict):
        return {}
    return {
        key: float(row[key]) for key in ("warm", "cold", "seeded")
        if type(row.get(key)) in (int, float) and 0 < row[key] <= 3600
    }


def _observe_lane_duration(path: Path, kind: str, seconds: float, *, reuse_samples: bool) -> None:
    if not 0 < seconds <= 3600:
        return
    samples = _lane_duration_samples(path) if reuse_samples else {}
    samples[kind] = seconds
    try:
        write_json_atomic(path / ".lane-build-duration.json", samples)
    except OSError as error:
        print(f"warning: could not save advisory Cargo lane durations: {error}", file=sys.stderr)


def _prefer_busy_warm_lane(
    busy: Sequence[Path], compatible: set[Path], *, seeded: bool,
    subcommand: str | None, deadline: float, progress: dict[str, object] | None,
) -> bool:
    if subcommand not in ("build", "check") or not busy or time.monotonic() >= deadline:
        return False
    histories = {path: _lane_duration_samples(path) for path in compatible}
    kind = "seeded" if seeded else "cold"
    prior = [samples[kind] for samples in histories.values() if kind in samples]
    now = time.time()
    estimates = []
    for path in busy:
        # An external Cargo lock without this runner's active reservation
        # cannot provide a reliable start timestamp.
        if path not in histories or not lane_active_lock_is_held(path):
            continue
        try:
            age = now - (path / LANE_LAST_USED_STAMP).stat().st_mtime
        except OSError:
            continue
        warm = histories[path].get("warm", 15.0 if subcommand == "build" else 5.0)
        if not 0 <= age <= warm + 3:
            continue
        estimates.append((max(0.0, warm - age) + warm, warm))
    if not estimates:
        return False
    via_warm, warm = min(estimates)
    # Bias toward overlap when seed copying is cheap or another full compile
    # is actually predicted to win. An unmeasured estimate is not a receipt.
    overflow = min(prior) if prior else (
        warm + 8 if seeded else (120.0 if subcommand == "build" else 30.0)
    )
    wait = via_warm + 1 < overflow
    if progress is not None:
        progress["overflowEstimate"] = {
            "choice": "wait-warm" if wait else "allow-overflow",
            "warmSeconds": round(via_warm, 3), "overflowSeconds": round(overflow, 3),
            "overflowClass": kind, "overflowMeasured": bool(prior),
        }
    return wait


def _lanes_in_use(candidates: Sequence[LaneReservationCandidate]) -> int:
    """Existing lanes of one family that hold a reservation or a Cargo lock."""
    return len(_busy_lane_paths(candidates))


def _busy_lane_paths(candidates: Sequence[LaneReservationCandidate]) -> list[Path]:
    return [
        candidate.path
        for candidate in candidates
        if candidate.path.is_dir()
        and (
            lane_active_lock_is_held(candidate.path, distinguish_denial=True)
            or cargo_lock_is_busy(candidate.path, for_admission=True)
        )
    ]


@contextmanager
def _reservation_coordination_lock(
    lane_root: Path, timeout_seconds: float, waits: dict[str, float | str],
) -> Iterator[None]:
    """Coordinate one reservation pass without discarding the wait around it.

    A reservation already waits for busy lanes and refused admission until the
    caller stops it (no runner deadline). An expired per-attempt grace is
    reported with its holder and retried, not raised, unless the lock file has
    been access-denied for LANE_COORDINATION_DENIED_LIMIT_SECONDS; prune keeps
    its bounded failure.
    """
    stack = ExitStack()
    while True:
        try:
            stack.enter_context(cargo_lane_coordination_lock(
                lane_root, timeout_seconds=timeout_seconds, purpose="lane reservation",
            ))
            break
        except LaneCoordinationTimeout as timeout:
            now = time.monotonic()
            waits["count"] = waits.get("count", 0) + 1
            waits["lastHolder"] = timeout.holder
            if timeout.access_denied is None:
                waits.pop("deniedSince", None)
            elif now - waits.setdefault("deniedSince", now) >= LANE_COORDINATION_DENIED_LIMIT_SECONDS:
                raise  # Not contention: nothing releases a read-only or ACL-denied file.
            if now - waits.get("reportedAt", -math.inf) >= 60:
                waits["reportedAt"] = now
                print(
                    f"waiting for lane coordination (the {timeout_seconds:g}s grace expired "
                    f"{int(waits['count'])} time(s) so far; retrying): {timeout}",
                    file=sys.stderr,
                )
            # A zero or tiny grace must not turn the retry into a busy spin.
            time.sleep(LANE_COORDINATION_RETRY_FLOOR_SECONDS)
    waits.pop("deniedSince", None)
    with stack:
        yield


class _ReservationProgress:
    """Wait phases of one lane reservation, kept in a caller-owned dict.

    Phases: coordination-lock (acquiring the shared lock), lane-selection
    (holding it), resource-admission (the caller's admit check, lock released),
    retry-wait (sleep before the next pass), then reserved. `phaseMs` holds
    closed phases; `phase`/`phaseEnteredAt` name the open one.
    """

    REPORT_SECONDS = 60.0

    def __init__(self, base_lane: str, record: dict[str, object] | None) -> None:
        self.base_lane = base_lane
        self.record = {} if record is None else record
        self.started = self.phase_started = self.reported_at = time.monotonic()
        self.phase: str | None = None
        self.record.update(phase=None, phaseMs={}, passes=0, outcomes={}, lastOutcome=None,
                           coordinationGraceExpiries=0, lastCoordinationHolder=None)

    def enter(self, phase: str) -> None:
        now = time.monotonic()
        if self.phase is not None:
            totals = self.record["phaseMs"]
            totals[self.phase] = totals.get(self.phase, 0.0) + (now - self.phase_started) * 1000
        self.phase, self.phase_started = phase, now
        self.record.update(phase=phase, phaseEnteredAt=time.time(),
                           elapsedMs=(now - self.started) * 1000)

    def locked(self, coordination_waits: Mapping[str, object]) -> None:
        self.enter("lane-selection")
        self._copy_coordination(coordination_waits)

    @contextmanager
    def coordinating(self, coordination_waits: Mapping[str, object]) -> Iterator[None]:
        # A raise while acquiring the lock (the access-denied limit or an interrupt)
        # skips locked().
        try:
            yield
        finally:
            self._copy_coordination(coordination_waits)

    def _copy_coordination(self, coordination_waits: Mapping[str, object]) -> None:
        self.record["coordinationGraceExpiries"] = int(coordination_waits.get("count", 0))
        if "lastHolder" in coordination_waits:
            self.record["lastCoordinationHolder"] = coordination_waits["lastHolder"]

    def retrying(self, outcome: str) -> None:
        outcomes = self.record["outcomes"]
        outcomes[outcome] = outcomes.get(outcome, 0) + 1
        self.record.update(passes=self.record["passes"] + 1, lastOutcome=outcome,
                           lastPassAt=time.time())
        self.enter("retry-wait")
        now = time.monotonic()
        if now - self.reported_at >= self.REPORT_SECONDS:
            # Phase totals only; the coordination holder has its own report.
            self.reported_at = now
            phases = ", ".join(f"{name} {ms / 1000:.1f}s" for name, ms in self.record["phaseMs"].items())
            print(
                f"still waiting for a Cargo lane for {self.base_lane!r} after "
                f"{now - self.started:.0f}s ({self.record['passes']} passes, last {outcome}; "
                f"by outcome {outcomes}; by phase {phases})",
                file=sys.stderr,
            )


@contextmanager
def _retain_cleanup_failure(primary: BaseException | None, phase: str) -> Iterator[None]:
    """Keep the original unconfirmed cleanup or interruption as the verdict."""
    try:
        yield
    except Exception as secondary:
        if not isinstance(primary, (CleanupFailed, KeyboardInterrupt)):
            raise
        primary.add_note(f"{phase}: {secondary}")

@contextmanager
def reserve_cargo_lane(
    *,
    repo_root: Path,
    requested_lane: str,
    command: Sequence[str],
    lane_root: Path | None = None,
    lock_timeout_seconds: float = LANE_COORDINATION_GRACE_SECONDS,
    warm_wait_seconds: float = 0.0,
    allow_cold_overflow: bool = False,
    build_context: Mapping[str, object] | None = None,
    max_active_lanes: int | None = None,
    source_identity: str | None = None,
    rank: Callable[[Path], float] | None = None,
    admit: Callable[[Path], bool] | None = None,
    retry_admission: Callable[[], None] | None = None,
    progress: dict[str, object] | None = None,
) -> Iterator[tuple[str, Path]]:
    """Reserve a lane; `rank` orders warm candidates (lower first) before LRU.

    `progress`, when given, is updated in place with the current wait phase and
    per-phase totals, so a caller's receipt keeps them even if the wait fails.
    A refused resource admission may use `retry_admission` to wait without either lock.
    """
    warm_wait_seconds = _nonnegative_wait_seconds(warm_wait_seconds)
    lock_timeout_seconds = _nonnegative_wait_seconds(lock_timeout_seconds)
    if max_active_lanes is not None and max_active_lanes < 1:
        raise ValueError("max active lanes must be at least 1")
    explicit = requested_lane != "auto"
    # Relative dep-info cannot authenticate a legacy or another checkout's
    # backdated sources. All roots, including the default, need custody.
    base_lane = source_lane_name(
        requested_lane if explicit else _auto_lane_base(command),
        source_identity or source_root_identity(repo_root),
    )
    root = initialize_cargo_lanes_root(repo_root, cargo_lane_root_for_build(
        repo_root, lane_root, base_lane, command, build_context,
    ))
    active_handle: BinaryIO | None = None
    target_dir: Path | None = None
    resolved_lane: str | None = None
    deadline = time.monotonic() + warm_wait_seconds
    adaptive_deadline = deadline + 30
    estimate_subcommand = _lane_compile_kind(command) if build_context is not None else None
    announced_wait = False
    coordination_waits: dict[str, float | str] = {}
    retry_delay = 0.01
    waits = _ReservationProgress(base_lane, progress)
    while active_handle is None:
        busy_reusable = False
        busy_compatible: list[Path] = []
        denied_locks: list[tuple[Path, OSError]] = []
        waits.enter("coordination-lock")
        with waits.coordinating(coordination_waits), _reservation_coordination_lock(
            root, lock_timeout_seconds, coordination_waits,
        ):
            waits.locked(coordination_waits)
            candidates = _lane_reservation_candidates(root, base_lane)
            existing = [candidate for candidate in candidates if candidate.observation is not None]
            warm_paths = {
                candidate.path for candidate in existing if _is_warm_lane_dir(candidate.path)
            }
            contexts = {path: _read_lane_build_context(path) for path in warm_paths} if build_context is not None else {}
            compatible_paths = {
                path for path in warm_paths
                if build_context is None or _lane_cache_affinity(contexts[path], build_context) < 2
            }
            exact_paths = {path for path, context in contexts.items() if context == build_context}
            candidates.sort(
                key=lambda candidate: (
                    candidate.path not in compatible_paths,
                    candidate.path not in warm_paths,
                    rank(candidate.path) if rank is not None and candidate.path in warm_paths else 0,
                    # Cold placeholders keep deterministic base/overflow order.
                    0
                    if not explicit
                    or candidate.path in warm_paths
                    or candidate.name == base_lane
                    else int(candidate.name.removeprefix(base_lane + "-")),
                )
            )
            # Bound how many lanes of this family build at once, warm or cold:
            # at the bound, wait for one to finish.
            at_capacity = (
                max_active_lanes is not None
                and _lanes_in_use(existing) >= max_active_lanes
            )
            quarantined = {candidate.path for candidate in existing
                           if (candidate.path / ".lane-cleanup-unconfirmed").exists()}
            if quarantined and (
                (max_active_lanes is not None and len(quarantined) >= max_active_lanes)
                or all(candidate.path in quarantined for candidate in candidates)
            ):
                raise RuntimeError(
                    "Cargo lane admission blocked by unconfirmed cleanup; inspect descendants before "
                    "clearing quarantine: " + ", ".join(map(str, sorted(quarantined)))
                )
            for candidate in () if at_capacity else candidates:
                candidate_name = _safe_lane_name(candidate.name)
                candidate_dir = candidate.path
                observation = _lane_path_observation(candidate_dir)
                if observation is not None and _observation_is_indirect(observation):
                    raise CargoLanesRootValidationError(
                        f"refusing indirect Cargo lane path {candidate_dir}"
                    )
                if (candidate_dir / ".lane-cleanup-unconfirmed").exists():
                    continue
                warm = candidate_dir in warm_paths
                compatible = candidate_dir in compatible_paths
                if busy_reusable and not compatible and (compatible_paths or not warm):
                    if (not allow_cold_overflow or time.monotonic() < deadline
                            or _prefer_busy_warm_lane(
                                busy_compatible, exact_paths, seeded=False,
                                subcommand=estimate_subcommand, deadline=adaptive_deadline, progress=progress,
                            )):
                        break
                candidate_dir.mkdir(exist_ok=True)
                lock_path = candidate_dir / ".lane-active.lock"
                try:
                    candidate_handle = _try_acquire_binary_file_lock(lock_path)
                except PermissionError as exc:
                    denied_locks.append((lock_path, exc))
                    busy_reusable |= compatible or not compatible_paths
                    continue
                if candidate_handle is not None:
                    try:
                        # A managed owner is rejected at lock acquisition. Still
                        # check native Cargo's locks before using this lane.
                        if not cargo_lock_is_busy(candidate_dir, for_admission=True):
                            target_dir = candidate_dir.resolve()
                            resolved_lane = candidate_name
                            active_handle = candidate_handle
                            break
                    finally:
                        if active_handle is None:
                            primary = sys.exception()
                            try:
                                with _retain_cleanup_failure(primary, "unselected lane unlock"):
                                    _release_binary_file_lock(candidate_handle)
                            finally:
                                with _retain_cleanup_failure(primary, "unselected lane lock close"):
                                    candidate_handle.close()
                busy_reusable |= compatible or not compatible_paths
                if compatible:
                    busy_compatible.append(candidate_dir)
        if active_handle is None and denied_locks:
            lock_path, denial = denied_locks[0]
            raise PermissionError(f"cannot open Cargo lane reservation lock {lock_path}: {denial}") from denial
        outcome = "at-capacity" if at_capacity else "lanes-busy"
        if active_handle is not None:
            waits.enter("resource-admission")
            admitted = False
            try:
                admitted = admit is None or admit(target_dir)
            finally:
                if not admitted:
                    primary = sys.exception()
                    try:
                        with _retain_cleanup_failure(primary, "unadmitted lane unlock"):
                            _release_binary_file_lock(active_handle)
                    finally:
                        with _retain_cleanup_failure(primary, "unadmitted lane lock close"):
                            active_handle.close()
                        active_handle = None
            if admitted:
                break
            outcome = "admission-refused"
        waits.retrying(outcome)
        if not announced_wait:
            print(
                f"waiting for a reusable Cargo lane for {base_lane!r}",
                file=sys.stderr,
            )
            announced_wait = True
        # Release the coordination lock while waiting so owners can finish and
        # other work can reserve unrelated lanes.
        if outcome == "admission-refused":
            if retry_admission is not None:
                retry_admission()
            else:
                time.sleep(0.25)
        else:
            now = time.monotonic()
            # Do not postpone the warm-overflow decision past a policy deadline
            # just because the previous pass hit the backoff ceiling.
            next_boundary = min((at - now for at in (deadline, adaptive_deadline) if at > now),
                                default=retry_delay)
            time.sleep(min(retry_delay, next_boundary))
            retry_delay = min(0.05, retry_delay * 1.5)
    waits.enter("reserved")
    assert active_handle is not None and target_dir is not None and resolved_lane is not None
    stamp = target_dir / LANE_LAST_USED_STAMP
    try:
        stamp.write_text(f"{time.time()}\n", encoding="utf-8")
        yield resolved_lane, target_dir
    finally:
        primary = sys.exception()
        try:
            with _retain_cleanup_failure(primary, "lane last-used timestamp"):
                stamp.write_text(f"{time.time()}\n", encoding="utf-8")
        finally:
            try:
                with _retain_cleanup_failure(primary, "lane unlock"):
                    _release_binary_file_lock(active_handle)
            finally:
                with _retain_cleanup_failure(primary, "lane lock close"):
                    active_handle.close()


def _normalized_target_dir(path: str | Path) -> str:
    if not str(path).strip():
        raise ValueError("Cargo --target-dir requires a non-empty path")
    try:
        resolved = Path(path).expanduser().resolve(strict=False)
    except (OSError, RuntimeError, ValueError) as exc:
        raise ValueError(f"Cargo --target-dir {str(path)!r} is invalid: {exc}") from exc
    return os.path.normcase(str(resolved))


def _require_reserved_target_dir(candidate: str, target_dir: Path) -> None:
    if _normalized_target_dir(candidate) != _normalized_target_dir(target_dir):
        raise ValueError(
            f"Cargo --target-dir {candidate!r} does not match reserved lane "
            f"target {str(target_dir)!r}"
        )


def _cargo_build_dir_config(target_dir: Path, *, shell: str | None = None) -> str:
    path = target_dir.as_posix()
    if shell in {"cmd", "powershell"}:
        # Avoid double quotes that legacy PowerShell's native binder could
        # strip, or that would confuse cmd and CRT's different quoting rules.
        if "'''" in path or any(char in path for char in "\r\n"):
            raise ValueError("Cargo watch lane path cannot be represented safely for this shell")
        literal = f"'''{path}'''" if "'" in path else f"'{path}'"
    else:
        literal = json.dumps(path, ensure_ascii=False)
    return "build.build-dir=" + literal


def _cargo_watch_exec_with_target_dir(
    command: str, target_dir: Path, *, working_dir: Path | None = None, shell: str,
    pin_build_dir: bool = True,
) -> str:
    words = _cargo_watch_words(command, shell=shell)
    argv = [word[0] for word in words]
    if not argv or argv[0] not in CARGO_LANE_COMMANDS:
        raise ValueError("Unsupported Cargo watch exec command in a reserved lane")
    edits: list[tuple[int, int, Sequence[str]]] = []
    i = 1
    has_target = False
    while i < len(argv) and argv[i] != "--":
        arg = argv[i]
        if arg == "--config":
            if i + 1 >= len(argv) or argv[i + 1] == "--":
                raise ValueError("Cargo --config requires a value")
            i += 2
            continue
        if arg == "--target-dir" or arg.startswith("--target-dir="):
            end = i + (2 if arg == "--target-dir" else 1)
            if end > len(argv) or (arg == "--target-dir" and argv[i + 1] == "--"):
                raise ValueError("Cargo watch exec command has a malformed --target-dir option")
            value = argv[i + 1] if arg == "--target-dir" else arg.partition("=")[2]
            if not value.strip():
                raise ValueError("Cargo --target-dir requires a non-empty path")
            _require_reserved_target_dir(str((working_dir or Path.cwd()) / value), target_dir)
            edits.append((i, end, ("--target-dir", str(target_dir))))
            has_target = True
            i = end
            continue
        i += 1
    options = [] if has_target else ["--target-dir", str(target_dir)]
    if pin_build_dir:
        options += ["--config", _cargo_build_dir_config(target_dir, shell=shell)]
    if options:
        edits.append((i, i, options))
    return _cargo_watch_arg_edits(command, words, edits, shell=shell)


def _cargo_global_values(command: Sequence[str], start: int, end: int) -> Iterator[tuple[str, str]]:
    index = start
    while index < end:
        parsed = _cargo_global_option(command, index, {"--color", "--config", "-C", "-Z"})
        if parsed is None:
            index += 1
        else:
            option, value, consumed = parsed
            yield option, value
            index += consumed


def _cargo_target_dir_is_present(
    command: list[str],
    *,
    start_index: int,
    target_dir: Path,
    working_dir: Path,
) -> bool:
    present = False
    index = start_index
    while index < len(command):
        argument = command[index]
        if argument == "--":
            break
        if argument == "--config":
            if index + 1 >= len(command) or command[index + 1] == "--":
                raise ValueError("Cargo --config requires a value")
            index += 2
            continue
        if argument == "--target-dir":
            if index + 1 >= len(command) or command[index + 1] == "--":
                raise ValueError("Cargo --target-dir requires a path value")
            value = command[index + 1]
            if not value.strip():
                raise ValueError("Cargo --target-dir requires a non-empty path")
            _require_reserved_target_dir(str(working_dir / value), target_dir)
            command[index + 1] = str(target_dir)
            present = True
            index += 2
            continue
        if argument.startswith("--target-dir="):
            value = argument.removeprefix("--target-dir=")
            if not value.strip():
                raise ValueError("Cargo --target-dir requires a non-empty path")
            _require_reserved_target_dir(str(working_dir / value), target_dir)
            command[index] = f"--target-dir={target_dir}"
            present = True
        index += 1
    return present


CARGO_LANE_COMMANDS = CARGO_COMPILING_COMMANDS | {"clean"}
CARGO_NON_BUILD_COMMANDS = frozenset({
    "add", "remove", "rm", "fetch", "fmt", "generate-lockfile", "locate-project",
    "login", "logout", "metadata", "new", "init", "owner", "search", "tree", "update",
    "vendor", "verify-project", "version", "help", "report", "read-manifest", "uninstall", "info",
})


def _cargo_command_with_target_dir(
    command: Sequence[str], target_dir: Path, *, working_dir: Path | None = None,
    pin_build_dir: bool = True,
) -> list[str]:
    result = list(command)
    cargo_index = _cargo_program_index(result)
    if cargo_index is None:
        return result
    if cargo_index:
        return result[:cargo_index] + _cargo_command_with_target_dir(
            result[cargo_index:], target_dir, working_dir=working_dir, pin_build_dir=pin_build_dir,
        )
    subcommand_index = _cargo_subcommand_index(result)
    if subcommand_index is None:
        return result
    subcommand = result[subcommand_index]
    working_dir = working_dir or Path.cwd()
    for option, value in _cargo_global_values(result, 1, subcommand_index):
        if option == "-C":
            working_dir /= value
    if subcommand == "nextest":
        index = _cargo_subcommand_index(
            result, start_index=subcommand_index + 1,
            global_options_with_values=NEXTEST_GLOBAL_OPTIONS_WITH_VALUES | {"--config"},
        )
        if index is None:
            return result
        if result[index] not in CARGO_NEXTEST_COMMANDS:
            if result[index] in {"help", "show-config", "self"}:
                return result
            raise ValueError("Unsupported Cargo nextest command in a reserved lane")
    elif subcommand == "watch":
        execs, insertion, watch_dir, shell = _cargo_watch_execs(
            result, subcommand_index, working_dir=working_dir,
        )
        if not execs:
            result[insertion:insertion] = ["-x", "check"]
            execs = [(insertion + 1, "", "check")]
        for exec_index, prefix, exec_command in execs:
            result[exec_index] = prefix + _cargo_watch_exec_with_target_dir(
                exec_command, target_dir, working_dir=watch_dir, shell=shell,
                pin_build_dir=pin_build_dir,
            )
        return result
    elif subcommand in CARGO_NON_BUILD_COMMANDS:
        return result
    elif subcommand not in CARGO_LANE_COMMANDS:
        raise ValueError(
            f"Unsupported Cargo command {subcommand!r} in a reserved lane; use an explicit build command"
        )
    else:
        index = subcommand_index
    target_arg = str(target_dir)
    if not _cargo_target_dir_is_present(
        result, start_index=index + 1, target_dir=target_dir, working_dir=working_dir,
    ):
        result[index + 1:index + 1] = ["--target-dir", target_arg]
    if pin_build_dir:
        # Native --config scopes this to the top-level Cargo invocation. An
        # exported pin would make nested Cargo wait on its parent's lock.
        # Place it last: Cargo merges --config values in argument order.
        separator = result.index("--") if "--" in result else len(result)
        result[separator:separator] = ["--config", _cargo_build_dir_config(target_dir)]
    return result


def _guard_cargo_checkout_cwd(command: Sequence[str], repo_root: Path) -> None:
    """Reject the common wrong-root invocation before waiting for a build lane.

    Do not relocate the command: relative arguments and Cargo configuration must
    keep their caller-selected meaning. Plugins and explicit path overrides stay
    under Cargo's control rather than emulating their argument parsers here.
    """
    index = _cargo_launch_subcommand(command)
    if index is None or command[index] not in {
        "build",
        "b",
        "check",
        "c",
        "test",
        "t",
        "bench",
        "run",
        "r",
        "clippy",
        "doc",
        "d",
        "rustc",
        "rustdoc",
        "fix",
    }:
        return
    options = command[: command.index("--")] if "--" in command else command
    if any(
        arg in {"--help", "-h", "--manifest-path"}
        or arg.startswith(("--manifest-path=", "-C"))
        for arg in options
    ):
        return
    cwd = Path.cwd()
    if cwd != repo_root.resolve() or not (cwd / "codex-rs" / "Cargo.toml").is_file():
        return
    if any((directory / "Cargo.toml").is_file() for directory in (cwd, *cwd.parents)):
        return
    raise ValueError(
        "Cargo working directory is the checkout root; run from codex-rs "
        "to use its pinned toolchain and .cargo configuration. "
        "--manifest-path alone does not select codex-rs's pinned toolchain "
        "or .cargo configuration. No build lane was reserved."
    )
















def maintain_cargo_lanes(repo_root: Path, lane_root: Path) -> None:
    """Apply age/warm-lane cleanup; recursive byte accounting is opt-in."""

    def setting(name: str, default: int, minimum: int = 0) -> int:
        try:
            value = int(os.environ.get(name, str(default)))
        except ValueError:
            return default
        return value if value >= minimum else default

    previous_root = os.environ.get("CODEX_CARGO_LANES_ROOT")
    lane_root = validate_cargo_lanes_root(
        repo_root, env={**os.environ, "CODEX_CARGO_LANES_ROOT": str(lane_root)},
    )
    _validate_lane_marker(lane_root / CARGO_LANES_ROOT_MARKER)
    gc_handle = None
    try:
        stamp = lane_root / ".gc-stamp"
        interval = setting("CODEX_CARGO_LANE_GC_INTERVAL_HOURS", 1) * 3600
        if stamp.exists() and time.time() - stamp.stat().st_mtime < interval:
            return
        gc_handle = _try_acquire_binary_file_lock(lane_root / ".lane-gc.lock")
        if gc_handle is None:
            return
        # Another command may have completed maintenance since the first check.
        if stamp.exists() and time.time() - stamp.stat().st_mtime < interval:
            return
        retry_stamp = lane_root / ".gc-retry"
        if retry_stamp.exists() and time.time() - retry_stamp.stat().st_mtime < 60:
            return
        os.environ["CODEX_CARGO_LANES_ROOT"] = str(lane_root)
        prune_stale_lanes(
            repo_root=repo_root,
            # Automatic maintenance keeps two by default. The existing
            # environment override still applies to both policies if set.
            keep_warm_per_base=setting("CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE", 2, 1),
            max_age_days=setting("CODEX_CARGO_LANE_MAX_AGE_DAYS", 7, 1),
            max_lane_bytes=setting("CODEX_CARGO_LANE_MAX_LANE_BYTES", 0) or None,
            max_total_lane_bytes=setting("CODEX_CARGO_LANE_MAX_TOTAL_BYTES", 0) or None,
            max_total_target_bytes=setting("CODEX_CARGO_TARGET_MAX_TOTAL_BYTES", 0)
            or None,
        )
        stamp.write_text(f"{time.time()}\n", encoding="utf-8")
        retry_stamp.unlink(missing_ok=True)
    except (OSError, RuntimeError, ValueError) as exc:
        if gc_handle is not None:
            try:
                (lane_root / ".gc-retry").touch()
            except OSError:
                pass
        print(f"warning: Cargo lane pruning failed: {exc}", file=sys.stderr)
    finally:
        if gc_handle is not None:
            try:
                _release_binary_file_lock(gc_handle)
            finally:
                gc_handle.close()
        if previous_root is None:
            os.environ.pop("CODEX_CARGO_LANES_ROOT", None)
        else:
            os.environ["CODEX_CARGO_LANES_ROOT"] = previous_root


def _maintenance_launch_lease(lane_root: Path, *, release: str | None = None) -> str | bool | None:
    """Nonblocking generation claim; orphaned startup leases expire after 60s."""
    guard = _try_acquire_binary_file_lock(lane_root / ".maintenance-launch.lock")
    if guard is None:
        return None
    try:
        path = lane_root / ".maintenance-launch.json"
        try:
            current = json.loads(path.read_text(encoding="utf-8"))
            if not (
                isinstance(current, dict)
                and isinstance(current.get("generation"), str)
                and current["generation"]
                and type(current.get("expires_at")) in (int, float)
                and math.isfinite(current["expires_at"])
            ):
                raise ValueError("invalid maintenance startup lease")
        except FileNotFoundError:
            current = None
        except (ValueError, OSError):
            # A launcher can die during its guarded write. Never retain a
            # malformed permanent marker; reclaim only after the startup bound.
            if time.time() - path.stat().st_mtime < 60:
                return None
            current = None
        if release is not None:
            if current is not None and current.get("generation") == release:
                path.unlink()
                return True
            return False
        if _binary_file_lock_is_busy(lane_root / ".cargo-lane-trash-cleanup.lock"):
            return None
        if current is not None and float(current.get("expires_at", 0)) > time.time():
            return None
        generation = str(uuid.uuid4())
        path.write_text(json.dumps({"generation": generation, "launcher_pid": os.getpid(), "expires_at": time.time() + 60}), encoding="utf-8")
        return generation
    finally:
        _release_binary_file_lock(guard)
        guard.close()


def request_cargo_lane_maintenance(repo_root: Path, lane_root: Path) -> None:
    """Request the shared worker; only explicit administration waits for pruning."""
    if os.environ.get("CODEX_CARGO_LANE_DISABLE_BACKGROUND_DELETE") == "1":
        return
    try:
        interval = (
            max(0, int(os.environ.get("CODEX_CARGO_LANE_GC_INTERVAL_HOURS", "1")))
            * 3600
        )
    except ValueError:
        interval = 3600
    stamp, retry = lane_root / ".gc-stamp", lane_root / ".gc-retry"
    due = not stamp.exists() or time.time() - stamp.stat().st_mtime >= interval
    due &= not retry.exists() or time.time() - retry.stat().st_mtime >= 60
    if not due:
        # Use the worker's admission mtime for a bounded trash-only retry.
        # The GC interval and GC failure backoff remain independent.
        started = lane_root / ".cargo-lane-trash-cleanup.lock"
        try:
            if time.time() - started.stat().st_mtime < 60:
                return
        except FileNotFoundError:
            pass
        if not any(
            LANE_TRASH_RE.search(path.name) and path.is_dir()
            for path in lane_root.glob("*.trash-*")
        ):
            return
    shell = shutil.which("powershell") or shutil.which("pwsh")
    if shell is None:
        print("warning: Cargo maintenance worker requires PowerShell", file=sys.stderr)
        return
    worker = repo_root / "scripts" / "build" / "cargo-lane-trash-cleanup.ps1"
    if not worker.is_file():
        print(
            f"warning: Cargo maintenance worker is missing: {worker}", file=sys.stderr
        )
        return
    command = [
        shell,
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(repo_root / "scripts" / "build" / "cargo-lane-trash-cleanup.ps1"),
        "-LanesRoot",
        str(lane_root),
    ]
    if due:
        command.append("-Prune")
    generation = _maintenance_launch_lease(lane_root)
    if not isinstance(generation, str):
        return
    command.extend(["-LaunchToken", generation])
    # The worker logs its own failures after acquiring ownership. Opening its
    # log here conflicts with PowerShell's append handle on Windows.
    try:
        child = subprocess.Popen(
            command,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            close_fds=True,
        )
    except OSError:
        _maintenance_launch_lease(lane_root, release=generation)
        raise
    # Reap asynchronously if this launcher stays alive; never await pruning.
    import threading

    def reap() -> None:
        child.wait()
        _maintenance_launch_lease(lane_root, release=generation)
    threading.Thread(target=reap, daemon=True).start()


def _lane_cache_affinity(previous: object, requested: Mapping[str, object]) -> int:
    """Exact context, reusable dependency cache, or unqualified (lower is better).

    Package selection changes the unit graph, not Cargo's authority to decide
    which dependency units are fresh. Never use this for binary admission.
    """
    if previous == requested:
        return 0
    if (not isinstance(previous, dict) or not requested.get("selectedManifest")
            or requested.get("reuseGaps") or previous.get("reuseGaps")):
        return 2
    ignored = {"packages"}
    # At a mirror lane the actual cwd is private to the lane. Keep the
    # original root in provenance, but do not treat it as a compiler path.
    if requested.get("mirrorIdentity") and requested["mirrorIdentity"] == previous.get("mirrorIdentity"):
        ignored.add("sourceRoot")
    return 1 if ({k: v for k, v in previous.items() if k not in ignored}
                 == {k: v for k, v in requested.items() if k not in ignored}) else 2


def _read_lane_build_context(target_dir: Path) -> object:
    try:
        return json.loads(
            (target_dir / ".lane-build-context.json").read_text(encoding="utf-8")
        )
    except (OSError, ValueError):
        return None


def cargo_build_context(
    repo_root: Path, command: Sequence[str], env: Mapping[str, str]
) -> dict[str, object]:
    """Rank recorded build settings, never replace Cargo's freshness checks."""
    settings = {
        key: value
        for key, value in env.items()
        if key
        in {
            "RUSTC",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_INCREMENTAL",
            "CARGO_BUILD_TARGET",
            "CARGO_HOME",
            "RUSTUP_HOME",
        }
        or key.startswith(("CARGO_PROFILE_", "CARGO_BUILD_RUST"))
        or (key.startswith("CARGO_TARGET_") and key.endswith(("_LINKER", "_RUSTFLAGS")))
    }
    tools = {}
    for name in ("cargo", "rustc"):
        path = shutil.which(env.get(name.upper(), name), path=env.get("PATH"))
        if path:
            resolved = Path(path).resolve()
            try:
                observation = resolved.stat()
                tools[name] = [
                    str(resolved),
                    observation.st_size,
                    observation.st_mtime_ns,
                ]
            except OSError:
                tools[name] = [str(resolved)]
    configs = {}
    options = []
    config_overrides = []
    selected_manifest = None
    working_dir = Path.cwd()
    offset = _cargo_launch_offset(command)
    cargo_index = _cargo_launch_subcommand(command)
    nextest = cargo_index is not None and command[cargo_index] == "nextest"
    options.extend(_cargo_profile_options(command))
    start = 0
    if offset is not None and cargo_index is not None:
        start = cargo_index + 1
        for option, value in _cargo_global_values(command, offset + 1, cargo_index):
            if option == "-C":
                working_dir /= value
            elif option == "--config":
                config_overrides.append(value)
        if offset:
            options.extend(command[:offset])
        if len(command) > offset + 1 and command[offset + 1].startswith("+"):
            options.append(command[offset + 1])
    tokens = iter(command[start:])
    for token in tokens:
        if token == "--":
            break
        if token == "-C":
            working_dir /= next(tokens, "")
        elif token.startswith("-C"):
            working_dir /= token[2:]
        elif token == "--manifest-path":
            selected_manifest = next(tokens, "")
        elif token.startswith("--manifest-path="):
            selected_manifest = token.split("=", 1)[1]
        elif token == "--config":
            config_overrides.append(next(tokens, ""))
        elif token.startswith("--config="):
            config_overrides.append(token.split("=", 1)[1])
        elif nextest and token in ("--profile", "-P"):
            next(tokens, "")
        elif nextest and token.startswith("--profile="):
            continue
        elif token in ("--cargo-profile", "--profile"):
            next(tokens, "")
        elif token.startswith(("--cargo-profile=", "--profile=")):
            continue
        elif token in ("--target", "--features", "-F"):
            options.extend(["--features" if token == "-F" else token, next(tokens, "")])
        elif token.startswith(("--target=", "--features=")):
            options.extend(token.split("=", 1))
        elif token in (
            "--all-features",
            "--no-default-features",
        ) or token.startswith("+"):
            options.append(token)
    working_dir = working_dir.resolve()
    root = repo_root.resolve()

    def context_path(path: Path) -> str:
        resolved = path.resolve()
        return resolved.relative_to(root).as_posix() if resolved.is_relative_to(root) else str(resolved)

    if selected_manifest is not None:
        manifest = (working_dir / selected_manifest).resolve()
    else:
        manifest = next(
            (directory / "Cargo.toml" for directory in (working_dir, *working_dir.parents)
             if (directory / "Cargo.toml").is_file()),
            None,
        )
    cargo_home = cargo_home_path(env, working_dir)
    discovered = _effective_cargo_configs(working_dir, cargo_home)
    for start in {Path.cwd(), working_dir}:
        discovered.extend(
            directory / name for directory in (start, *start.parents)
            for name in ("rust-toolchain", "rust-toolchain.toml")
        )
    config_paths = set(discovered)

    def capture_config(path: Path, parents: frozenset[Path] = frozenset()) -> None:
        # Relative includes are interpreted at the spelling of the including file.
        # Retain both spellings if the same file is reached through distinct aliases.
        key = (path.relative_to(root).as_posix() if path.is_relative_to(root) else str(path))
        identity = path.resolve()
        if key in configs or identity in parents:
            return
        try:
            raw = path.read_bytes()
        except OSError:
            configs[key] = None
            return
        configs[key] = hashlib.sha256(raw).hexdigest()
        if path.name in {"rust-toolchain", "rust-toolchain.toml"} and path in config_paths:
            return
        try:
            include = tomllib.loads(raw.decode("utf-8-sig")).get("include", [])
        except (UnicodeError, ValueError):
            return  # Even unrecognized syntax is still bound by the raw digest.
        if isinstance(include, str):
            include = [include]
        if isinstance(include, list):
            for entry in include:
                spelling = entry.get("path") if isinstance(entry, dict) else entry
                if isinstance(spelling, str):
                    capture_config(Path(os.path.abspath(path.parent / spelling)), parents | {identity})

    for path in sorted(config_paths):
        if path.is_file():
            capture_config(path)
    for value in config_overrides:
        options.extend(["--config", value])
        if "=" not in value:
            capture_config(Path(os.path.abspath(working_dir / value)))
    return {
        "version": 3,
        "sourceRoot": os.path.normcase(os.path.abspath(repo_root)),
        "workingDirectory": context_path(working_dir),
        "selectedManifest": context_path(manifest) if manifest is not None else None,
        "environment": settings,
        "tools": tools,
        "configs": configs,
        "packages": sorted(cargo_package_specs(command)),
        "options": options,
    }


# Sealed snapshots share one warm lane through a content-synced mirror. Only
# content-changed files are rewritten, after the lane's last build ended, so
# Cargo's mtime freshness stays sound across snapshots whatever their mtimes.
SOURCE_MIRROR_MODES = ("auto", "always", "never")
SOURCE_MIRRORS_ROOT_ENV = "CODEX_CARGO_LANE_SOURCE_MIRRORS_ROOT"
SOURCE_MIRROR_SUBCOMMANDS = frozenset({"build", "b", "check", "c", "rustc", "clippy", "doc", "d"})
# Compiled inputs: codex-rs and its vendored path dependencies, plus root-level
# toolchain/configuration that rustup and Cargo discover from the build cwd.
SOURCE_TREE_DIRS = ("codex-rs", "third_party", ".cargo")
SOURCE_TREE_FILES = ("rust-toolchain", "rust-toolchain.toml")
SOURCE_WORKSPACE_FILES = ("Cargo.toml", "Cargo.lock")
SOURCE_CLOSURE_VERSION = 1
SOURCE_TREE_SKIP_DIRS = frozenset({".git", "node_modules", "__pycache__"})
BUNDLE_RECEIPT_NAME = "build-receipt.json"
BUNDLE_RECEIPT_VERSION = 1
FREEZE_MESSAGE_FORMAT = "--message-format=json-render-diagnostics"


def source_mirrors_root(env: Mapping[str, str] = os.environ) -> Path:
    raw = env.get(SOURCE_MIRRORS_ROOT_ENV, "").strip()
    if raw:
        return Path(raw).expanduser().absolute()
    base = env.get("LOCALAPPDATA", "").strip()
    return ((Path(base) if base else Path.home() / ".cache") / "codex-kd" / "lane-sources").absolute()


def _internal_source_link(root: Path, path: Path) -> Path:
    """Materialize only a direct file symlink to a root-owned regular file."""
    observation = os.lstat(path)
    if not stat.S_ISLNK(observation.st_mode):
        raise ValueError(f"source reparse point is not a file symlink: {path}")
    link = Path(os.readlink(path))
    if link.is_absolute() or link.drive:
        raise ValueError(f"source link must be relative: {path}")
    root = root.absolute()
    target = Path(os.path.abspath(path.parent / link))
    try:
        parts = target.relative_to(root).parts
    except ValueError as error:
        raise ValueError(f"source link escapes its root: {path}") from error
    current = root
    for part in ("", *parts):
        current = current / part
        state = os.lstat(current)
        if _observation_is_indirect(state):
            raise ValueError(f"source link target has an indirect ancestor: {current}")
    if not stat.S_ISREG(state.st_mode):
        raise ValueError(f"source link target is not a regular file: {path}")
    current_observation = os.lstat(path)
    stable_fields = ("st_dev", "st_ino", "st_mode", "st_size", "st_mtime_ns", "st_ctime_ns")
    if any(getattr(current_observation, field) != getattr(observation, field) for field in stable_fields):
        raise ValueError(f"source link changed during admission: {path}")
    return target


def _cargo_dependency_paths(document: Mapping[str, object]) -> Iterator[str]:
    def tables(value: object) -> Iterator[Mapping[str, object]]:
        if not isinstance(value, dict):
            return
        for name in (
            "dependencies", "build-dependencies", "dev-dependencies",
            "build_dependencies", "dev_dependencies", "replace",
        ):
            table = value.get(name)
            if isinstance(table, dict):
                yield table

    groups = list(tables(document))
    groups.extend(tables(document.get("workspace")))
    targets = document.get("target")
    if isinstance(targets, dict):
        for target in targets.values():
            groups.extend(tables(target))
    patches = document.get("patch")
    if isinstance(patches, dict):
        groups.extend(table for table in patches.values() if isinstance(table, dict))
    for group in groups:
        for dependency in group.values():
            if isinstance(dependency, dict) and isinstance(path := dependency.get("path"), str):
                yield path


def _cargo_source_layout(
    root: Path, selected_manifest: object,
) -> tuple[dict[Path, dict], Path | None, list[str]]:
    """Inventory reachable manifests; never interpret unrelated fixture manifests."""
    pending: list[Path] = []
    queued: set[Path] = set()
    documents: dict[Path, dict] = {}
    gaps: list[str] = []
    reads: dict[Path, dict] = {}

    def read(path: Path) -> dict:
        if path not in reads:
            try:
                reads[path] = tomllib.loads(path.read_text(encoding="utf-8"))
            except (OSError, UnicodeError, ValueError) as error:
                gaps.append(f"cannot read Cargo manifest {path}: {error}")
                reads[path] = {}
        return reads[path]

    def add(path: Path, owner: Path) -> None:
        absolute = Path(os.path.abspath(path))
        if (not absolute.is_relative_to(root)
                or any(part in SOURCE_TREE_SKIP_DIRS for part in absolute.relative_to(root).parts)):
            gaps.append(f"{owner}: Cargo input is outside the captured source: {path}")
            return
        if absolute in queued:
            return
        # Do not inspect a linked dependency or an indirect ancestor. The
        # source copier checks its own link policy separately.
        current = root
        for part in absolute.relative_to(root).parts:
            current /= part
            observation = _lane_path_observation(current)
            if observation is None:
                gaps.append(f"{owner}: Cargo manifest is missing: {absolute}")
                return
            if _observation_is_indirect(observation):
                gaps.append(f"{owner}: indirect Cargo manifest path: {current}")
                return
        queued.add(absolute)
        pending.append(absolute)

    if isinstance(selected_manifest, str):
        selected = Path(os.path.abspath(root / selected_manifest))
    else:
        selected = next((path for path in (root / "Cargo.toml", root / "codex-rs" / "Cargo.toml")
                         if path.is_file()), None)
    if selected is None:
        return documents, None, ["no selected Cargo manifest"]
    add(selected, selected)
    workspace = selected
    for origin in pending[:]:
        explicit = read(origin).get("package", {})
        explicit = explicit.get("workspace") if isinstance(explicit, dict) else None
        if isinstance(explicit, str):
            workspace = Path(os.path.abspath(origin.parent / explicit / "Cargo.toml"))
            if Path(explicit).anchor:
                gaps.append(f"{origin}: absolute Cargo workspace path: {explicit}")
        else:
            # Cargo finds a virtual or owning workspace above its selected
            # package. A nearer non-workspace manifest is not a workspace.
            for parent in (origin.parent, *origin.parent.parents):
                candidate = parent / "Cargo.toml"
                if candidate.is_file() and "workspace" in read(candidate):
                    workspace = candidate
                    break
        if workspace != origin:
            add(workspace, origin)
            # Membership matching has Cargo-specific implicit members and
            # exclusions. Retain workspace/member provenance, but leave
            # exact input qualification to Cargo for these layouts.
            gaps.append(f"{origin}: selected package has a parent Cargo workspace")
    while pending:
        path = pending.pop()
        if path in documents:
            continue
        document = documents[path] = read(path)
        workspace_table = document.get("workspace")
        if isinstance(workspace_table, dict):
            if workspace_table.get("members") or workspace_table.get("exclude"):
                gaps.append(f"{path}: Cargo workspace member selection is not authenticated")
            patterns = workspace_table.get("members", ())
            if not isinstance(patterns, (list, tuple)):
                gaps.append(f"{path}: invalid Cargo workspace members")
                continue
            for pattern in patterns:
                if not isinstance(pattern, str) or Path(pattern).anchor or ".." in Path(pattern).parts:
                    continue
                try:
                    for member in path.parent.glob(pattern):
                        if member.is_dir():
                            add(member / "Cargo.toml", path)
                except (OSError, ValueError, NotImplementedError):
                    gaps.append(f"{path}: cannot inventory workspace members: {pattern}")
        for spelling in _cargo_dependency_paths(document):
            if Path(spelling).anchor:
                gaps.append(f"{path}: absolute Cargo dependency path: {spelling}")
            add(path.parent / spelling / "Cargo.toml", path)
    return documents, workspace, gaps



def source_tree_files(
    root: Path, *, materialize_internal_file_links: bool = False,
    _layout: tuple[dict[Path, dict], Path | None, list[str]] | None = None,
) -> dict[str, Path]:
    """Inventory source files and the selected Cargo manifest/dependency trees."""
    root = Path(os.path.abspath(root))
    files: dict[str, Path] = {}
    pending: list[Path] = []
    scanned: set[str] = set()
    documents, _, _ = _layout if _layout is not None else _cargo_source_layout(root, None)

    def add_file(logical: Path, physical: Path) -> None:
        files[logical.relative_to(root).as_posix()] = physical

    def add_root_file(path: Path) -> None:
        observation = _lane_path_observation(path)
        if observation is not None:
            if _observation_is_indirect(observation):
                if not materialize_internal_file_links:
                    raise ValueError(f"source tree contains a link or junction: {path}")
                add_file(path, _internal_source_link(root, path))
            elif stat.S_ISREG(observation.st_mode):
                add_file(path, path)

    for name in (*SOURCE_TREE_FILES, *SOURCE_WORKSPACE_FILES):
        add_root_file(root / name)
    # Cargo includes this file from codex-rs/.cargo/config.toml.
    shared = root / "scripts/build/cargo-config.toml"
    for parent in (shared.parent.parent, shared.parent):
        if (observed := _lane_path_observation(parent)) is None:
            break
        if _observation_is_indirect(observed):
            raise ValueError(f"source tree contains a link or junction: {parent}")
        if not stat.S_ISDIR(observed.st_mode):
            break
    else:
        add_root_file(shared)
    for name in SOURCE_TREE_DIRS:
        path = root / name
        observation = _lane_path_observation(path)
        if observation is not None:
            if _observation_is_indirect(observation):
                raise ValueError(f"source tree contains a link or junction: {path}")
            if stat.S_ISDIR(observation.st_mode):
                pending.append(path)
    for manifest in documents:
        add_root_file(manifest)
        add_root_file(manifest.with_name("Cargo.lock"))
        if manifest.parent != root:
            pending.append(manifest.parent)
        else:
            # A root package must not copy unrelated checkout/build caches.
            # Relocation is refused unless its selected source layout is known.
            for name in ("src", "examples", "benches", "tests"):
                child = root / name
                observation = _lane_path_observation(child)
                if observation is not None:
                    if _observation_is_indirect(observation):
                        raise ValueError(f"source tree contains a link or junction: {child}")
                    if stat.S_ISDIR(observation.st_mode):
                        pending.append(child)
            add_root_file(root / "build.rs")
    # Carry each directory's relative name down the walk. Deriving it per entry
    # with Path.relative_to was most of the cost of a 57,730-file inventory.
    stack = [(path, path.relative_to(root).as_posix()) for path in pending]
    while stack:
        directory, base = stack.pop()
        identity = source_root_identity(directory)
        if identity in scanned:
            continue
        scanned.add(identity)
        prefix = "" if base == "." else base + "/"
        with os.scandir(directory) as entries:
            for entry in entries:
                relative = prefix + entry.name
                observation = entry.stat(follow_symlinks=False)
                if _observation_is_indirect(observation):
                    path = Path(entry.path)
                    if materialize_internal_file_links:
                        add_file(path, _internal_source_link(root, path))
                        continue
                    raise ValueError(f"source tree contains a link or junction: {path}")
                if stat.S_ISDIR(observation.st_mode):
                    if not (
                        entry.name in SOURCE_TREE_SKIP_DIRS
                        or relative.casefold() in ("target", "codex-rs/target")
                        or os.path.isfile(os.path.join(entry.path, "CACHEDIR.TAG"))
                    ):
                        stack.append((Path(entry.path), relative))
                elif stat.S_ISREG(observation.st_mode):
                    files[relative] = Path(entry.path)
    return files



class _SourceManifest:
    """Order-independent digest of captured bytes and effective POSIX modes."""

    def __init__(self) -> None:
        self.entries: dict[str, str] = {}
        self.modes: dict[str, int] = {}
        self.bytes = 0
        self.gaps: list[str] = []
        self.workspace: Path | None = None
        self._sha256: str | None = None

    def add(self, relative: str, data: bytes, mode: int = 0) -> None:
        self._sha256 = None
        self.entries[relative] = hashlib.sha256(data).hexdigest()
        if os.name != "nt":
            self.modes[relative] = stat.S_IMODE(mode) & 0o777
        self.bytes += len(data)

    def add_digest(self, relative: str, digest: str, size: int, mode: int = 0) -> None:
        self._sha256 = None
        self.entries[relative] = digest
        if os.name != "nt":
            self.modes[relative] = stat.S_IMODE(mode) & 0o777
        self.bytes += size

    def summary(self) -> dict[str, object]:
        if self._sha256 is None:
            digest = hashlib.sha256()
            for relative in sorted(self.entries):
                digest.update(f"{relative}\0{self.entries[relative]}\n".encode("utf-8"))
                if relative in self.modes:
                    digest.update(f"mode:{self.modes[relative]:o}\n".encode("ascii"))
            self._sha256 = digest.hexdigest()
        return {"sha256": self._sha256, "files": len(self.entries), "bytes": self.bytes}


# Measured on the 57,730-file KD4 source set: one task per file is no faster
# than a plain loop, while 4 workers on 512-file batches halve the pass.
SOURCE_READ_WORKERS = 4
SOURCE_READ_BATCH = 512


def _read_source_bytes(path: Path) -> bytes | None:
    """One source file's bytes, or None when it is gone.

    Other sessions replace files in a shared checkout while it is captured.
    Retry a transient sharing violation, and treat a file that vanished after
    the inventory as removed, as the next inventory would.
    """
    for attempt in range(6):
        try:
            return path.read_bytes()
        except FileNotFoundError:
            return None
        except PermissionError:
            if attempt == 5:
                raise
            time.sleep(0.02 * (attempt + 1))
    return None


def _source_file_mode(path: Path) -> int:
    try:
        return path.stat().st_mode if os.name != "nt" else 0
    except FileNotFoundError:
        return 0


def _hashed_source_files(
    files: Mapping[str, Path], relocation_check: Callable[[str, bytes | None], str | None] | None,
) -> Iterator[tuple[str, str | None, int, int, str | None]]:
    """Hash and check the same captured bytes, in inventory order."""
    def observe(batch: Sequence[tuple[str, Path]]) -> list[tuple[str, str | None, int, int, str | None]]:
        rows = []
        for relative, path in batch:
            data = _read_source_bytes(path)
            gap = relocation_check(relative, data) if relocation_check is not None else None
            if data is not None:
                rows.append((relative, hashlib.sha256(data).hexdigest(), len(data), _source_file_mode(path), gap))
            elif gap is not None:
                rows.append((relative, None, 0, 0, gap))
        return rows

    yield from _map_source_batches(observe, list(files.items()))


def _map_source_batches(work: Callable[[Sequence], list], items: Sequence) -> Iterator:
    """Results of `work` over batches of `items`, flattened in item order."""
    batches = [items[start:start + SOURCE_READ_BATCH] for start in range(0, len(items), SOURCE_READ_BATCH)]
    with ThreadPoolExecutor(max_workers=SOURCE_READ_WORKERS) as pool:
        for rows in pool.map(work, batches):
            yield from rows


def _root_package_relocation_checks(
    root: Path, document: dict, files: Mapping[str, Path],
) -> tuple[str | None, Callable[[str, bytes | None], str | None] | None]:
    """Refuse root package inputs outside the intentionally narrow inventory."""
    package = document.get("package")
    if not isinstance(package, dict):
        return None, None
    declarations = [document.get("lib", {})]
    for kind in ("bin", "test", "example", "bench"):
        targets = document.get(kind, [])
        if not isinstance(targets, list):
            return f"root Cargo package has invalid {kind} target declarations", None
        declarations.extend(targets)
    paths = [target["path"] for target in declarations
             if isinstance(target, dict) and isinstance(target.get("path"), str)]
    if isinstance(package.get("build"), str):
        paths.append(package["build"])
    for spelling in paths:
        path = Path(os.path.abspath(root / spelling))
        if Path(spelling).anchor or not path.is_relative_to(root) or path.relative_to(root).as_posix() not in files:
            return f"root Cargo package has an uncaptured custom target: {spelling}", None
    # Nonliteral includes cannot be checked here. Also refuse escaped literals
    # instead of parsing Rust strings with different escaping rules.
    macro = re.compile(rb'\binclude(?:_str|_bytes)?\s*!\s*[({\[]\s*')
    literal = re.compile(rb'"([^"\\\r\n]+)"\s*,?\s*[)}\]]')
    root_sources = {"src", "tests", "examples", "benches"}

    def check(name: str, data: bytes | None) -> str | None:
        if not name.endswith(".rs") or (name not in paths and name != "build.rs" and name.split("/", 1)[0] not in root_sources):
            return None
        if data is None:
            return f"root Cargo package source disappeared during capture: {name}"
        for match in macro.finditer(data):
            arg = literal.match(data, match.end())
            if arg is not None:
                try:
                    spelling = arg[1].decode("utf-8")
                    target = Path(os.path.abspath(root / Path(name).parent / spelling))
                    if (not Path(spelling).anchor and target.is_relative_to(root)
                            and target.relative_to(root).as_posix() in files):
                        continue
                except (UnicodeError, ValueError, OSError):
                    pass
            return f"root Cargo package has an unauthenticated include: {name}"
        return None

    return None, check


def _source_manifest(
    root: Path, *, materialize_internal_file_links: bool = False, selected_manifest: object = None,
    qualify: bool = False, for_relocation: bool = False,
    _layout: tuple[dict[Path, dict], Path | None, list[str]] | None = None,
) -> _SourceManifest:
    root = Path(os.path.abspath(root))
    layout = _layout if _layout is not None else _cargo_source_layout(root, selected_manifest)
    documents, workspace, gaps = layout
    manifest = _SourceManifest()
    manifest.workspace = workspace
    manifest.gaps = _source_qualification_gaps(layout) if qualify else list(gaps)
    selected_rust_roots = {
        path.parent / name for path in documents for name in ("src", "examples", "tests", "benches")
    } if qualify and not manifest.gaps else set()
    files = source_tree_files(
        root, materialize_internal_file_links=materialize_internal_file_links, _layout=layout,
    )
    relocation_check = None
    relocation_gap = None
    if for_relocation:
        relocation_gap, relocation_check = _root_package_relocation_checks(
            root, documents.get(root / "Cargo.toml", {}), files,
        )
        if relocation_gap is not None:
            manifest.gaps.append(relocation_gap)
    if not selected_rust_roots:
        for relative, digest, size, mode, gap in _hashed_source_files(files, relocation_check):
            if digest is not None:
                manifest.add_digest(relative, digest, size, mode)
            if gap is not None and relocation_gap is None:
                relocation_gap = gap
                manifest.gaps.append(gap)
        return manifest
    relocation_gap_index = len(manifest.gaps)
    for relative, path in files.items():
        data = path.read_bytes()
        manifest.add(relative, data, path.stat().st_mode if os.name != "nt" else 0)
        if relocation_check is not None and relocation_gap is None:
            relocation_gap = relocation_check(relative, data)
            if relocation_gap is not None:
                manifest.gaps.insert(relocation_gap_index, relocation_gap)
        if not selected_rust_roots:
            continue
        logical = root / relative
        if logical in documents:
            # Qualify the same configuration recorded in the capture, not an
            # earlier parse from a different source generation.
            try:
                current_document = tomllib.loads(data.decode("utf-8"))
            except (ValueError, UnicodeError):
                current_document = None
            if current_document != documents[logical]:
                manifest.gaps.append(f"{logical}: Cargo manifest changed during source capture")
                selected_rust_roots.clear()
                continue
        if relative.endswith(".rs"):
            # Conservative lexical qualification, not dependency extraction.
            if (not selected_rust_roots.isdisjoint(logical.parents)
                    and re.search(rb"\b(?:include(?:_str|_bytes)?|(?:option_)?env|path|link|file|macro_rules)\b", data)):
                manifest.gaps.append(
                    f"{logical}: compile-time file, environment, or linker inputs are not authenticated"
                )
                selected_rust_roots.clear()
    return manifest



def _source_qualification_gaps(
    layout: tuple[dict[Path, dict], Path | None, list[str]],
) -> list[str]:
    documents, _, layout_gaps = layout
    gaps = list(layout_gaps)
    for path, document in documents.items():
        package = document.get("package", {})
        if not isinstance(package, dict):
            gaps.append(f"{path}: invalid package metadata")
            continue
        build = package.get("build", "build.rs")
        if build is True or (isinstance(build, str) and (path.parent / build).is_file()):
            gaps.append(f"{path}: build script inputs are not authenticated")
        for key in (
            "dependencies", "dev-dependencies", "build-dependencies",
            "dev_dependencies", "build_dependencies",
        ):
            dependencies = document.get(key, {})
            if dependencies:
                gaps.append(f"{path}: Cargo dependency resolution is not authenticated")
                break
        if any(key in document for key in ("target", "features", "patch", "replace")):
            gaps.append(f"{path}: conditional Cargo inputs are not authenticated")
        if any(document.get(name) for name in ("lib", "bin", "example", "test", "bench")) or package.get("links"):
            gaps.append(f"{path}: custom Cargo targets or native links are not authenticated")
    return gaps



def source_tree_manifest(root: Path, *, materialize_internal_file_links: bool = False) -> dict[str, object]:
    return _source_manifest(root, materialize_internal_file_links=materialize_internal_file_links).summary()


def _manifest_sha256(entries: Mapping[str, str]) -> str:
    manifest = _SourceManifest()
    manifest.entries = dict(entries)
    return str(manifest.summary()["sha256"])


def _posix_parents(relative: str) -> Iterator[str]:
    while "/" in relative:
        relative = relative.rsplit("/", 1)[0]
        yield relative


def sync_source_mirror(
    source_root: Path, mirror_root: Path, *, not_before_ns: int = 0,
    materialize_internal_file_links: bool = False, selected_manifest: object = None,
) -> dict[str, object]:
    """Make the mirror's compiled inputs equal the source's by content and mode.

    Unchanged files keep their mirror mtimes; changed files are rewritten after
    `not_before_ns` (the lane's last build end), so Cargo sees them as newer
    than every artifact compiled from earlier mirror content.
    """
    started = time.perf_counter()
    source_root = Path(os.path.abspath(source_root))
    mirror_root = Path(os.path.abspath(mirror_root))
    source = source_tree_files(source_root, materialize_internal_file_links=materialize_internal_file_links,
                               _layout=_cargo_source_layout(source_root, selected_manifest))
    mirror_root.mkdir(parents=True, exist_ok=True)
    if is_indirect_directory(mirror_root):
        raise ValueError(f"source mirror is a link or junction: {mirror_root}")
    existing = source_tree_files(mirror_root, _layout=_cargo_source_layout(mirror_root, selected_manifest))
    removed = 0
    for relative in sorted(existing.keys() - source.keys()):
        existing[relative].unlink()
        removed += 1
    source_dirs = {parent for relative in source for parent in _posix_parents(relative)}
    stale_dirs = {parent for relative in existing for parent in _posix_parents(relative)}
    for directory in sorted(stale_dirs - source_dirs, key=len, reverse=True):
        try:
            (mirror_root / directory).rmdir()
        except OSError:
            pass
    # The existing inventory only includes files; inspect incoming parents
    # even when they held no files in the previous generation.
    for relative in source_dirs:
        directory = mirror_root / relative
        state = _lane_path_observation(directory)
        if state is not None and (_observation_is_indirect(state) or not stat.S_ISDIR(state.st_mode)):
            raise ValueError(f"source mirror parent is not a direct directory: {directory}")
    manifest = _SourceManifest()
    floor_ns = not_before_ns + 1_000_000_000 if not_before_ns else 0

    def place(batch: Sequence[str]) -> list[tuple[str, str | None, int, int, bool]]:
        rows = []
        for relative in batch:
            target = mirror_root / relative
            # A content change can preserve both size and last-write time.
            # Compare the actual bytes before keeping the old mirror mtime.
            data = _read_source_bytes(source[relative])
            if data is None:
                rows.append((relative, None, 0, 0, False))
                continue
            mode = stat.S_IMODE(_source_file_mode(source[relative])) & 0o777
            digest = hashlib.sha256(data).hexdigest()
            current = _lane_path_observation(target)
            if current is not None:
                if _observation_is_indirect(current):
                    raise ValueError(f"source mirror destination is a link or junction: {target}")
                if stat.S_ISDIR(current.st_mode):
                    target.rmdir()  # Do not remove skipped or unknown contents.
                elif not stat.S_ISREG(current.st_mode):
                    raise ValueError(f"source mirror destination is not a regular file: {target}")
                elif (current.st_size == len(data) and target.read_bytes() == data
                      and (os.name == "nt" or stat.S_IMODE(current.st_mode) == mode)):
                    rows.append((relative, digest, len(data), mode, False))
                    continue
            target.parent.mkdir(parents=True, exist_ok=True)
            fd, spelling = tempfile.mkstemp(prefix=".lane-mirror-", dir=target.parent)
            temporary = Path(spelling)
            try:
                with os.fdopen(fd, "wb") as stream:
                    stream.write(data)
                if os.name != "nt":
                    temporary.chmod(mode)
                os.replace(temporary, target)
            finally:
                temporary.unlink(missing_ok=True)
            if time.time_ns() < floor_ns:
                os.utime(target, ns=(floor_ns, floor_ns))
            rows.append((relative, digest, len(data), mode, True))
        return rows

    written = 0
    for relative, digest, size, mode, wrote in _map_source_batches(place, sorted(source)):
        if digest is None:
            # Gone since the inventory: the mirror must not keep an older copy.
            if (mirror_root / relative).is_file():
                (mirror_root / relative).unlink()
                removed += 1
            continue
        manifest.add_digest(relative, digest, size, mode)
        written += wrote
    return {
        "root": str(mirror_root),
        **manifest.summary(),
        "written": written,
        "removed": removed,
        "syncMs": round((time.perf_counter() - started) * 1000, 1),
        "entries": manifest.entries,
        "manifest": manifest,
    }


def _cargo_configs_from(directory: Path) -> list[tuple[str, str]]:
    """Cargo/rustup discovery files in a directory and its ancestors, by content."""
    directory = Path(os.path.abspath(directory))
    found = []
    for current in (directory, *directory.parents):
        for name in (".cargo/config.toml", ".cargo/config", *SOURCE_TREE_FILES):
            path = current / name
            if path.is_file():
                origin = os.path.normcase(os.path.abspath(path)) if name.startswith(".cargo/") else name
                found.append((origin, hashlib.sha256(path.read_bytes()).hexdigest()))
    return found


def _source_mirror_ineligibility(command: Sequence[str], repo_root: Path) -> str | None:
    """Why a command cannot build from a relocated copy of its source root."""
    if not command or Path(command[0]).stem.lower() != "cargo":
        return "not a direct Cargo command"
    index = _cargo_subcommand_index(command)
    if index is None or command[index] not in SOURCE_MIRROR_SUBCOMMANDS:
        return "not a Cargo build/check command"
    for option, value in _cargo_global_values(command, 1, index):
        if option in {"-C", "-Z"}:
            return f"explicit Cargo path option {option}"
        if option == "--config" and "=" not in value:
            return "Cargo --config file"
    root = source_root_identity(repo_root.resolve())
    tokens = iter(command[1:])
    for token in tokens:
        if token in ("--manifest-path", "-C", "-Z") or token.startswith(
            ("--manifest-path=", "-C", "-Z", "--target-dir")
        ):
            return f"explicit Cargo path option {token.split('=', 1)[0]}"
        if token == "--config" or token.startswith("--config="):
            value = token.split("=", 1)[1] if "=" in token else next(tokens, "")
            if "=" not in value:
                return "Cargo --config file"
        if root in os.path.normcase(token):
            return "argument names the source root"
    cwd = source_root_identity(Path.cwd().resolve())
    if cwd != root and not cwd.startswith(root.rstrip(os.sep) + os.sep):
        return "working directory is outside the source root"
    return None


def _is_warm_lane_dir(path: Path) -> bool:
    def direct_directories(directory: Path) -> Iterator[Path]:
        if directory.is_dir() and not is_indirect_directory(directory):
            for child in directory.iterdir():
                if child.is_dir() and not is_indirect_directory(child):
                    yield child

    # Cargo places profiles directly in the lane for host builds and one
    # level down for explicit target builds. Require artifact layout evidence.
    return any(
        is_cargo_artifact_dir(entry)
        or any(is_cargo_artifact_dir(profile) for profile in direct_directories(entry))
        for entry in direct_directories(path)
    )


def _source_mirror_skip_reason(
    mode: str,
    *,
    command: Sequence[str],
    repo_root: Path,
    external: bool,
    mirrors_root: Path,
    source_lane: Path | None,
    freeze_requested: bool = False,
) -> str | None:
    """None when the build should use the shared mirror lanes, else why not."""
    # Other sessions edit a shared checkout while it builds. A bundle someone
    # will run and measure is therefore always built from a snapshot of it.
    shared = not external or (repo_root / ".git").exists()
    if mode == "never" and not (freeze_requested and shared):
        return "disabled by --source-mirror never"
    reason = _source_mirror_ineligibility(command, repo_root)
    # Explicit bundles need a stable build source even in a live checkout.
    # Reuse the existing mirror; ordinary in-place builds keep their warm lane.
    if reason is None and mode != "always" and not freeze_requested:
        if not external:
            reason = "owning checkout builds in place"
        elif (repo_root / ".git").exists():
            reason = "checkout with .git builds in place"
        elif source_lane is not None and _is_warm_lane_dir(source_lane):
            reason = "existing warm lane for this source root"
    # Mirrors are created below mirrors_root; the source's own root is copied.
    if reason is None and _cargo_configs_from(Path(os.path.abspath(repo_root)).parent) != _cargo_configs_from(mirrors_root):
        reason = "Cargo/rustup files above the source root differ from the mirror's"
    if reason is not None and mode == "always":
        raise ValueError(f"--source-mirror always: {reason}")
    return reason


def _mirror_state_path(mirrors_root: Path, target_dir: Path) -> Path:
    key = hashlib.sha256(source_root_identity(target_dir).encode("utf-8")).hexdigest()[:16]
    return mirrors_root / f"{key}.json"


def _mirror_slot_distance(mirrors_root: Path, wanted: Mapping[str, str]) -> Callable[[Path], float]:
    """Files whose content differs between a mirror slot's last sync and `wanted`.

    Picking the nearest free slot keeps alternating arms in their own warm slot.
    Slots without recorded entries rank last.
    """
    cache: dict[str, tuple[int, float]] = {}

    def distance(lane_dir: Path) -> float:
        state_path = _mirror_state_path(mirrors_root, lane_dir.resolve())
        try:
            stamp = state_path.stat().st_mtime_ns
        except OSError:
            return math.inf
        cached = cache.get(str(state_path))
        if cached is not None and cached[0] == stamp:
            return cached[1]
        try:
            entries = json.loads(state_path.read_text(encoding="utf-8")).get("entries")
        except (OSError, ValueError, AttributeError):
            entries = None
        value = (
            sum(1 for key in wanted.keys() | entries.keys() if wanted.get(key) != entries.get(key))
            if isinstance(entries, dict) and all(isinstance(digest, str) for digest in entries.values())
            else math.inf
        )
        cache[str(state_path)] = (stamp, value)
        return value

    return distance


def _cargo_launch_offset(command: Sequence[str]) -> int | None:
    return _cargo_program_index(command)


def _cargo_launch_subcommand(command: Sequence[str]) -> int | None:
    offset = _cargo_launch_offset(command)
    if offset is None:
        return None
    relative_index = _cargo_subcommand_index(command[offset:])
    return None if relative_index is None else offset + relative_index


def _cargo_command_with_message_format(
    command: Sequence[str], option: str = "--freeze-bundle", *, structured_diagnostics: bool = False,
) -> list[str]:
    result = list(command)
    options = result[: result.index("--")] if "--" in result else result
    if any(token == "--message-format" or token.startswith("--message-format=") for token in options):
        raise ValueError(f"{option} sets Cargo's --message-format; remove it from the command")
    index = _cargo_launch_subcommand(result)
    if index is None:
        raise ValueError(f"{option} requires a Cargo command")
    message_format = "--message-format=json" if structured_diagnostics else FREEZE_MESSAGE_FORMAT
    return [*result[: index + 1], message_format, *result[index + 1 :]]


CARGO_MESSAGE_RECORD_LIMIT = 4 * 1024 * 1024


def _cargo_message_records(stream, done: threading.Event | None = None, *, observe_bytes=None):
    """Yield bounded frames, leaving bytes after build-finished for the caller."""
    frame = bytearray()
    oversized = False
    while True:
        # See settlement before reading so the final read drains the producer.
        settled = done is None or done.is_set()
        data = stream.readline(64 * 1024)
        if data:
            if observe_bytes is not None:
                observe_bytes(data)
            if not oversized:
                if len(frame) + len(data) > CARGO_MESSAGE_RECORD_LIMIT:
                    oversized = True
                    frame.clear()
                else:
                    frame.extend(data)
            if not data.endswith(b"\n"):
                continue
            if oversized:
                yield None, "oversized"
                oversized = False
                continue
        elif not settled:
            done.wait(0.025)
            continue
        elif oversized:
            yield None, "oversized"
            return
        elif not frame:
            return
        try:
            message = json.loads(frame) if frame.startswith(b"{") else None
        except (ValueError, UnicodeError, RecursionError):
            message = None
        frame.clear()
        if not data:
            yield message, "unterminated"
            return
        if not isinstance(message, dict) or message.get("reason") not in (
            "compiler-message", "compiler-artifact", "build-script-executed", "build-finished",
        ):
            yield message, "unrecognized"
        else:
            yield message, None


def _qualify_retained_cargo_messages(
    path: Path, identity: tuple[int, int], resource_retention: dict,
) -> None:
    """Publish optional evidence for a closed, retained spool in the owned lane."""
    def snapshot(info: os.stat_result):
        if ((info.st_dev, info.st_ino) == identity and info.st_ino
                and stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                and not _observation_is_indirect(info)):
            return info.st_size, info.st_mtime_ns, info.st_ctime_ns
        return None

    try:
        check_operation()
        before = snapshot(path.lstat())
        if before is None:
            return
        with path.open("rb") as stream:
            if snapshot(os.fstat(stream.fileno())) != before:
                return
            digest = hashlib.sha256()
            finished = False
            for message, issue in _cargo_message_records(stream, observe_bytes=digest.update):
                check_operation()
                if issue is not None or finished:
                    return  # Missing frame integrity or a non-Cargo tail.
                if message["reason"] == "build-finished":
                    if type(message.get("success")) is not bool:
                        return
                    finished = True
            if not finished or stream.tell() != before[0]:
                return
            if snapshot(os.fstat(stream.fileno())) != before or snapshot(path.lstat()) != before:
                return
        check_operation()
        write_json_atomic(path.with_name(path.name + ".retention.json"), {
            "version": 1,
            "completedUnixSeconds": time.time_ns() // 1_000_000_000,
            "fileSha256": digest.hexdigest(),
            "fileBytes": before[0],
        }, exclusive=True)
    except Exception:
        # Qualification cannot change the build result or existing spool custody.
        return


@contextmanager
def _follow_cargo_messages(
    path: Path, *, diagnostics: bool, runtime_stdout: bool, issues: dict[str, int],
) -> Iterator[None]:
    """Observe the owned child spool while preserving it for receipt parsing."""
    done = threading.Event()
    errors: list[Exception] = []

    def follow() -> None:
        output = getattr(sys.stdout, "buffer", None)
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")

        def forward(data: bytes, *, final: bool = False) -> None:
            if output is not None:
                output.write(data)
                output.flush()
            else:
                sys.stdout.write(decoder.decode(data, final=final))
                sys.stdout.flush()

        try:
            with path.open("rb") as stream:
                for message, issue in _cargo_message_records(stream, done):
                    if issue is not None:
                        issues[issue] = issues.get(issue, 0) + 1
                    if not isinstance(message, dict):
                        continue
                    if message.get("reason") == "build-finished":
                        if runtime_stdout:
                            while True:
                                settled = done.is_set()
                                data = stream.read(64 * 1024)
                                if data:
                                    forward(data)
                                elif settled:
                                    forward(b"", final=True)
                                    break
                                else:
                                    done.wait(0.025)
                        return
                    if diagnostics and message.get("reason") == "compiler-message":
                        rendered = (message.get("message") or {}).get("rendered")
                        if rendered:
                            sys.stderr.write(rendered)
                            sys.stderr.flush()
        except Exception as error:
            errors.append(error)

    reader = threading.Thread(target=follow, name="cargo-message-follower", daemon=True)
    reader.start()
    try:
        yield
    finally:
        done.set()
        reader.join()
        if errors:
            primary = sys.exception()
            if primary is None:
                raise RuntimeError(f"could not relay Cargo output: {errors[0]}") from errors[0]
            primary.add_note(f"could not relay Cargo output: {errors[0]}")



def _build_unit_dir(path: Path, crate: str) -> Path | None:
    """Unit directory of a library output in Cargo's newer build-dir layout, else None.

    That layout (default in Cargo 1.100; 1.99.1 lanes use deps/ and .fingerprint/)
    writes build/<package>/<hash>/out/lib<crate>-<hash>.rlib, with the unit's
    compiler fingerprint in build/<package>/<hash>/fingerprint.
    """
    unit = path.parent.parent
    if path.parent.name == "out" and unit.parent.parent.name == "build" and path.stem == f"lib{crate}-{unit.name}":
        return unit
    return None


def _cargo_executables(
    messages: Path, freshness: dict[str, object] | None = None,
    *, link_crates: Sequence[str] = (), link_artifacts: list[dict[str, object]] | None = None,
    observe_units: bool = False,
    failure: dict[str, object] | None = None,
    check_inputs: CheckInputTracker | None = None,
    input_evidence: dict[str, object] | None = None,
    retain_artifacts: bool = True,
) -> list[Path]:
    executables: dict[str, Path] = {}
    if input_evidence is not None:
        input_evidence.update(finished=False, packageDirectories=set(), artifactWithoutManifest=False)
    with messages.open("rb") as stream:
        for message, _ in _cargo_message_records(stream):
            if not isinstance(message, dict):
                continue
            if check_inputs is not None:
                check_inputs.observe(message)
            if message.get("reason") == "build-finished":
                if input_evidence is not None:
                    input_evidence["finished"] = message.get("success") is True
                break
            if message.get("reason") == "compiler-message":
                diagnostic = message.get("message") or {}
                if failure is not None and diagnostic.get("level") == "error" and "firstDiagnostic" not in failure:
                    target = message.get("target") or {}
                    failure.update(kind="compiler_diagnostic", firstDiagnostic={
                        "packageId": message.get("package_id"), "manifestPath": message.get("manifest_path"),
                        "target": target.get("name"), "code": (diagnostic.get("code") or {}).get("code"),
                        "message": diagnostic.get("message"),
                        "primarySpans": [{"file": span.get("file_name"), "line": span.get("line_start")}
                                         for span in diagnostic.get("spans", []) if span.get("is_primary")][:8],
                    })
            if message.get("reason") == "compiler-artifact":
                if input_evidence is not None:
                    manifest_path = message.get("manifest_path")
                    if isinstance(manifest_path, str) and os.path.isabs(manifest_path):
                        input_evidence["packageDirectories"].add(
                            os.path.normcase(os.path.abspath(os.path.dirname(manifest_path)))
                        )
                    else:
                        input_evidence["artifactWithoutManifest"] = True
                if freshness is not None:
                    freshness["status"] = "observed"
                    counters = freshness.setdefault("artifactCounts", {"fresh": 0, "notFresh": 0, "unknown": 0})
                    fresh = message.get("fresh")
                    counters["fresh" if fresh is True else "notFresh" if fresh is False else "unknown"] += 1
                if freshness is not None and retain_artifacts:
                    artifact = {
                        "packageId": message.get("package_id"),
                        "target": message.get("target"),
                        "profile": message.get("profile"),
                        "fresh": message.get("fresh"),
                        "cause": "not reported by Cargo compiler-artifact messages",
                    }
                    if observe_units:
                        artifact.update(features=message.get("features"),
                                        manifestPath=message.get("manifest_path"),
                                        filenames=message.get("filenames"))
                    freshness.setdefault("artifacts", []).append(artifact)
                crate = (message.get("target") or {}).get("name")
                if link_artifacts is not None and crate in link_crates:
                    for name in message.get("filenames", []):
                        path = Path(name)
                        if path.suffix != ".rlib" or any(row["cargoPath"] == str(path) for row in link_artifacts):
                            continue
                        # Selected library targets may expose only an unhashed
                        # hardlink. Bind its exact file identity, never a newest glob.
                        if path.parent.name != "deps" and _build_unit_dir(path, crate) is None:
                            matches = [candidate for candidate in (path.parent / "deps").glob(
                                f"lib{crate}-*.rlib") if path.samefile(candidate)]
                            if not matches:  # newer layout: no deps/, per-unit out/ directories
                                matches = [candidate for candidate in (path.parent / "build").glob(
                                    f"*/*/out/lib{crate}-*.rlib") if path.samefile(candidate)]
                            if len(matches) != 1:
                                raise ValueError(f"no unique fingerprinted identity for {path}")
                            path = matches[0]
                        if any(row["cargoPath"] == str(path) for row in link_artifacts):
                            continue
                        unit = _build_unit_dir(path, crate)
                        if unit is not None:
                            fingerprints = [fingerprint for fingerprint in [unit / "fingerprint" / f"lib-{crate}.json"]
                                            if fingerprint.is_file()]
                        else:
                            suffix = path.stem.rsplit("-", 1)[1]
                            fingerprints = list((path.parent.parent / ".fingerprint").glob(
                                f"*-{suffix}/lib-{crate}.json"))
                        if len(fingerprints) != 1:
                            raise ValueError(f"no unique compiler fingerprint for {path}")
                        fingerprint = fingerprints[0]
                        link_artifacts.append({"crate": crate, "cargoPath": str(path),
                            "profile": message.get("profile"),
                            "fingerprint": json.loads(fingerprint.read_text(encoding="utf-8")),
                            "cargoFingerprint": fingerprint.with_suffix("").read_text(encoding="utf-8").strip()})
                if message.get("executable"):
                    path = Path(message["executable"])
                    executables.setdefault(source_root_identity(path), path)
    return list(executables.values())


@contextmanager
def _freeze_bundle_publication(bundle_dir: Path, executables: Sequence[Path]):
    """Publish a complete frozen bundle at a previously nonexistent path."""
    bundle_dir.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".bundle-stage-", dir=bundle_dir.parent))
    owner = _managed_bundle_owner(staging)
    frozen = []
    created = {BUNDLE_RECEIPT_NAME.casefold()}
    try:
        for source in executables:
            destination = staging / source.name
            key = source.name.casefold()
            if key in created:
                raise ValueError(f"bundle artifact name collision: {source.name}")
            created.add(key)  # A failed copy may still create its destination.
            shutil.copyfile(source, destination)
            frozen.append({
                "name": source.name,
                "sha256": _file_sha256(destination),
                "bytes": destination.stat().st_size,
                "cargoPath": str(source),
            })
            mode = stat.S_IREAD
            if os.name != "nt":
                mode |= source.stat().st_mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            os.chmod(destination, mode)
        yield staging, frozen
        # The receipt and all of the verified payload become visible together.
        # On Windows rename does not replace a concurrently created destination.
        os.rename(staging, bundle_dir)
    except BaseException as primary:
        try:
            if is_indirect_directory(staging) or _managed_bundle_owner(staging) != owner:
                raise ValueError("staged bundle directory identity changed")
            for child in staging.iterdir():
                state = child.lstat()
                if (child.name.casefold() not in created or _observation_is_indirect(state)
                        or not stat.S_ISREG(state.st_mode) or state.st_nlink != 1):
                    raise ValueError(f"unrecognized staged bundle entry: {child}")
                os.chmod(child, stat.S_IREAD | stat.S_IWRITE)
                child.unlink()
            staging.rmdir()
        except (OSError, ValueError) as cleanup:
            primary.add_note(f"could not retire staged bundle {staging}: {cleanup}")
        raise


def bundle_store_root(env: Mapping[str, str] = os.environ) -> Path:
    """Default home of frozen bundles for builds without --freeze-bundle."""
    return source_mirrors_root(env).parent / "bundles"


@contextmanager
def _bundle_store_lease(
    root: Path, *, wait_seconds: float = 0, lock_name: str = ".bundle-retention.lock",
) -> Iterator[bool]:
    """Serialize mutations of the named custody domain; never follow a redirected owner."""
    deadline = time.monotonic() + wait_seconds
    handle = None
    while True:
        try:
            if is_indirect_directory(root) or not root.is_dir():
                break
            lock = root / lock_name
            observation = _lane_path_observation(lock)
            if observation is not None and (
                _observation_is_indirect(observation) or not stat.S_ISREG(observation.st_mode)
                or observation.st_nlink != 1
            ):
                break
            handle = _try_acquire_binary_file_lock(lock)
        except OSError:
            break
        remaining = deadline - time.monotonic()
        if handle is not None or remaining <= 0:
            break
        check_operation()
        time.sleep(min(0.025, remaining))
    if handle is None:
        yield False
        return
    try:
        yield True
    finally:
        try:
            _release_binary_file_lock(handle)
        finally:
            handle.close()


def _managed_bundle_owner(bundle: Path) -> list[int]:
    identity = bundle.lstat()
    return [identity.st_dev, identity.st_ino]


def _prune_bundle_store(root: Path, *, max_age_days: float) -> None:
    """Drop older, runner-owned implicit bundles; resume interrupted retirement."""
    cutoff = time.time() - max_age_days * 86400
    retired_any = False
    with _bundle_store_lease(root) as locked:
        if not locked:
            return
        try:
            entries = list(os.scandir(root))
        except OSError:
            return
        for entry in entries:
            current = re.fullmatch(r"[a-f0-9]{16}-[a-f0-9]{8}", entry.name)
            retired = re.fullmatch(r"\.bundle-retired-([a-f0-9]+)-([a-f0-9]+)", entry.name)
            if not (current or retired):
                continue
            bundle = Path(entry.path)
            try:
                # DirEntry.stat does not populate directory identity on Windows.
                state = bundle.lstat()
                owner = [state.st_dev, state.st_ino]
                if (_observation_is_indirect(state) or not stat.S_ISDIR(state.st_mode) or not state.st_ino
                        or (current and state.st_mtime >= cutoff)
                        or (retired and owner != [int(v, 16) for v in retired.groups()])):
                    continue
                children = {}
                for child in bundle.iterdir():
                    child_state = child.lstat()
                    if (_observation_is_indirect(child_state) or not stat.S_ISREG(child_state.st_mode)
                            or child_state.st_nlink != 1):
                        break
                    children[child.name] = child
                else:
                    if retired and not children:
                        # A stop after removing the receipt may leave an empty
                        # directory. Retiring recorded its directory identity.
                        bundle.rmdir()
                        continue
                    receipt_path = children.pop(BUNDLE_RECEIPT_NAME, None)
                    if receipt_path is None:
                        continue
                    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
                    names = {row["name"] for row in [*receipt["binaries"], *receipt.get("linkArtifacts", [])]}
                    if (receipt.get("managedBundleOwner") != owner or receipt.get("version") != BUNDLE_RECEIPT_VERSION
                            or not names or BUNDLE_RECEIPT_NAME in names or not children.keys() <= names):
                        continue
                    if current:
                        retiring = root / f".bundle-retired-{state.st_dev:x}-{state.st_ino:x}"
                        os.rename(bundle, retiring)
                        bundle = retiring
                        retired_any = True
                    # Leave the receipt until all artifacts are gone. Unknown
                    # entries never qualify a directory for unlinking.
                    for name in (*children, BUNDLE_RECEIPT_NAME):
                        child = bundle / name
                        os.chmod(child, stat.S_IWRITE | stat.S_IREAD)
                        child.unlink()
                    bundle.rmdir()
            except OSError as error:
                print(f"warning: bundle retirement deferred for {bundle}: {error}", file=sys.stderr)
            except (ValueError, TypeError, KeyError, AttributeError):
                continue
    if retired_any:
        path = bundle_index_path()
        try:
            with _bundle_store_lease(path.parent, lock_name=".bundle-index.lock") as locked:
                if locked:
                    _compact_bundle_index(path)
        except OSError as error:
            print(f"warning: could not compact frozen-bundle index: {error}", file=sys.stderr)


def _write_receipt(bundle_dir: Path, receipt: Mapping[str, object]) -> None:
    receipt_path = bundle_dir / BUNDLE_RECEIPT_NAME
    receipt_path.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    os.chmod(receipt_path, stat.S_IREAD)


def _index_published_bundle(bundle_dir: Path, receipt: Mapping[str, object]) -> None:
    try:
        if _bundle_has_reuse_evidence(receipt):
            index_bundle(bundle_dir, _reuse_key(receipt))
    except OSError as error:
        print(f"warning: could not index frozen bundle: {error}", file=sys.stderr)


def _report_bundle_receipt(bundle_dir: Path, *, emit_json: bool = False) -> None:
    receipt_path = bundle_dir / BUNDLE_RECEIPT_NAME
    print(f"Build receipt: {receipt_path}", file=sys.stderr)
    if emit_json:
        sys.stdout.write(receipt_path.read_text(encoding="utf-8"))


def _reuse_bundle(
    source: Path, receipt: Mapping[str, object], destination: Path | None
) -> tuple[Path, list[dict[str, object]]]:
    """Hand out a verified bundle; copy it when the caller named a new directory."""
    if destination is None:
        return source, list(receipt["binaries"])
    entries = [*receipt["binaries"], *receipt.get("linkArtifacts", [])]
    with _freeze_bundle_publication(destination, [source / entry["name"] for entry in entries]) as (
        staging, all_copies,
    ):
        copies = all_copies[:len(receipt["binaries"])]
        if [(entry["name"], entry["sha256"]) for entry in all_copies] != [
            (entry["name"], entry["sha256"]) for entry in entries
        ]:
            raise RuntimeError(f"copied bundle hashes differ from {source}")
        copied_receipt = dict(receipt)
        copied_receipt.pop("managedBundleOwner", None)
        copied_receipt.update(
            createdUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            binaries=copies, reusedFrom=str(source),
        )
        _write_receipt(staging, copied_receipt)
    _index_published_bundle(destination, copied_receipt)
    return destination, copies


def _physical_memory_gib() -> int | None:
    """Installed RAM, whole GiB so firmware reservations cannot split one host."""
    try:
        if os.name == "nt":
            import ctypes

            kilobytes = ctypes.c_ulonglong()
            if not ctypes.windll.kernel32.GetPhysicallyInstalledSystemMemory(ctypes.byref(kilobytes)):
                return None
            return round(kilobytes.value / 2**20)
        return round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 2**30)
    except (AttributeError, OSError, ValueError):
        return None


def _effective_cargo_configs(cwd: Path, cargo_home: Path) -> list[Path]:
    config_dirs = (cargo_home, *(directory / ".cargo" for directory in (cwd, *cwd.parents)))
    paths = []
    for directory in config_dirs:
        legacy = directory / "config"
        paths.append(legacy if legacy.is_file() else directory / "config.toml")
        # Current KD4 checkouts share the configuration at the repository root.
        # Preserve the previous location when compiling a historical snapshot.
        if directory.parent.name.casefold() == "codex-rs":
            shared = directory.parent.parent / "scripts/build/cargo-config.toml"
            if not shared.is_file():
                shared = directory.parent / "rust-settings/cargo-config.toml"
            if shared.is_file():
                paths.append(shared)
    return paths


def _rustc_identity(
    env: Mapping[str, str], cwd: Path, command: Sequence[str] = (), *, relocated: bool = False,
) -> str | None:
    """Query the compiler in the effective Cargo cwd and toolchain."""
    wrapper_settings = {
        name: env.get(name, env.get(f"CARGO_BUILD_{name}"))
        for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")
    }
    if command and any(wrapper_settings.values()):
        # -vV observes bare rustc, not the effective invocation or inputs of an
        # arbitrary wrapper. Disable frozen reuse, not the normal Cargo build.
        return None
    probe_env = dict(env)
    compiler = env.get("RUSTC") or env.get("CARGO_BUILD_RUSTC") or "rustc"
    offset = _cargo_launch_offset(command)
    if offset:
        probe_env["RUSTUP_TOOLCHAIN"] = command[offset - 1]
    if offset is not None and len(command) > offset + 1 and command[offset + 1].startswith("+"):
        probe_env["RUSTUP_TOOLCHAIN"] = command[offset + 1][1:]
    # Rustup selects Cargo before Cargo handles -C, and Cargo config may
    # override the compiler. Do not attest to a different compiler in cases
    # where this probe cannot bind the executed tool.
    if (not relocated and Path.cwd().resolve() != cwd.resolve()) or any(
        arg == "--config" or arg.startswith("--config=") for arg in command
    ):
        return None
    home = cargo_home_path(env, cwd)
    next_config = _effective_cargo_configs(cwd, home)
    try:
        for path in next_config:
            if path.is_file():
                document = tomllib.loads(path.read_text(encoding="utf-8"))
                # Included files can change the effective compiler without
                # changing this config. Leave that build to Cargo's own checks.
                if "include" in document:
                    return None
                build = document.get("build", {})
                if not isinstance(build, dict) or "rustc" in build:
                    return None
                if command and any(
                    override is None and build.get(name.lower().replace("_", "-"))
                    for name, override in wrapper_settings.items()
                ):
                    return None
    except (OSError, UnicodeError, ValueError):
        return None
    try:
        completed = subprocess.run(
            [compiler, "-vV"], cwd=cwd, env=probe_env,
            capture_output=True, text=True, timeout=60, check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return completed.stdout.strip() if completed.returncode == 0 else None


def _relocated_cargo_env(
    env: Mapping[str, str], cwd: Path, command: Sequence[str],
) -> tuple[dict[str, str] | None, str | None]:
    relocated = dict(env)
    for key in ("CARGO_HOME", "RUSTUP_HOME", "HOME", "USERPROFILE"):
        value = relocated.get(key)
        if value and not Path(value).is_absolute():
            if Path(value).drive:
                return None, f"cannot relocate drive-relative {key}"
            relocated[key] = str((cwd / value).resolve())
    if len(command) > 1 and command[1].startswith("+"):
        toolchain = command[1][1:]
    else:
        toolchain = relocated.get("RUSTUP_TOOLCHAIN")
    if not toolchain:
        rustup = shutil.which("rustup", path=relocated.get("PATH"))
        if rustup is None:
            return None, "no Rustup executable to authenticate the relocated toolchain"
        try:
            result = subprocess.run(
                [rustup, "show", "active-toolchain"], cwd=cwd, env=relocated,
                capture_output=True, text=True, timeout=15, check=False,
            )
        except (OSError, subprocess.SubprocessError):
            return None, "could not resolve Rustup's source-directory toolchain"
        # Match cargo_dispatch.rs: Rustup prints "<selector> (<reason>)".
        # Splitting arbitrary whitespace truncates absolute path toolchains.
        line = result.stdout.removesuffix("\n").removesuffix("\r")
        selected = [line.removesuffix(reason) for reason in (
            " (default)", " (overridden by environment variable RUSTUP_TOOLCHAIN)",
        ) if line.endswith(reason)]
        if line.endswith("')"):
            selected.extend(line[:match.start()] for match in re.finditer(
                r" \((?:directory override for|overridden by) '", line,
            ))
        if (result.returncode != 0 or not result.stdout.endswith("\n")
                or any(ord(char) < 32 or 127 <= ord(char) <= 159 for char in line)
                or len(selected) != 1 or not selected[0]):
            return None, "could not resolve Rustup's source-directory toolchain"
        toolchain = selected[0]
    relocated["RUSTUP_TOOLCHAIN"] = toolchain
    return relocated, None


def bundle_index_path(env: Mapping[str, str] = os.environ) -> Path:
    return source_mirrors_root(env).parent / "bundle-index.jsonl"


def _frozen_environment_digest(env: Mapping[str, str]) -> str:
    # Rust and native build scripts may consume arbitrary inherited variables,
    # including through macro expansion. Never store their values in receipts.
    # These three inputs are replaced by the lane owner before Cargo starts.
    inherited = {key: value for key, value in env.items() if key not in (
        "CARGO_TARGET_DIR", "CODEX_CARGO_LANE_TARGET_DIR", "CODEX_CARGO_LANE_OWNER_PID",
    )}
    return hashlib.sha256(json.dumps(inherited, sort_keys=True).encode("ascii")).hexdigest()


def _reuse_key(receipt: Mapping[str, object]) -> str:
    context = dict(receipt.get("buildContext") or {})
    manifest = receipt.get("sourceManifest") or {}
    key = [
        receipt.get("command"),
        manifest.get("sha256") if isinstance(manifest, dict) else None,
        context,
        receipt.get("rustc"),
        receipt.get("buildEnvironmentSha256"),
        receipt.get("sourceClosureVersion"),
    ]
    return hashlib.sha256(json.dumps(key, sort_keys=True).encode("utf-8")).hexdigest()


def _bundle_has_reuse_evidence(receipt: Mapping[str, object]) -> bool:
    manifest = receipt.get("sourceManifest")
    return (
        receipt.get("version") == BUNDLE_RECEIPT_VERSION and receipt.get("exitCode") == 0
        and receipt.get("sourceClosureVersion") == SOURCE_CLOSURE_VERSION
        and isinstance(manifest, dict) and bool(manifest.get("sha256"))
        and all(receipt.get(field) for field in (
            "command", "buildContext", "rustc", "buildEnvironmentSha256", "binaries",
        ))
    )


def _bundle_index_state(path: Path) -> os.stat_result | None:
    state = _lane_path_observation(path)
    if state is not None and (_observation_is_indirect(state) or not stat.S_ISREG(state.st_mode)
                              or state.st_nlink != 1):
        raise OSError(f"frozen-bundle index is not a direct regular file: {path}")
    return state


def _compact_bundle_index(path: Path) -> None:
    """Drop only confirmed missing receipts, duplicate keys, and invalid rows."""
    if _bundle_index_state(path) is None:
        return
    kept: dict[tuple[str, str], bytes] = {}
    changed = False
    with path.open("rb") as stream:
        for line in stream:
            try:
                row = json.loads(line)
                key, spelling = row["key"], row["bundle"]
                if not isinstance(key, str) or not isinstance(spelling, str) or not spelling:
                    raise ValueError("invalid index record")
                bundle = Path(spelling)
                (bundle / BUNDLE_RECEIPT_NAME).lstat()
                identity = (os.path.normcase(os.path.abspath(bundle)), key)
            except (FileNotFoundError, ValueError, TypeError, KeyError, RecursionError):
                changed = True
                continue
            except OSError:
                # Unavailable explicit destinations aren't known to be gone.
                identity = (os.path.normcase(os.path.abspath(bundle)), key)
            if identity in kept:
                changed = True
            kept[identity] = line if line.endswith(b"\n") else line + b"\n"
    if changed:
        write_bytes_atomic(path, b"".join(kept.values()))


def index_bundle(bundle_dir: Path, key: str) -> None:
    """Index a hint; lookups verify the receipt and hashes, never trust this."""
    path = bundle_index_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    line = (json.dumps({"bundle": str(bundle_dir), "key": key}) + "\n").encode("ascii")
    with _bundle_store_lease(path.parent, lock_name=".bundle-index.lock", wait_seconds=0.5) as locked:
        if not locked:
            raise OSError(f"frozen-bundle index writer is unavailable: {path}")
        state = _bundle_index_state(path)
        size = state.st_size if state is not None else 0
        with path.open("a+b") as stream:
            if size:
                stream.seek(-1, os.SEEK_END)
                if stream.read(1) != b"\n":
                    stream.write(b"\n")
            stream.write(line)
        # Bound maintenance frequency without requiring a separate workflow.
        step = 1024 * 1024
        if size // step != (size + len(line)) // step:
            _compact_bundle_index(path)


def _reuse_decision(
    decisions: list[dict[str, object]] | None, gate: str, status: str,
    *, candidate: object = None, expected: object = None, observed: object = None,
) -> None:
    if decisions is not None:
        decisions.append({"gate": gate, "status": status, "candidate": str(candidate) if candidate is not None else None,
                          "expected": expected, "observed": observed})


@contextmanager
def _cargo_finalization(record: dict[str, object]):
    """Run independent finalizers without replacing the original failure."""
    primary = sys.exception()
    failures: list[Exception] = []

    @contextmanager
    def phase(name: str):
        try:
            yield
        except Exception as error:
            detail = f"{name}: {error}"
            record.setdefault("secondaryFailures", []).append({
                "phase": name, "type": type(error).__name__, "error": str(error),
            })
            failures.append(error)
            if primary is not None:
                primary.add_note(detail)
                if isinstance(primary, _CompiledInputsChanged):
                    # A drift retry is only safe after ordinary settlement.
                    record.update(exitCode=2, status="failed", error=str(failures[0]))
            elif record["cargoExitCode"] not in (None, 0):
                # Treat an ordinary child failure like an active primary.
                try:
                    print(f"warning: {detail}", file=sys.stderr)
                except OSError:
                    pass
            else:
                record.update(exitCode=2, status="failed", error=str(failures[0]))

    yield phase
    # Unconfirmed process cleanup remains authoritative, with the original
    # cause chained and the real Cargo result retained separately.
    quarantine = next((error for error in failures if isinstance(error, CleanupFailed)), None)
    if quarantine is not None and not isinstance(primary, CleanupFailed):
        raise quarantine from primary
    if failures and (isinstance(primary, _CompiledInputsChanged)
                     or primary is None and record["cargoExitCode"] in (None, 0)):
        for error in failures[1:]:
            failures[0].add_note(str(error))
        raise failures[0] from primary



def _cache_evidence_summary(
    evidence: Mapping[str, object], *, evidence_path: Path | None = None,
) -> dict[str, object]:
    """Keep console diagnostics compact; timing JSON retains complete evidence."""
    summary = {key: value for key, value in evidence.items()
               if key not in ("artifacts", "decisions")}
    artifacts = evidence.get("artifacts")
    if isinstance(artifacts, list) and "artifactCounts" not in summary:
        summary["artifactCounts"] = {
            "fresh": sum(item.get("fresh") is True for item in artifacts),
            "notFresh": sum(item.get("fresh") is False for item in artifacts),
            "unknown": sum(item.get("fresh") is not True and item.get("fresh") is not False
                           for item in artifacts),
        }
    decisions = evidence.get("decisions")
    if isinstance(decisions, list):
        counts: dict[str, int] = {}
        for decision in decisions:
            key = f"{decision.get('gate')}:{decision.get('status')}"
            counts[key] = counts.get(key, 0) + decision.get("count", 1)
        summary["decisionCounts"] = counts
        if decisions:
            last = dict(decisions[-1])
            gaps = last.get("observed")
            if last["gate"] == "compiled_source_closure" and isinstance(gaps, list):
                causes: dict[str, int] = {}
                known_causes = (
                    "build script inputs are not authenticated",
                    "Cargo dependency resolution is not authenticated",
                    "conditional Cargo inputs are not authenticated",
                    "custom Cargo targets or native links are not authenticated",
                    "compile-time file, environment, or linker inputs are not authenticated",
                )
                for gap in gaps:
                    cause = next((kind for kind in known_causes if gap.endswith(": " + kind)),
                                 "other closure gaps")
                    causes[cause] = causes.get(cause, 0) + 1
                preview = [gap if len(gap) <= 200 else gap[:197] + "..." for gap in gaps[:4]]
                compact = {"count": len(gaps), "byCause": causes, "preview": preview,
                           "omittedCount": len(gaps) - len(preview)}
                if preview != gaps:
                    if evidence_path is None:
                        # Find-bundle misses and untimed builds have no timing
                        # receipt. Persist full distinct decisions once, not one
                        # additional copy per repeated identical miss.
                        data = (json.dumps(evidence, sort_keys=True, indent=2) + "\n").encode("utf-8")
                        owner = bundle_index_path().parent
                        directory = owner / "reuse-diagnostics"
                        digest = hashlib.sha256(data).hexdigest()
                        target = directory / (digest + ".json")
                        try:
                            if is_indirect_directory(owner) or is_indirect_directory(directory):
                                raise ValueError("reuse diagnostic directory is indirect")
                            existing = _bundle_index_state(target)
                            if existing is None:
                                try:
                                    write_bytes_atomic(target, data, exclusive=True)
                                except FileExistsError:
                                    existing = _bundle_index_state(target)
                                    if existing is None:
                                        raise
                            if existing is not None and _file_sha256(target) != digest:
                                raise ValueError("existing reuse diagnostic failed byte verification")
                            evidence_path = target
                        except (OSError, ValueError) as error:
                            compact["evidenceStatus"] = "unavailable"
                            compact["evidenceError"] = str(error)[:200]
                    if evidence_path is not None:
                        compact["evidencePath"] = str(evidence_path)
                last["observed"] = compact
            summary["lastDecision"] = last
    return summary


def _verified_receipt(
    bundle: Path, key: str, decisions: list[dict[str, object]] | None = None,
    *, verify_artifacts: bool = True, receipt: Mapping[str, object] | None = None,
) -> Mapping[str, object] | None:
    gate = "receipt_read"
    candidate = bundle / BUNDLE_RECEIPT_NAME
    expected: object = "readable JSON receipt"
    try:
        if receipt is None:
            if _observation_is_indirect(candidate.lstat()):
                raise ValueError("indirect bundle receipt")
            receipt = json.loads(candidate.read_text(encoding="utf-8"))
        for gate, expected in (("version", BUNDLE_RECEIPT_VERSION), ("exitCode", 0)):
            observed = receipt.get(gate)
            if observed != expected:
                _reuse_decision(decisions, gate, "missing_evidence" if observed is None else "mismatch",
                                candidate=bundle, expected=expected, observed=observed)
                return None
        gate = "compiled_source_closure"
        expected = SOURCE_CLOSURE_VERSION
        if receipt.get("sourceClosureVersion") != expected:
            _reuse_decision(decisions, gate, "missing_evidence", candidate=bundle,
                            expected=expected, observed=receipt.get("sourceClosureVersion"))
            return None
        gate = "reuse_identity_evidence"
        expected = "recorded command, build context, source manifest hash and compiler identity"
        # Two missing compiler identities are not a confirmed match. Keep this
        # distinct from a known composite-key mismatch and from Cargo freshness.
        manifest = receipt.get("sourceManifest")
        gaps = [field for field in ("command", "buildContext", "rustc", "buildEnvironmentSha256")
                if not receipt.get(field)]
        if not isinstance(manifest, dict) or not manifest.get("sha256"):
            gaps.append("sourceManifest.sha256")
        if gaps:
            _reuse_decision(decisions, gate, "missing_evidence", candidate=bundle,
                            expected="recorded reuse identities", observed={"missing": gaps})
            return None
        gate = "receipt_reuse_key"
        expected = key
        actual_key = _reuse_key(receipt)
        if actual_key != key:
            _reuse_decision(decisions, gate, "mismatch", candidate=bundle, expected=key, observed=actual_key)
            return None
        gate = "binary_manifest"
        expected = "nonempty binary manifest"
        if not receipt.get("binaries"):
            _reuse_decision(decisions, gate, "missing_evidence", candidate=bundle,
                            expected="nonempty binary manifest", observed=receipt.get("binaries"))
            return None
        if not verify_artifacts:
            return receipt
        names = set()
        for entry in [*receipt["binaries"], *receipt.get("linkArtifacts", [])]:
            gate = "binary_manifest"
            name = entry["name"]
            if (not isinstance(name, str) or Path(name).name != name
                    or PureWindowsPath(name).name != name or ":" in name or name in ("", ".", "..")
                    or name.casefold() in names or name.rstrip(" .") != name):
                raise ValueError(f"invalid or duplicate bundle artifact name: {name!r}")
            names.add(name.casefold())
            gate = "binary_sha256"
            binary = bundle / name
            candidate = binary
            state = binary.lstat()
            if _observation_is_indirect(state) or not stat.S_ISREG(state.st_mode) or state.st_nlink != 1:
                raise ValueError("bundle artifact is not an independent regular file")
            expected = entry["sha256"]
            actual_hash = _file_sha256(binary)
            if actual_hash != entry["sha256"]:
                _reuse_decision(decisions, gate, "mismatch", candidate=binary,
                                expected=entry["sha256"], observed=actual_hash)
                return None
        if os.name != "nt":
            for entry in receipt["binaries"]:
                binary = bundle / entry["name"]
                if not os.access(binary, os.X_OK):
                    _reuse_decision(decisions, "binary_executable", "mismatch", candidate=binary,
                                    expected="executable frozen binary", observed="not executable")
                    return None
        _reuse_decision(decisions, "verified_bundle", "match", candidate=bundle, expected=key, observed=actual_key)
        return receipt
    except OSError as error:
        _reuse_decision(decisions, gate, "missing_evidence", candidate=candidate, expected=expected, observed=str(error))
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        _reuse_decision(decisions, gate, "invalid_evidence", candidate=candidate, expected=expected, observed=str(error))
    return None


def _indexed_bundle_candidates(
    key: str, decisions: list[dict[str, object]] | None, *, collect_indexed: bool = False,
) -> tuple[dict[str, Path], set[str]]:
    path = bundle_index_path()
    candidates: dict[str, Path] = {}
    indexed: set[str] = set()
    skipped: dict[tuple[str, str], tuple[int, object, object]] = {}

    def omit(gate, status, candidate, observed):
        if decisions is not None:
            count, _, _ = skipped.get((gate, status), (0, None, None))
            skipped[gate, status] = count + 1, candidate, observed

    try:
        _bundle_index_state(path)
        with path.open(encoding="utf-8") as stream:
            found = False
            for line in stream:
                found = True
                try:
                    entry = json.loads(line)
                    bundle = Path(entry["bundle"])
                    actual_key = entry.get("key")
                    if collect_indexed or actual_key == key:
                        identity = source_root_identity(bundle)
                        if collect_indexed:
                            indexed.add(identity)
                        if actual_key == key:
                            candidates[identity] = bundle
                    if actual_key != key:
                        omit("indexed_reuse_key", "missing_evidence" if actual_key is None else "mismatch",
                             bundle, actual_key)
                except (ValueError, KeyError, TypeError, AttributeError) as error:
                    omit("index_entry", "invalid_evidence", None, str(error))
            if not found:
                _reuse_decision(decisions, "bundle_index", "missing_evidence", expected=key, observed="empty index")
    except FileNotFoundError as error:
        _reuse_decision(decisions, "bundle_index", "missing_evidence", candidate=path, expected=key, observed=str(error))
    except (OSError, UnicodeError) as error:
        _reuse_decision(decisions, "bundle_index", "unavailable", candidate=path, expected=key, observed=str(error))
    for (gate, status), (count, candidate, observed) in skipped.items():
        _reuse_decision(decisions, gate, status, candidate=candidate, expected=key, observed=observed)
        decisions[-1]["count"] = count
    return candidates, indexed


def _newest_indexed_bundle(
    key: str, decisions: list[dict[str, object]] | None = None,
    *, candidates: Mapping[str, Path] | None = None,
) -> tuple[Path, Mapping[str, object]] | None:
    if candidates is None:
        candidates, _ = _indexed_bundle_candidates(key, decisions)
    if not candidates:
        return None
    store = bundle_store_root()
    with _bundle_store_lease(store, wait_seconds=0.5) as locked:
        matches = []
        for bundle in candidates.values():
            try:
                in_store = bundle.resolve().parent == store.resolve()
            except (OSError, RuntimeError):
                continue
            if in_store and not locked:
                _reuse_decision(decisions, "bundle_retention_lease", "unavailable", candidate=bundle)
                continue
            if is_indirect_directory(bundle):
                _reuse_decision(decisions, "receipt_read", "invalid_evidence", candidate=bundle,
                                observed="indirect bundle directory")
                continue
            receipt = _verified_receipt(bundle, key, decisions, verify_artifacts=False)
            if receipt is not None:
                matches.append((str(receipt.get("createdUtc", "")), bundle, receipt, in_store))
        for _, bundle, receipt, in_store in sorted(matches, key=lambda m: (m[0], str(m[1])), reverse=True):
            if _verified_receipt(bundle, key, decisions, receipt=receipt) is None:
                continue
            # A verified managed bundle is retained from its last handoff.
            # Refresh while pruning is locked out, not after reporting its path.
            if in_store and "managedBundleOwner" in receipt:
                try:
                    if (is_indirect_directory(bundle)
                            or receipt["managedBundleOwner"] != _managed_bundle_owner(bundle)):
                        continue
                    # This path was just checked to be direct under the same
                    # lease; Windows does not support utime's no-follow option.
                    os.utime(bundle, None)
                except (OSError, NotImplementedError) as error:
                    _reuse_decision(decisions, "bundle_retention_refresh", "missing_evidence",
                                    candidate=bundle, observed=str(error))
                    continue
            return bundle, receipt
    return None


def _bundle_miss_status(decisions: Sequence[Mapping[str, object]], start: int = 0) -> str:
    recent = decisions[start:]
    if any(row.get("gate") in ("compiled_source_closure", "command_selection")
           for row in recent):
        return "ineligible"
    if any(row.get("gate") in ("compiler_identity", "build_context", "source_generation") or (
        row.get("gate") in ("bundle_index", "bundle_retention_lease") and row.get("status") == "unavailable"
    ) for row in recent):
        return "unavailable"
    return "miss"


def _cargo_tail(command: object) -> list[str] | None:
    """The Cargo invocation inside a recorded (possibly wrapped) argv list."""
    if not isinstance(command, list) or not all(isinstance(token, str) for token in command):
        return None
    for index, token in enumerate(command):
        if Path(token).stem.lower() == "cargo" and index + 1 < len(command):
            return command[index:]
    return None


def _legacy_entries(provenance: Mapping[str, object]) -> dict[str, str] | None:
    """Per-file SHA-256 map from pre-receipt provenance (inline or manifest file)."""
    manifest: object = provenance.get("source_snapshot")
    if not isinstance(manifest, dict):
        manifest = provenance.get("source_manifest")
    if isinstance(manifest, str) and manifest.lower().endswith(".json"):
        try:
            manifest = json.loads(Path(manifest).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return None
    if isinstance(manifest, dict) and isinstance(manifest.get("files"), list):
        manifest = {
            item.get("path"): item.get("sha256")
            for item in manifest["files"]
            if isinstance(item, dict)
        }
    if not isinstance(manifest, dict) or not manifest:
        return None
    if not all(
        isinstance(path, str) and isinstance(digest, str) and len(digest) == 64
        for path, digest in manifest.items()
    ):
        return None
    return dict(manifest)


def find_legacy_bundles(
    *, repo_root: Path, command: Sequence[str], search_roots: Sequence[Path]
) -> list[tuple[Path, Path, str]]:
    """Pre-receipt bundles whose recorded source files, Cargo command and binary
    hashes match. Build settings and Cargo's actual source consumption were not
    receipt-bound, so callers must treat these as candidates, not exact hits.
    Returns (bundle directory, provenance file, caveat), newest first.
    """
    entries = _source_manifest(repo_root).entries
    wanted_sha = _manifest_sha256(entries)
    env = os.environ.copy()
    env.update(local_rust_env(env, repo_root=repo_root, which=shutil.which))
    rustc = (_rustc_identity(env, Path.cwd()) or "").splitlines()[:1]
    found: list[tuple[float, Path, Path, str]] = []
    for search_root in search_roots:
        for directory, names, files in os.walk(search_root):
            names[:] = [
                name for name in names
                if name not in SOURCE_TREE_SKIP_DIRS and name not in SOURCE_TREE_DIRS
                and name != "target"
                and not os.path.isfile(os.path.join(directory, name, "CACHEDIR.TAG"))
            ]
            for name in files:
                if not name.lower().endswith(".json") or "provenance" not in name.lower():
                    continue
                path = Path(directory) / name
                try:
                    provenance = json.loads(path.read_text(encoding="utf-8"))
                    binaries = provenance["binaries"]
                    items = list(binaries.values()) if isinstance(binaries, dict) else binaries
                    paths = [Path(item["path"]) for item in items]
                    if (
                        not paths
                        or provenance.get("exit_code", 0) != 0
                        or _cargo_tail(provenance.get("command")) != list(command)
                        or (legacy := _legacy_entries(provenance)) is None
                        or _manifest_sha256(legacy) != wanted_sha
                    ):
                        continue
                    toolchain = provenance.get("toolchain")
                    recorded = (
                        str(toolchain.get("rustc", "")).splitlines()[:1]
                        if isinstance(toolchain, dict)
                        else []
                    )
                    if recorded and rustc and recorded != rustc:
                        continue
                    if any(_file_sha256(binary) != item["sha256"] for binary, item in zip(paths, items)):
                        continue
                except (OSError, ValueError, KeyError, TypeError, AttributeError):
                    continue
                bundle = paths[0].parent
                if any(binary.parent != bundle for binary in paths):
                    continue
                qualified = "-ws-" in json.dumps(provenance)
                caveat = (
                    "legacy bundle: recorded source files, command and binary hashes match; "
                    "build settings are not receipt-bound"
                    + ("" if recorded else " and rustc is unrecorded")
                    + (
                        "; built in a source-qualified lane"
                        if qualified
                        else "; no source-qualified lane recorded, so Cargo may have reused "
                        "another snapshot's artifacts (BC1)"
                    )
                )
                found.append(((qualified, path.stat().st_mtime), bundle, path, caveat))
    # Source-qualified lane builds first: older shared-lane builds carry BC1 risk.
    found.sort(key=lambda item: item[0], reverse=True)
    return [(bundle, path, caveat) for _, bundle, path, caveat in found]


def _captures_selected_manifest(root: Path, selected: object, source: _SourceManifest) -> bool:
    manifest = (root / selected).resolve() if isinstance(selected, str) else None
    root = root.resolve()
    return (manifest is not None and manifest.is_relative_to(root)
            and manifest.relative_to(root).as_posix() in source.entries)


def _require_captured_manifest(
    root: Path, context: Mapping[str, object], source: _SourceManifest,
) -> None:
    if not _captures_selected_manifest(root, context.get("selectedManifest"), source):
        raise ValueError(
            "cannot freeze or reuse: selected Cargo manifest is outside the captured "
            "--repo-root inputs; select the actual source root"
        )


def _default_cargo_build_alias(
    cwd: Path, env: Mapping[str, str], command: Sequence[str], *, name: str = "b",
) -> bool:
    """Only use built-in short alias behavior when config cannot redirect it."""
    if env.get(f"CARGO_ALIAS_{name.upper()}") or any(
        arg == "--config" or arg.startswith("--config=") for arg in command
    ):
        return False
    home = cargo_home_path(env, cwd)
    for path in _effective_cargo_configs(cwd, home):
        if path.is_file():
            try:
                config = tomllib.loads(path.read_text(encoding="utf-8"))
            except (OSError, ValueError, UnicodeError):
                return False
            alias = config.get("alias", {})
            if "include" in config or not isinstance(alias, dict) or name in alias:
                return False
    return True


def _frozen_source_gaps(
    cwd: Path, env: Mapping[str, str], command: Sequence[str],
) -> list[str]:
    gaps: list[str] = []
    cargo_index = _cargo_launch_subcommand(command)
    global_values = _cargo_global_values(command, 1, cargo_index) if cargo_index is not None else ()
    if (any(option in {"--config", "-Z", "-C"} for option, _ in global_values)
            or any(arg == "--config" or arg.startswith(("--config=", "-Z", "-C")) for arg in command)):
        gaps.append("Cargo configuration or working-directory overrides are not authenticated")
    if any(env.get(key) for key in (
        "RUSTC", "CARGO_BUILD_RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
        "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS",
        "CARGO_BUILD_TARGET", "RUSTDOC", "RUSTDOCFLAGS", "CARGO_ENCODED_RUSTDOCFLAGS",
    )) or any(value for key, value in env.items()
              if key.startswith("CARGO_TARGET_") and key.endswith(("_LINKER", "_RUSTFLAGS"))
              and (key.endswith("_RUSTFLAGS") or not Path(value).is_absolute())):
        gaps.append("compiler, linker, or target overrides are not authenticated")
    if any(not Path(part).is_absolute() for part in env.get("PATH", "").split(os.pathsep)):
        gaps.append("PATH has an entry relative to the current directory")
    # A program can use flags and custom target descriptions to access files.
    # Only normal Cargo selection and codegen options are in this qualification.
    index = _cargo_launch_subcommand(command)
    tail = iter(command[index + 1:] if index is not None else ())
    flags = {"--release", "-r", "--all-features", "--no-default-features", "--workspace",
             "--all", "--bins", "--lib", "--locked", "--offline", "--frozen",
             "--quiet", "-q", "--verbose", "-v", "-vv", "--keep-going"}
    options = {"--package", "-p", "--bin", "--features", "-F", "--profile",
               "--jobs", "-j", "--manifest-path", "--color"}
    if (index is not None and command[index] == "b"
            and not _default_cargo_build_alias(cwd, env, command)):
        gaps.append("Cargo's b alias is not authenticated as build")
    for token in tail:
        name, equals, _ = token.partition("=")
        if token in flags:
            continue
        if name in options:
            value = token.split("=", 1)[1] if equals else next(tail, "")
            if value and (not value.startswith("-") or (name in {"-j", "--jobs"} and re.fullmatch(r"-[0-9]+", value))):
                continue
        elif len(token) > 2 and token[:2] in {"-p", "-F", "-j"} and token[2:].removeprefix("="):
            continue
        gaps.append(f"Cargo option {name!r} is not source-closure qualified")
        break
    home = cargo_home_path(env, cwd)
    for config in _effective_cargo_configs(cwd, home):
        if not config.is_file():
            continue
        try:
            document = tomllib.loads(config.read_text(encoding="utf-8"))
        except (ValueError, OSError, UnicodeError):
            gaps.append(f"cannot authenticate Cargo configuration: {config}")
            continue
        build = document.get("build", {})
        if (document.keys() - {"build", "profile", "net", "term"}
                or not isinstance(build, dict)
                or build.keys() - {"jobs", "incremental", "target-dir", "build-dir"}):
            gaps.append(f"configuration can select unrecorded Cargo inputs: {config}")
    return list(dict.fromkeys(gaps))


def _frozen_source_drift(
    root: Path, initial: _SourceManifest, context: Mapping[str, object],
    *, allow_new_lock: bool = True,
) -> tuple[_SourceManifest, list[str]]:
    """The post-build capture and the paths that differ from the pre-build one."""
    current = _source_manifest(root, selected_manifest=context.get("selectedManifest"))
    if current.summary() == initial.summary():
        return current, []
    changed = sorted(
        key for key in initial.entries.keys() | current.entries.keys()
        if initial.entries.get(key) != current.entries.get(key)
        or initial.modes.get(key) != current.modes.get(key)
    )
    # A first Cargo build can create the selected workspace lockfile.
    # Accept that known output only if all pre-existing inputs still match.
    if current.workspace is not None and current.workspace.is_relative_to(root.resolve()):
        lock = current.workspace.with_name("Cargo.lock").relative_to(root.resolve()).as_posix()
        if allow_new_lock and changed == [lock] and lock not in initial.entries:
            return current, []
    return current, changed


FROZEN_SOURCE_REBUILDS = 2
SOURCE_DRIFT_PATH_LIMIT = 32
# Gaps that would make a relocated copy build something else, or nothing. Every
# other gap only withholds the closure proof that lets a frozen bundle skip Cargo.
RELOCATION_GAP_MARKERS = (
    "Cargo input is outside the captured source",
    "absolute Cargo workspace path",
    "absolute Cargo dependency path",
    "indirect Cargo manifest path",
    "Cargo manifest is missing",
    "cannot read Cargo manifest",
    "no selected Cargo manifest",
    "PATH has an entry relative to the current directory",
    "root Cargo package ",
)
# Cargo and rustup read these wherever they sit; a change can alter resolution
# or the toolchain without appearing in any unit's dep-info.
CARGO_CONTROL_FILES = frozenset({
    "cargo.toml", "cargo.lock", "rust-toolchain", "rust-toolchain.toml", "clippy.toml", ".clippy.toml",
    "cargo-config.toml",
})


class _CompiledInputsChanged(RuntimeError):
    """A finished in-place build whose own inputs moved under it; build again."""

    def __init__(self, paths: Sequence[str], basis: str, cargo_ms: object) -> None:
        self.paths = list(paths)
        self.attempt = {
            "changedInputs": self.paths[:SOURCE_DRIFT_PATH_LIMIT],
            "changedInputCount": len(self.paths),
            "basis": basis,
            "discardedCargoMs": cargo_ms,
        }
        super().__init__(f"compiled inputs changed during the build: {_path_preview(paths)}")


def _path_preview(paths: Sequence[str], limit: int = 6, *, total: int | None = None) -> str:
    more = (len(paths) if total is None else total) - limit
    return ", ".join(paths[:limit]) + (f" (+{more} more)" if more > 0 else "")


def _dep_info_prerequisites(path: Path, target: Path) -> set[str] | None:
    """Absolute prerequisites Cargo recorded for an uplifted artifact, else None."""
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeError):
        return None
    rules = [line for line in text.splitlines() if line.strip() and not line.startswith("#")]
    if len(rules) != 1:
        return None
    recorded, separator, tail = rules[0].partition(": ")
    if not separator and rules[0].endswith(":"):
        recorded, tail = rules[0][:-1], ""
    if source_root_identity(Path(recorded.replace("\\ ", " "))) != source_root_identity(target):
        return None
    found: set[str] = set()
    run: list[str] = []
    for piece in [*tail.split(" "), ""]:
        if piece.endswith("\\"):
            run.append(piece[:-1])
            continue
        run.append(piece)
        merged = " ".join(run)
        if merged.strip():
            if not os.path.isabs(merged):
                return None
            # Cargo writes a space as "\ ". A path that really ends in a
            # backslash reads the same, so keep both readings as prerequisites.
            found.update(
                os.path.normcase(os.path.abspath(candidate))
                for candidate in (merged, *run) if os.path.isabs(candidate)
            )
        run = []
    return found


def _compiled_input_drift(
    root: Path, changed: Sequence[str], input_evidence: Mapping[str, object], executables: Sequence[Path],
    *, config_paths: Sequence[str] = (),
) -> tuple[list[str], str]:
    """Changed paths this Cargo invocation may have compiled, and the evidence used.

    A path is left out only when Cargo's own records exclude it: it is not a
    Cargo or toolchain control file, it lies in no package this invocation
    compiled, and no frozen executable's dep-info names it or a directory
    above it. Missing evidence keeps every changed path.
    """
    if not executables:
        return list(changed), "no frozen executable carries Cargo dep-info"
    inputs: set[str] = set()
    for executable in executables:
        dep_info = executable.with_suffix(".d")
        prerequisites = None if executable.parent.name == "deps" else _dep_info_prerequisites(dep_info, executable)
        if prerequisites is None:
            return list(changed), f"no transitive Cargo dep-info for {executable.name}"
        inputs |= prerequisites
    if not input_evidence["finished"]:
        return list(changed), "Cargo did not report a finished build"
    if input_evidence["artifactWithoutManifest"]:
        return list(changed), "a Cargo artifact lacks an absolute package manifest path"
    inputs.update(input_evidence["packageDirectories"])
    inputs.update(os.path.normcase(os.path.abspath(root / path)) for path in config_paths)
    base = os.path.normcase(os.path.abspath(root))
    compiled = []
    for relative in changed:
        parts = relative.split("/")
        if parts[-1].casefold() in CARGO_CONTROL_FILES or any(part.casefold() == ".cargo" for part in parts[:-1]):
            compiled.append(relative)
            continue
        candidate = os.path.normcase(os.path.abspath(os.path.join(root, *parts)))
        while True:
            if candidate in inputs:
                compiled.append(relative)
                break
            parent = os.path.dirname(candidate)
            if candidate == base or parent == candidate:
                break
            candidate = parent
    return compiled, "Cargo dep-info of the frozen executables and the directories of every compiled package"


def _snapshot_escapes(
    source_root: Path, mirror_root: Path, target_dir: Path, executables: Sequence[Path],
) -> list[str]:
    """Inputs of the frozen executables that Cargo read from the checkout, not its snapshot."""
    live = os.path.normcase(os.path.abspath(source_root)) + os.sep
    owned = tuple(os.path.normcase(os.path.abspath(path)) + os.sep for path in (mirror_root, target_dir))
    escaped: set[str] = set()
    for executable in executables:
        prerequisites = (None if executable.parent.name == "deps"
                         else _dep_info_prerequisites(executable.with_suffix(".d"), executable))
        if not prerequisites:
            raise RuntimeError(
                f"cannot authenticate snapshot prerequisites for {executable}; no bundle was frozen"
            )
        escaped.update(path for path in prerequisites
                       if path.startswith(live) and not path.startswith(owned))
    return sorted(escaped)


def _rebuild_for_changed_inputs(run: Callable[..., int]) -> Callable[..., int]:
    """Build again, from a fresh capture, when a finished build's inputs moved."""
    @functools.wraps(run)
    def wrapper(**options: object) -> int:
        task_started = time.perf_counter()
        rebuilds: list[dict[str, object]] = []
        while True:
            try:
                return run(**options, source_rebuilds=tuple(rebuilds), task_started=task_started)
            except _CompiledInputsChanged as drift:
                rebuilds.append(drift.attempt)
    return wrapper


def find_reusable_bundle(
    *, repo_root: Path, command: Sequence[str], search_roots: Sequence[Path] = (),
    decisions: list[dict[str, object]] | None = None,
) -> tuple[Path | None, int]:
    """Newest frozen bundle built from identical compiled inputs and settings.

    Matches the command, source manifest, recorded build settings and resolved
    rustc; every listed binary must still exist with its recorded SHA-256.
    Candidates come from the bundle index; search roots add unindexed receipts.
    """
    index = _cargo_launch_subcommand(command)
    if index is None or command[index] not in {"build", "b"}:
        _reuse_decision(decisions, "command_selection", "ineligible",
                        observed="frozen-binary reuse requires Cargo build")
        return None, 0
    if not search_roots:
        index_path = bundle_index_path()
        try:
            has_index = index_path.stat().st_size > 0
        except FileNotFoundError:
            has_index = False
        except OSError as error:
            _reuse_decision(decisions, "bundle_index", "unavailable", candidate=index_path, observed=str(error))
            return None, 0
        if not has_index:
            _reuse_decision(decisions, "bundle_index", "missing_evidence",
                            candidate=index_path, observed="empty or missing index")
            return None, 0
    env = os.environ.copy()
    env.update(local_rust_env(env, repo_root=repo_root, which=shutil.which))
    env.setdefault("RUST_MIN_STACK", RUST_MIN_STACK_BYTES)
    context = cargo_build_context(repo_root, command, env)
    working_dir = repo_root / context["workingDirectory"]
    gaps = _frozen_source_gaps(working_dir, env, command)
    if not gaps:
        layout = _cargo_source_layout(Path(os.path.abspath(repo_root)), context.get("selectedManifest"))
        gaps = _source_qualification_gaps(layout)
    if not gaps:
        source = _source_manifest(repo_root, qualify=True, _layout=layout)
        _require_captured_manifest(repo_root, context, source)
        gaps = source.gaps
    if gaps:
        _reuse_decision(decisions, "compiled_source_closure", "missing_evidence",
                        candidate=repo_root, observed=gaps)
        return None, 0
    rustc = _rustc_identity(env, repo_root / context["workingDirectory"], command)
    if rustc is None:
        _reuse_decision(decisions, "compiler_identity", "missing_evidence", candidate=repo_root)
        return None, 0
    wanted = _reuse_key({
        "command": list(command),
        "sourceManifest": source.summary(),
        "buildContext": context,
        "rustc": rustc,
        "buildEnvironmentSha256": _frozen_environment_digest(env),
        "sourceClosureVersion": SOURCE_CLOSURE_VERSION,
    })
    candidates, indexed = _indexed_bundle_candidates(wanted, decisions, collect_indexed=True)
    scanned = len(indexed)
    for search_root in search_roots:
        for directory, names, files in os.walk(search_root):
            names[:] = [
                name for name in names
                if name not in SOURCE_TREE_SKIP_DIRS and name not in SOURCE_TREE_DIRS
                and name != "target" and not name.startswith((".bundle-stage-", ".bundle-retired-"))
                and not os.path.isfile(os.path.join(directory, name, "CACHEDIR.TAG"))
            ]
            bundle = Path(directory)
            if bundle.name.startswith((".bundle-stage-", ".bundle-retired-")):
                names.clear()
                continue
            if BUNDLE_RECEIPT_NAME not in files or source_root_identity(bundle) in indexed:
                continue
            scanned += 1
            try:
                receipt = json.loads((bundle / BUNDLE_RECEIPT_NAME).read_text(encoding="utf-8"))
                if not _bundle_has_reuse_evidence(receipt):
                    continue
                key = _reuse_key(receipt)
                if key == wanted:
                    candidates[source_root_identity(bundle)] = bundle
                index_bundle(bundle, key)
            except (OSError, ValueError, TypeError, AttributeError):
                continue
            indexed.add(source_root_identity(bundle))
    newest = _newest_indexed_bundle(wanted, decisions, candidates=candidates)
    if newest is not None and _source_manifest(
        repo_root, selected_manifest=context.get("selectedManifest"),
    ).summary() != source.summary():
        _reuse_decision(decisions, "source_generation", "mismatch", candidate=repo_root)
        return None, scanned
    if newest is not None and (
        cargo_build_context(repo_root, command, env) != context
        or _rustc_identity(env, working_dir, command) != rustc
    ):
        _reuse_decision(decisions, "build_context", "mismatch", candidate=repo_root,
                        observed="Cargo configuration or compiler changed during reuse lookup")
        return None, scanned
    return (newest[0] if newest is not None else None), scanned


@_rebuild_for_changed_inputs
def run_in_cargo_lane(
    *,
    repo_root: Path,
    requested_lane: str,
    command: Sequence[str],
    lane_root: Path | None = None,
    lock_timeout_seconds: float = LANE_COORDINATION_GRACE_SECONDS,
    timing_path: Path | None = None,
    warm_wait_seconds: float = 0.0,
    allow_cold_overflow: bool | None = None,
    max_active_lanes: int | None = None,
    source_mirror: str = "auto",
    freeze_bundle_dir: Path | None = None,
    record_link_crates: Sequence[str] = (),
    observe_units: bool = False,
    rebuild: bool = False,
    materialize_internal_file_links: bool = False,
    source_rebuilds: Sequence[Mapping[str, object]] = (),
    task_started: float | None = None,
) -> int:
    """Reuse a compatible warm build directory and run the command.

    Sealed external snapshots (no .git) freeze Cargo build executables. Only
    qualified inputs may use a relocated mirror or skip Cargo altogether. A
    frozen in-place build stays bound to its pre-build capture when nothing it
    compiled changed meanwhile; `source_rebuilds` lists the earlier attempts of
    this call whose compiled inputs did change.
    """
    if not command:
        raise ValueError("run-lane requires a command after --")
    if source_mirror not in SOURCE_MIRROR_MODES:
        raise ValueError(f"unknown source mirror mode {source_mirror!r}")
    if materialize_internal_file_links and source_mirror != "always":
        raise ValueError("internal file links require --source-mirror always")
    if observe_units:
        cargo_index = _cargo_launch_subcommand(command)
        if timing_path is None or cargo_index is None or command[cargo_index] not in {"build", "check", "b", "c"}:
            raise ValueError("--observe-units requires --timing-json and a Cargo build or check")
        # Freshness is a property of this Cargo invocation, not a cached bundle.
        _cargo_command_with_message_format(command, "--observe-units")
        rebuild = True
    if record_link_crates:
        if freeze_bundle_dir is None or any(not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) for name in record_link_crates):
            raise ValueError("--record-link-crate needs crate names and an explicit --freeze-bundle")
        # Existing binary-only receipts cannot prove a requested link-input capture.
        rebuild = True
    if freeze_bundle_dir is not None:
        _cargo_command_with_message_format(command)
        freeze_bundle_dir = freeze_bundle_dir.absolute()
        if not source_rebuilds and freeze_bundle_dir.exists():
            raise ValueError(f"--freeze-bundle must name a new directory: {freeze_bundle_dir}")
    started = time.perf_counter()
    task_started = started if task_started is None else task_started
    record = {"command": list(command), "requestedLane": requested_lane,
              "exitCode": None, "cargoExitCode": None, "status": "running"}
    timing_evidence = None
    # The snapshot a shared checkout's build reads; its evidence is about that copy.
    snapshot_root: Path | None = None
    resource_lease = None
    reuse_decisions: list[dict[str, object]] = []
    cache_reuse = {
        "frozenBinary": {"status": "not_requested", "decisions": reuse_decisions},
        "cargoFreshness": {"status": "not_run"},
        "compilerCache": {"status": "not_run"},
    }
    record["cacheReuse"] = cache_reuse
    if source_rebuilds:
        record["sourceRebuilds"] = [dict(row) for row in source_rebuilds]
    if timing_path is not None:
        # Readers may observe a live build. Reserve the destination without
        # exposing an empty/partial JSON file or weakening no-overwrite admission.
        # A rebuild continues the record this call already reserved.
        write_json_atomic(timing_path, record, exclusive=not source_rebuilds)
    try:
        if source_rebuilds:
            if freeze_bundle_dir is not None and freeze_bundle_dir.exists():
                raise ValueError(f"--freeze-bundle must name a new directory: {freeze_bundle_dir}")
            previous = source_rebuilds[-1]
            count = previous["changedInputCount"]
            preview = _path_preview(previous["changedInputs"], total=count)
            print(
                f"Build advisory: {count} compiled input(s) changed during the build "
                f"({preview}); no bundle was frozen from it. Building again from "
                f"the current source (rebuild {len(source_rebuilds)} of {FROZEN_SOURCE_REBUILDS}).",
                file=sys.stderr,
            )
        if not repo_root.is_dir():
            # The lane is named for this root; a mistyped root would silently
            # share one mislabeled lane between different sources.
            raise ValueError(f"--repo-root is not a directory: {repo_root}")
        _guard_cargo_checkout_cwd(command, repo_root)
        owner_root = repo_root
        external = source_root_identity(repo_root.resolve()) != source_root_identity(REPO_ROOT)
        if external:
            # Snapshot lanes and maintenance stay with the owning checkout:
            # short target paths and nothing written into the sealed tree.
            owner_root = REPO_ROOT
        child_env = os.environ.copy()
        child_env.update(local_rust_env(child_env, repo_root=repo_root, which=shutil.which))
        child_env.setdefault("RUST_MIN_STACK", RUST_MIN_STACK_BYTES)
        cache_reuse["compilerCache"]["configuredWrapper"] = child_env.get("RUSTC_WRAPPER")
        build_context = cargo_build_context(repo_root, command, child_env)
        if materialize_internal_file_links:
            build_context["sourceMaterialization"] = "verified_relative_internal_file_links"
        mirrors_root = source_mirrors_root()
        skipped = _source_mirror_skip_reason(
            source_mirror, command=command, repo_root=repo_root, external=external,
            mirrors_root=mirrors_root,
            freeze_requested=freeze_bundle_dir is not None,
            source_lane=(
                Path(lane_root).absolute()
                / source_lane_name(
                    requested_lane if requested_lane != "auto" else _auto_lane_base(command),
                    source_root_identity(repo_root),
                )
                if lane_root is not None
                else None
            ),
        )
        cargo_index = _cargo_launch_subcommand(command)
        subcommand = command[cargo_index] if cargo_index is not None else None
        launch_dir = Path.cwd()
        working_dir = repo_root / build_context["workingDirectory"]
        compilation_only = subcommand == "build" or (
            subcommand == "b" and _default_cargo_build_alias(working_dir, child_env, command)
        )
        cargo_options = command[:command.index("--")] if "--" in command else command
        has_message_format = any(
            arg == "--message-format" or arg.startswith("--message-format=") for arg in cargo_options
        )
        if freeze_bundle_dir is not None and subcommand not in (
            SOURCE_MIRROR_SUBCOMMANDS | {"run", "r", "test", "t", "bench"}
        ):
            raise ValueError("--freeze-bundle requires a Cargo command that supports artifact messages")
        # Implicit freezing must neither alter valid non-build options nor
        # redirect the stdout of an application launched by Cargo.
        freeze = freeze_bundle_dir is not None or (
            compilation_only and not has_message_format
            and (skipped is None or (external and not (repo_root / ".git").exists()))
        )
        if not freeze and subcommand in {"build", "b"}:
            print(
                "Build advisory: this Cargo build leaves mutable lane outputs. For behavioral "
                "verification, use --freeze-bundle NEW_DIR: it builds from a snapshot of the "
                "source, so other sessions' edits cannot reach it, and you run the frozen copy.",
                file=sys.stderr,
            )
        capture_started = time.perf_counter()
        source = None
        gaps = []
        # A sealed snapshot cannot move, so only it needs a closure proof before
        # relocation. A checkout that other sessions edit is copied as it is:
        # an input the copy lacks fails that build, and nothing it reads moves.
        sealed = external and not (repo_root / ".git").exists()
        snapshot_unqualified = skipped is None and (source_mirror == "always" or not sealed)
        if skipped is None and source_mirror == "never":
            print(
                "Build advisory: --source-mirror never does not apply to --freeze-bundle in a shared "
                "checkout; the bundle is built from a snapshot of the source.",
                file=sys.stderr,
            )
        if freeze or skipped is None:
            gaps = _frozen_source_gaps(working_dir, child_env, command)
            selected_manifest = build_context.get("selectedManifest")
            layout = None
            if not gaps:
                layout = _cargo_source_layout(Path(os.path.abspath(repo_root)), selected_manifest)
                gaps = _source_qualification_gaps(layout)
            if freeze or not gaps or snapshot_unqualified:
                source = _source_manifest(
                    repo_root, materialize_internal_file_links=materialize_internal_file_links,
                    selected_manifest=selected_manifest, qualify=not gaps, for_relocation=skipped is None, _layout=layout,
                )
                _require_captured_manifest(repo_root, build_context, source)
                gaps.extend(gap for gap in source.gaps if gap not in gaps)
        source_qualified = not gaps
        if skipped is None:
            blocker = (
                next((gap for gap in gaps if any(marker in gap for marker in RELOCATION_GAP_MARKERS)), None)
                if snapshot_unqualified else (gaps[0] if gaps else None)
            )
            if blocker is not None:
                skipped = blocker
            else:
                relocated, skipped = _relocated_cargo_env(child_env, working_dir, command)
                if relocated is not None:
                    child_env = relocated
                    build_context = cargo_build_context(repo_root, command, child_env)
                    if materialize_internal_file_links:
                        build_context["sourceMaterialization"] = "verified_relative_internal_file_links"
                    build_context["mirrorIdentity"] = source_root_identity(mirrors_root)
            if skipped is not None:
                if source_mirror == "always":
                    raise ValueError(f"--source-mirror always: {skipped}; use --source-mirror never to build in place")
                if freeze_bundle_dir is None:
                    freeze = (
                        compilation_only and not has_message_format
                        and external and not (repo_root / ".git").exists()
                    )
        environment_digest = _frozen_environment_digest(child_env) if freeze else None
        rustc = (
            _rustc_identity(child_env, working_dir, command)
            if skipped is not None and (freeze or timing_path is not None) else None
        )
        if timing_path is not None:
            # Comparison and mixed-build workflows consume this source/tool
            # attestation as part of --timing-json.
            selected_manifest = build_context.get("selectedManifest")
            observed_source = source
            source_observation_error = None
            if observed_source is None:
                try:
                    observed_source = _source_manifest(
                        repo_root, selected_manifest=selected_manifest, for_relocation=True,
                    )
                except (OSError, ValueError) as error:
                    # Ordinary timing is observational; an uncapturable source
                    # must not turn a build that Cargo can run into a refusal.
                    source_observation_error = str(error)

            def selection_covered(capture: _SourceManifest | None, root: Path, selected: object) -> bool:
                return (capture is not None and _captures_selected_manifest(root, selected, capture)
                        and not any(marker in gap for gap in capture.gaps for marker in RELOCATION_GAP_MARKERS))

            timing_evidence = {
                "schemaVersion": 1,
                "sourceManifest": observed_source.summary() if observed_source is not None else None,
                "selectedManifest": selected_manifest,
                "selectedManifestCovered": selection_covered(observed_source, repo_root, selected_manifest),
                "sourceComparisonScope": "selected_inventory",
                **({"sourceObservationError": source_observation_error} if source_observation_error is not None else {}),
                "buildContext": dict(build_context),
                "rustc": rustc,
                "runnerSources": {
                    name: _file_sha256(REPO_ROOT / name) for name in (
                        "scripts/build/rust_build_status.py",
                        "scripts/build/rust_build_status_support.py",
                        "scripts/build/cargo_resources.py",
                        "scripts/build/rust_tool_env.py",
                        "scripts/common/file_digest.py",
                        "scripts/common/process_owner.py",
                        "scripts/common/tool_versions.py",
                    )
                },
                "machine": {
                    "platform": platform.platform(),
                    "architecture": platform.machine(),
                    "processor": platform.processor(),
                    "logicalProcessors": host_logical_processor_count(),
                    "physicalMemoryGiB": _physical_memory_gib(),
                },
                "sourceUnchanged": None,
                "captureMs": (time.perf_counter() - capture_started) * 1000,
            }
            record["timingEvidence"] = timing_evidence
        may_skip_execution = skipped is not None and compilation_only
        if freeze:
            if rebuild:
                cache_reuse["frozenBinary"].update(status="disabled", gate="explicit_rebuild")
            elif not may_skip_execution:
                cache_reuse["frozenBinary"].update(status="disabled", gate="execution_required")
            elif not source_qualified:
                cache_reuse["frozenBinary"].update(status="disabled", gate="compiled_source_closure")
                _reuse_decision(reuse_decisions, "compiled_source_closure", "missing_evidence",
                                candidate=repo_root, observed=gaps)
            elif rustc is None:
                cache_reuse["frozenBinary"].update(status="disabled", gate="compiler_identity_unavailable")
        queued_reuse_key = None

        def handoff_reused_bundle(reuse):
            if _source_manifest(
                repo_root, selected_manifest=build_context.get("selectedManifest")
            ).summary() != source.summary():
                _reuse_decision(reuse_decisions, "source_generation", "mismatch", candidate=repo_root)
                raise RuntimeError("source changed while verifying the frozen bundle; no bundle was handed off")
            require_current_reuse_context()
            bundle_dir, binaries = _reuse_bundle(reuse[0], reuse[1], freeze_bundle_dir)
            cache_reuse["frozenBinary"]["status"] = "hit"
            record.update(
                exitCode=0, status="complete", reusedFrom=str(reuse[0]),
                bundle={"dir": str(bundle_dir), "binaries": binaries},
            )
            print(
                f"Reused frozen bundle {bundle_dir}: exact source/settings match, "
                "no build (--rebuild builds anyway)",
                file=sys.stderr,
            )
            _report_bundle_receipt(bundle_dir)

        def require_current_reuse_context() -> None:
            current_context = cargo_build_context(repo_root, command, child_env)
            if materialize_internal_file_links:
                current_context["sourceMaterialization"] = "verified_relative_internal_file_links"
            if (current_context != build_context
                    or _rustc_identity(child_env, working_dir, command) != rustc):
                reason = "Cargo configuration or compiler changed during reuse lookup"
                _reuse_decision(reuse_decisions, "build_context", "mismatch", candidate=repo_root,
                                observed=reason)
                raise RuntimeError(f"{reason}; no bundle was handed off. Re-run to capture current inputs.")

        if freeze and source is not None and not rebuild and may_skip_execution and source_qualified and rustc is not None:
            cache_reuse["frozenBinary"]["status"] = "miss"
            queued_reuse_key = _reuse_key({
                "command": list(command),
                "sourceManifest": source.summary(),
                "buildContext": build_context,
                "rustc": rustc,
                "buildEnvironmentSha256": environment_digest,
                "sourceClosureVersion": SOURCE_CLOSURE_VERSION,
            })
            lookup_start = len(reuse_decisions)
            reuse = _newest_indexed_bundle(queued_reuse_key, reuse_decisions)
            if reuse is not None:
                handoff_reused_bundle(reuse)
                return 0
            cache_reuse["frozenBinary"]["status"] = _bundle_miss_status(reuse_decisions, lookup_start)
        source_identity = source_root_identity(repo_root)
        rank = None
        if skipped is None:
            source_identity = f"mirror:{source_root_identity(mirrors_root)}"
            assert source is not None
            rank = _mirror_slot_distance(mirrors_root, source.entries)
            # Expand by default, but honor an explicit warm-only request.
            if allow_cold_overflow is None:
                allow_cold_overflow = True
                if not sealed:
                    # Snapshots of one shared checkout queue like its in-place builds.
                    warm_wait_seconds = IN_PLACE_SIBLING_WAIT_SECONDS
            max_active_lanes = max_active_lanes or max_active_lanes_per_base(
                default=DEFAULT_MAX_ACTIVE_LANES_PER_BASE if sealed else IN_PLACE_MAX_ACTIVE_LANES_PER_BASE)
        else:
            record["sourceMirrorSkipped"] = skipped
            if allow_cold_overflow is None:
                # Callers pass long warm waits out of habit; in place they never
                # selected a sibling, so the contention threshold decides here.
                allow_cold_overflow = True
                warm_wait_seconds = IN_PLACE_SIBLING_WAIT_SECONDS
            if allow_cold_overflow:
                max_active_lanes = max_active_lanes or max_active_lanes_per_base(
                    default=IN_PLACE_MAX_ACTIVE_LANES_PER_BASE)
        admission = None
        if os.name == "nt" and _inherited_lease(child_env) is None:
            record["resources"] = {"schemaVersion": 1, "command": list(command), "status": "pending"}
            # Budget from the process's starting directory: the budget parser
            # applies Cargo's -C itself. A prospective mirror may not exist
            # yet; run_build rechecks the cap there after synchronization.
            resource_lease = BuildLease(child_env, True, record["resources"], cwd=launch_dir)
            if timing_evidence is not None:
                policy_source = record["resources"].get("policySource")
                timing_evidence["resourcePolicySource"] = policy_source
                if policy_source is not None:
                    timing_evidence["runnerSources"][policy_source["path"]] = policy_source["sha256"]

            def admission(path):
                resource_lease.cold = not _is_warm_lane_dir(path) or _lane_cache_affinity(_read_lane_build_context(path), build_context) == 2
                return resource_lease.acquire(wait=False)
        lane_wait_started = time.perf_counter()
        # Kept in the receipt even when the wait ends without a lane.
        record["laneReservation"] = {}
        with reserve_cargo_lane(
            repo_root=owner_root, requested_lane=requested_lane, command=command,
            lane_root=lane_root, lock_timeout_seconds=lock_timeout_seconds,
            warm_wait_seconds=warm_wait_seconds, allow_cold_overflow=bool(allow_cold_overflow),
            build_context=build_context, max_active_lanes=max_active_lanes,
            source_identity=source_identity, rank=rank, admit=admission,
            retry_admission=resource_lease.wait_for_retry if resource_lease is not None else None,
            progress=record["laneReservation"],
        ) as (resolved_lane, target_dir):
            record["laneAdmissionMs"] = (time.perf_counter() - lane_wait_started) * 1000
            record["laneWaitMs"] = max(0, record["laneAdmissionMs"] - record.get("resources", {}).get("resourceWaitMs", 0))
            cold_build = not _is_warm_lane_dir(target_dir) or _lane_cache_affinity(_read_lane_build_context(target_dir), build_context) == 2
            record.update(resolvedLane=resolved_lane, targetDir=str(target_dir))
            reservation = record["laneReservation"]
            if queued_reuse_key is not None and (
                reservation["passes"] or reservation["coordinationGraceExpiries"]
                or cache_reuse["frozenBinary"]["status"] == "unavailable"
            ):
                lookup_start = len(reuse_decisions)
                reuse = _newest_indexed_bundle(queued_reuse_key, reuse_decisions)
                cache_reuse["frozenBinary"]["status"] = _bundle_miss_status(reuse_decisions, lookup_start)
                if reuse is not None:
                    cache_reuse["frozenBinary"]["queuedHandoff"] = "not_attempted"
                    if resource_lease is not None:
                        record["resources"].update(status="complete", outcome="no_child_launched")
                        resource_lease.finish()
                    try:
                        handoff_reused_bundle(reuse)
                    except BaseException:
                        cache_reuse["frozenBinary"]["queuedHandoff"] = "failed"
                        raise
                    cache_reuse["frozenBinary"].update(hitAfterLaneAdmission=True, queuedHandoff="complete")
                    return 0
            if os.name == "nt":
                if cargo_needs_native_output_preflight(command):
                    record["nativeOutputPathPreflight"] = {
                        "representativeOutput": str(cargo_lane_native_output_path(target_dir, command, build_context)),
                        "maxUtf16Units": 259,
                    }
                else:
                    record["nativeOutputPathPreflight"] = {"status": "not_applicable"}
            record["sourceRoot"] = source_root_identity(repo_root)
            print(f"Cargo lane {resolved_lane}: {target_dir}", file=sys.stderr)
            build_root, child_cwd, state_path = repo_root, None, None
            mirror = mirror_entries = None
            if skipped is None:
                mirror_state = _mirror_state_path(mirrors_root, target_dir)
                build_root = mirror_state.with_suffix("")
                try:
                    state = json.loads(mirror_state.read_text(encoding="utf-8"))
                except (OSError, ValueError):
                    state = {}
                not_before_ns = state.get("lastBuildEndedNs", 0) if isinstance(state, dict) else 0
                selected_manifest = build_context.get("selectedManifest")
                initial_capture = source
                assert initial_capture is not None
                for _ in range(3):
                    mirror = sync_source_mirror(
                        repo_root, build_root,
                        not_before_ns=not_before_ns if isinstance(not_before_ns, int) else 0,
                        materialize_internal_file_links=materialize_internal_file_links,
                        selected_manifest=selected_manifest,
                    )
                    mirror_entries = mirror.pop("entries")
                    snapshot = mirror.pop("manifest")
                    if sealed and snapshot.summary() != initial_capture.summary():
                        raise RuntimeError("sealed source changed during mirror synchronization; Cargo was not started")
                    observed = _source_manifest(
                        repo_root, materialize_internal_file_links=materialize_internal_file_links,
                        selected_manifest=selected_manifest, for_relocation=True,
                    )
                    if snapshot.summary() == observed.summary():
                        break
                else:
                    raise RuntimeError("source changed during mirror synchronization; Cargo was not started")
                # A waiting live checkout may advance, but don't compile a
                # capture that disagrees with its independent readback.
                _require_captured_manifest(repo_root, build_context, observed)
                blocker = next((gap for gap in observed.gaps
                                if any(marker in gap for marker in RELOCATION_GAP_MARKERS)), None)
                if blocker is not None:
                    raise RuntimeError(f"source is no longer eligible for relocation: {blocker}; Cargo was not started")
                state_path = mirror_state
                if observed.summary() != initial_capture.summary():
                    source_qualified = False
                    record["sourceSnapshot"] = {"supersededCapture": initial_capture.summary()}
                    source = observed
                    if timing_evidence is not None:
                        timing_evidence["sourceManifest"] = source.summary()
                record["sourceMirror"] = mirror
                if snapshot_unqualified:
                    snapshot_root = build_root
                child_cwd = build_root / os.path.relpath(launch_dir.resolve(), repo_root.resolve())
                # Attest at the actual launch cwd with the pinned selector.
                # A failed compiler probe remains unknown, never the original
                # directory's observation passed off as a mirror identity.
                if freeze or timing_evidence is not None:
                    rustc = _rustc_identity(child_env, child_cwd, command, relocated=True)
                if timing_evidence is not None:
                    timing_evidence["rustc"] = rustc
                print(
                    f"Source mirror {build_root}: rewrote {mirror['written']} of "
                    f"{mirror['files']} files, removed {mirror['removed']} "
                    f"({mirror['syncMs']} ms)",
                    file=sys.stderr,
                )
            elif source_mirror != "never" and external:
                print(f"Source mirror skipped: {skipped}", file=sys.stderr)
            # An exported target directory fragments compiler-cache keys.
            child_env.pop("CARGO_TARGET_DIR", None)
            child_env.pop("CODEX_CARGO_LANE_TARGET_DIR", None)
            child_env.pop("CODEX_CARGO_LANE_OWNER_PID", None)
            child_env["CODEX_CARGO_LANE_OWNER_PID"] = str(os.getpid())
            child_env["CODEX_CARGO_LANE_TARGET_DIR"] = str(target_dir)
            child_command = _cargo_command_with_target_dir(command, target_dir)
            if not Path(child_command[0]).parent.name:
                program = shutil.which(child_command[0], path=child_env.get("PATH"))
                if program is not None:
                    child_command[0] = program
            try:
                request_cargo_lane_maintenance(owner_root, target_dir.parent)
            except OSError as error:
                print(f"warning: could not request Cargo maintenance: {error}", file=sys.stderr)
            messages_path = None
            messages_owned = False
            messages_identity = None
            message_issues: dict[str, int] = {}
            cargo_options = child_command[:child_command.index("--")] if "--" in child_command else child_command
            timing_diagnostics = (timing_path is not None and _lane_compile_kind(command) is not None
                                  and not any(arg == "--message-format" or arg.startswith("--message-format=")
                                              for arg in cargo_options))
            if freeze or observe_units or timing_diagnostics:
                capture_option = "--observe-units" if observe_units else "--freeze-bundle" if freeze else "--timing-json"
                child_command = _cargo_command_with_message_format(
                    child_command, capture_option, structured_diagnostics=timing_path is not None,
                )
                messages_path = target_dir / f".cargo-messages-{uuid.uuid4().hex}.jsonl"
            check_inputs = None
            if messages_path is not None and observe_units and (
                subcommand == "check" or (
                    subcommand == "c" and _default_cargo_build_alias(working_dir, child_env, command, name="c")
                )
            ):
                record["checkInputs"] = {
                    "status": "unavailable", "reason": "check_input_capture_not_completed",
                    "restartFilteringEligible": False,
                }
                check_inputs = CheckInputTracker(
                    Path.cwd() if child_cwd is None else Path(child_cwd),
                    target_dir, build_context, messages_path.stem, child_command,
                    repo_root=build_root, env=child_env, relocated=child_cwd is not None,
                )
                for name in ("scripts/build/cargo_check_inputs.py", "scripts/build/cargo_check_events.py"):
                    timing_evidence["runnerSources"][name] = _file_sha256(REPO_ROOT / name)
            elif observe_units:
                record["checkInputs"] = {
                    "status": "unavailable" if subcommand == "c" else "not_applicable",
                    "reason": ("Cargo's c alias could not be authenticated as check" if subcommand == "c"
                               else "check-input evidence applies only to Cargo check"),
                    "restartFilteringEligible": False,
                }
            try:
                if check_inputs is not None:
                    check_inputs.start_controls()
                with (
                    messages_path.open("x", encoding="utf-8")
                    if messages_path is not None
                    else open(os.devnull, "w", encoding="utf-8")
                ) as messages, ExitStack() as output_stack:
                    if messages_path is not None:
                        messages_owned = True
                        output_stack.enter_context(_follow_cargo_messages(
                            messages_path, diagnostics=timing_path is not None, issues=message_issues,
                            runtime_stdout=subcommand in {"run", "r", "test", "t", "bench"},
                        ))
                    cache_reuse["cargoFreshness"].update(
                        status="not_observed", cause="Cargo freshness reasons were not captured",
                    )
                    cache_reuse["compilerCache"].update(
                        status="not_observed",
                        cause="no invocation-scoped compiler-cache receipt; shared cache counters cannot attribute this build",
                    )
                    cargo_started = time.perf_counter()
                    resource_options = {}
                    runner = run_owned
                    if os.name == "nt":
                        record.setdefault("resources", {})
                        runner = run_build
                        resource_options = {"cold": cold_build, "resource_record": record["resources"],
                                            "lane_wait_ms": record["laneWaitMs"], "lease": resource_lease}
                    try:
                        code = runner(
                            child_command, env=child_env, cwd=child_cwd,
                            prepare_sccache=True, check=False,
                            stdout=messages if messages_path is not None else sys.stdout,
                            stderr=sys.stderr,
                            **resource_options,
                        ).returncode
                        record["cargoExitCode"] = code
                        record["exitCode"] = code
                        if (messages_path is not None and resource_lease is not None
                                and resource_lease.diagnostic_retention is not None):
                            try:
                                opened = os.fstat(messages.fileno())
                            except OSError:
                                pass
                            else:
                                messages_identity = (opened.st_dev, opened.st_ino)
                    finally:
                        # The resource owner observes the child before settling
                        # its lease; lease/reporting failure can prevent return.
                        if record["cargoExitCode"] is None:
                            resource_exit = record.get("resources", {}).get("exitCode")
                            if isinstance(resource_exit, int):
                                record["cargoExitCode"] = resource_exit
                        record["cargoMs"] = (time.perf_counter() - cargo_started) * 1000
                        if (timing_evidence is not None and resource_lease is None
                                and "policySource" in record.get("resources", {})):
                            policy_source = record["resources"]["policySource"]
                            timing_evidence["resourcePolicySource"] = policy_source
                            if policy_source is not None:
                                timing_evidence["runnerSources"][policy_source["path"]] = policy_source["sha256"]
                link_artifacts: list[dict[str, object]] = []
                artifact_evidence = {} if freeze or observe_units else None
                failure = None
                if code != 0 and messages_path is not None:
                    failure = record["failureAttribution"] = {
                        "kind": "cargo_failed_without_compiler_diagnostic",
                        "requestedPackages": build_context.get("packages") or [],
                    }
                if code == 0 and (freeze or observe_units) and message_issues.get("oversized"):
                    raise ValueError("Cargo output included an oversized record; artifact evidence is incomplete")
                if check_inputs is not None:
                    check_inputs.finish_controls()
                executables = (
                    _cargo_executables(messages_path, cache_reuse["cargoFreshness"],
                        link_crates=record_link_crates if code == 0 else (),
                        link_artifacts=link_artifacts, observe_units=timing_path is not None,
                        failure=failure, check_inputs=check_inputs, input_evidence=artifact_evidence,
                        retain_artifacts=timing_path is not None)
                    if messages_path is not None else []
                )
                if check_inputs is not None:
                    record["checkInputs"] = check_inputs.summary(code)
                if (code == 0 and (freeze_bundle_dir is not None or observe_units or (freeze and executables))
                        and (artifact_evidence is None or not artifact_evidence["finished"])):
                    raise ValueError("Cargo did not report a successful terminal build event; evidence was not captured")
                if code == 0 and set(record_link_crates) != {row["crate"] for row in link_artifacts}:
                    raise ValueError("requested link crates missing from actual Cargo artifacts")
                if code == 0:
                    if _lane_compile_kind(command) is not None:
                        _observe_lane_duration(
                            target_dir, "cold" if cold_build else "warm",
                            (time.perf_counter() - lane_wait_started) - record["laneAdmissionMs"] / 1000,
                            reuse_samples=_read_lane_build_context(target_dir) == build_context,
                        )
                    try:
                        (target_dir / ".lane-build-context.json").write_text(
                            json.dumps(build_context, indent=2) + "\n", encoding="utf-8"
                        )
                    except OSError as error:
                        print(f"warning: could not record lane build context: {error}", file=sys.stderr)
                if code == 0 and freeze and (freeze_bundle_dir is not None or executables):
                    assert source is not None and messages_path is not None
                    capture_started = time.perf_counter()
                    current, changed = _frozen_source_drift(build_root, source, build_context)
                    manifest = current.summary()
                    if timing_evidence is not None and (skipped is not None or snapshot_root is not None):
                        if timing_evidence["selectedManifestCovered"]:
                            timing_evidence["sourceUnchanged"] = manifest == timing_evidence["sourceManifest"]
                        timing_evidence["captureMs"] += (time.perf_counter() - capture_started) * 1000
                    source_drift = None
                    config_changes = []
                    launch_configs = build_context["configs"]
                    if skipped is not None:
                        end_configs = cargo_build_context(repo_root, command, child_env)["configs"]
                        config_changes = sorted(
                            path for path in launch_configs.keys() | end_configs.keys()
                            if (path not in launch_configs or path not in end_configs
                                or launch_configs[path] != end_configs[path])
                        )
                    if changed or config_changes:
                        # The mirror belongs to this lane; nothing else may write it.
                        compiled, basis = (
                            _compiled_input_drift(build_root, changed, artifact_evidence, executables,
                                                  config_paths=tuple(launch_configs))
                            if skipped is not None else (changed, "the source mirror is owned by this lane")
                        )
                        if config_changes:
                            compiled = sorted(set(compiled) | set(config_changes))
                            basis = "Cargo configuration or toolchain files changed"
                        if compiled:
                            # Only pure compilations may run twice; never a launched program or test.
                            if (skipped is not None and subcommand in SOURCE_MIRROR_SUBCOMMANDS
                                    and len(source_rebuilds) < FROZEN_SOURCE_REBUILDS):
                                raise _CompiledInputsChanged(compiled, basis, record.get("cargoMs"))
                            raise RuntimeError(
                                "source changed during the build; no bundle was frozen. "
                                + (f"Compiled inputs changed during each of {len(source_rebuilds) + 1} builds; "
                                   if source_rebuilds else "Changed compiled inputs: ")
                                + f"{_path_preview(compiled)} ({basis}). "
                                "Coordinate source writes or use an isolated source workspace."
                            )
                        # Nothing this invocation compiled moved, so the binary is still
                        # exactly the pre-build capture's. Bind the receipt to that capture,
                        # never to the later checkout, and keep the excluded paths as evidence.
                        manifest = source.summary()
                        source_drift = {
                            "ignoredPaths": changed[:SOURCE_DRIFT_PATH_LIMIT],
                            "ignoredPathCount": len(changed),
                            "postBuildSourceManifest": current.summary(),
                            "basis": basis,
                        }
                        record["sourceDrift"] = source_drift
                        print(
                            f"Build advisory: {len(changed)} source path(s) changed during the build "
                            f"({_path_preview(changed)}); none is a compiled input of this build, so the "
                            "bundle is frozen for the pre-build source manifest.",
                            file=sys.stderr,
                        )
                    if skipped is None and snapshot_unqualified:
                        escaped = _snapshot_escapes(repo_root, build_root, target_dir, executables)
                        if escaped:
                            raise RuntimeError(
                                "the build read source outside its snapshot; no bundle was frozen: "
                                + _path_preview(escaped)
                            )
                    bundle_dir = freeze_bundle_dir
                    if bundle_dir is None and executables:
                        store = bundle_store_root()
                        try:
                            max_age = float(os.environ.get("CODEX_CARGO_LANE_MAX_AGE_DAYS", "7"))
                        except ValueError:
                            max_age = 7.0
                        _prune_bundle_store(store, max_age_days=max(1.0, max_age))
                        bundle_dir = store / f"{manifest['sha256'][:16]}-{uuid.uuid4().hex[:8]}"
                    if bundle_dir is not None:
                        if not executables and not link_artifacts:
                            raise ValueError(
                                "--freeze-bundle requires a Cargo executable or a captured link artifact; "
                                "build a binary or use --record-link-crate to capture a library"
                            )
                        capture_started = time.perf_counter()
                        with _freeze_bundle_publication(bundle_dir, [*executables,
                            *(Path(row["cargoPath"]) for row in link_artifacts)]) as (staging, frozen):
                            binaries = frozen[:len(executables)]
                            links = [{**row, **identity} for row, identity in
                                     zip(link_artifacts, frozen[len(executables):])]
                            record["linkArtifactCaptureMs"] = (time.perf_counter() - capture_started) * 1000
                            receipt = {
                                "version": BUNDLE_RECEIPT_VERSION,
                                "createdUtc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                                "command": list(command),
                                "exitCode": code,
                                "sourceRoot": str(repo_root),
                                "buildRoot": str(build_root),
                                "sourceManifest": manifest,
                                **({"sourceDrift": source_drift} if source_drift is not None else {}),
                                "buildContext": build_context,
                                "rustc": rustc,
                                "buildEnvironmentSha256": environment_digest,
                                **({"sourceClosureVersion": SOURCE_CLOSURE_VERSION}
                                   if source_qualified and may_skip_execution and rustc is not None else {}),
                                "resolvedLane": resolved_lane,
                                "targetDir": str(target_dir),
                                "binaries": binaries,
                                **({"managedBundleOwner": _managed_bundle_owner(staging)}
                                   if freeze_bundle_dir is None else {}),
                                **({"linkArtifacts": links, "sourceFiles": mirror_entries if skipped is None else source.entries}
                                   if record_link_crates else {}),
                            }
                            _write_receipt(staging, receipt)
                        _index_published_bundle(bundle_dir, receipt)
                        record["bundle"] = {"dir": str(bundle_dir), "binaries": binaries}
                        print(
                            f"Frozen bundle {bundle_dir}: {len(binaries)} executables"
                            + (f"; use it, not the shared {target_dir}" if skipped is None else ""),
                            file=sys.stderr,
                        )
                        _report_bundle_receipt(bundle_dir)
            except CleanupFailed:
                with _cargo_finalization(record) as phase, phase("quarantine marker"):
                    (target_dir / ".lane-cleanup-unconfirmed").write_text(
                        "Process cleanup was not confirmed; inspect descendants before removing this quarantine.\n"
                    )
                raise
            finally:
                with _cargo_finalization(record) as phase:
                    with phase("close input controls"):
                        if check_inputs is not None:
                            check_inputs.close()
                    if state_path is not None:
                        # Later rewrites must postdate this build's compilations.
                        # Entries let the next snapshot pick its nearest slot.
                        with phase("mirror state"):
                            state_path.write_text(json.dumps({
                                "targetDir": str(target_dir),
                                "lastBuildEndedNs": time.time_ns(),
                                "manifestSha256": mirror["sha256"],
                                "sourceRoot": str(repo_root),
                                "entries": mirror_entries,
                            }) + "\n", encoding="utf-8")
                    with phase("Cargo output custody"):
                        if messages_owned:
                            assert messages_path is not None
                            if message_issues:
                                record["cargoMessageIssues"] = message_issues
                            if (sys.exception() is not None or record.get("secondaryFailures")
                                    or record["cargoExitCode"] not in (None, 0) or message_issues):
                                # Preserve the complete producer output when rendering
                                # could not explain a failure or frame every record.
                                record["retainedCargoMessages"] = str(messages_path)
                                issue_summary = f" ({json.dumps(message_issues)})" if message_issues else ""
                                print(f"Cargo message log retained: {messages_path}{issue_summary}", file=sys.stderr)
                            else:
                                try:
                                    messages_path.unlink(missing_ok=True)
                                except OSError as error:
                                    record["retainedCargoMessages"] = str(messages_path)
                                    print(f"warning: Cargo message log retained: {messages_path}: {error}", file=sys.stderr)
            if (messages_path is not None and messages_identity is not None
                    and record.get("retainedCargoMessages") == str(messages_path)
                    and not message_issues and not record.get("secondaryFailures")
                    and resource_lease is not None and resource_lease.diagnostic_retention is not None):
                _qualify_retained_cargo_messages(
                    messages_path, messages_identity, resource_lease.diagnostic_retention,
                )
            record["status"] = "complete" if code == 0 else "failed"
            return code
    except KeyboardInterrupt:
        record.update(exitCode=130, status="interrupted", error="Cargo lane run interrupted")
        # Keep cancellation visible while the same finally block releases
        # resources and publishes the terminal timing record.
        raise
    except _CompiledInputsChanged as drift:
        record.update(exitCode=None, status="retrying", error=str(drift))
        raise
    except (CargoLanesRootValidationError, OSError, RuntimeError, ValueError) as error:
        # Match main's runner-failure status, retaining the child result separately.
        # Cargo success alone does not prove freezing/provenance/cleanup succeeded.
        record.update(exitCode=2, status="failed", error=str(error))
        raise
    finally:
        with _cargo_finalization(record) as phase:
            with phase("build reuse diagnostic"):
                print("Build reuse: " + json.dumps({
                    key: _cache_evidence_summary(value, evidence_path=timing_path)
                    for key, value in cache_reuse.items()
                }), file=sys.stderr)
            with phase("resource lease finalization"):
                if resource_lease is not None and not resource_lease.finished:
                    record["resources"]["status"] = "failed"
                    record["resources"].setdefault(
                        "error", str(sys.exception()) if sys.exception() is not None else "no Cargo child was launched",
                    )
                    resource_lease.finish(quarantined=isinstance(sys.exception(), CleanupFailed))
            with phase("timing receipt"):
                retry = sys.exception()
                if isinstance(retry, _CompiledInputsChanged):
                    retry.attempt.update(
                        reason="compiled_inputs_changed",
                        totalMs=(time.perf_counter() - started) * 1000,
                        laneAdmissionMs=record.get("laneAdmissionMs"),
                        laneWaitMs=record.get("laneWaitMs"),
                        cargoExitCode=record["cargoExitCode"],
                        resourceReceipt=record.get("resources", {}).get("receiptPath"),
                        retainedCargoMessages=record.get("retainedCargoMessages"),
                    )
                    if record.get("secondaryFailures"):
                        retry.attempt["secondaryFailures"] = record["secondaryFailures"]
                    record["sourceRebuilds"] = [*source_rebuilds, retry.attempt]
                reservation = record.get("laneReservation")
                if reservation and reservation.get("phase") not in (None, "reserved"):
                    # The wait ended without a lane; time the phase it ended in.
                    reservation["openPhaseMs"] = (time.time() - reservation["phaseEnteredAt"]) * 1000
                if timing_path is not None:
                    if (timing_evidence is not None and timing_evidence["selectedManifestCovered"]
                            and timing_evidence["sourceUnchanged"] is None):
                        capture_started = time.perf_counter()
                        try:
                            root = snapshot_root or repo_root
                            selected = build_context.get("selectedManifest")
                            if source is None:
                                selected = cargo_build_context(repo_root, command, child_env).get("selectedManifest")
                            after = _source_manifest(
                                root,
                                materialize_internal_file_links=(
                                    materialize_internal_file_links and snapshot_root is None),
                                selected_manifest=selected, for_relocation=source is None,
                            )
                            timing_evidence["postBuildSelectedManifestCovered"] = selection_covered(after, root, selected)
                            timing_evidence["postBuildSelectedManifest"] = selected
                            if timing_evidence["postBuildSelectedManifestCovered"]:
                                timing_evidence["sourceUnchanged"] = (
                                    selected == timing_evidence["selectedManifest"]
                                    and after.summary() == timing_evidence["sourceManifest"]
                                )
                        except (OSError, ValueError) as error:
                            timing_evidence["sourceObservationError"] = str(error)
                        timing_evidence["captureMs"] += (time.perf_counter() - capture_started) * 1000
                    ended = time.perf_counter()
                    record["totalMs"] = (ended - started) * 1000
                    record["taskTotalMs"] = (ended - task_started) * 1000
                    if isinstance(retry, _CompiledInputsChanged):
                        retry.attempt["totalMs"] = record["totalMs"]
                    write_json_atomic(timing_path, record)


def is_protected_target_dir_name(name: str) -> bool:
    return name in PROTECTED_TARGET_DIR_NAMES or any(
        name.startswith(prefix) for prefix in PROTECTED_TARGET_DIR_PREFIXES
    )


def is_cargo_artifact_dir(path: Path) -> bool:
    return (
        (path / ".fingerprint").is_dir()
        and (path / "deps").is_dir()
        and ((path / "build").is_dir() or (path / "incremental").is_dir())
    ) or _has_build_unit_fingerprint(path)


def _has_build_unit_fingerprint(path: Path) -> bool:
    # Newer Cargo build-dir layout (default in Cargo 1.100; 1.99.1 lanes use the
    # older one): per-unit fingerprints live in build/<package>/<hash>/fingerprint,
    # with no .fingerprint/ or deps/. The older layout has none there.
    try:
        return any(
            (unit / "fingerprint").is_dir()
            for package in (path / "build").iterdir() if package.is_dir()
            for unit in package.iterdir()
        )
    except OSError:
        return False


def is_stray_cargo_target_dir(path: Path) -> bool:
    if is_protected_target_dir_name(path.name):
        return False
    if is_cargo_artifact_dir(path):
        return True
    return any(
        is_cargo_artifact_dir(path / profile)
        for profile in ("debug", "release", "dev-small")
    )


def stray_cargo_target_dirs(*, repo_root: Path = REPO_ROOT) -> list[Path]:
    target_root = repo_root / "codex-rs" / "target"
    if not target_root.is_dir():
        return []
    return sorted(
        path
        for path in target_root.iterdir()
        if path.is_dir()
        and not path.is_symlink()
        and not is_windows_junction(path)
        and is_stray_cargo_target_dir(path)
    )


def lane_last_used_mtime(path: Path) -> float:
    stamp = path / LANE_LAST_USED_STAMP
    try:
        observation = stamp.stat()
        if stat.S_ISREG(observation.st_mode):
            return observation.st_mtime
    except OSError:
        pass
    # Without the marker, the directory's own NTFS mtime only reflects
    # immediate-child churn, never rebuilds under debug/deps/... — so a
    # frequently-used markerless lane would look creation-era old. Take the
    # newest of the dir itself, cargo's per-build .rustc_info.json, and the
    # immediate children (profile dirs are recreated/renamed by builds).
    candidates = [path]
    candidates.extend(
        path / name for name in (".rustc_info.json", ".cargo-lock", "CACHEDIR.TAG")
    )
    try:
        candidates.extend(path.iterdir())
    except OSError:
        pass
    newest = 0.0
    for candidate in candidates:
        try:
            newest = max(newest, candidate.stat().st_mtime)
        except OSError:
            continue
    # A concurrent GC may remove a lane after the directory snapshot was
    # collected. Treat a vanished lane as oldest instead of failing diagnostics.
    return newest


def existing_lane_dirs(lane_root: Path) -> list[Path]:
    if not lane_root.exists():
        return []
    # Junctions are not symlinks to Path.is_symlink(); pruning through one
    # would delete its target (possibly another, active lane) or abort on the
    # containment check when it points outside the root.
    # Trash trees are already detached from their lane name; treating them as
    # lanes misreports them and makes each prune rename them again.
    return sorted(
        path
        for path in lane_root.iterdir()
        if path.is_dir()
        and LANE_TRASH_RE.search(path.name) is None
        and not is_indirect_directory(path)
    )


def lane_trash_dirs(lane_root: Path) -> list[Path]:
    try:
        return sorted(
            path
            for path in lane_root.iterdir()
            if LANE_TRASH_RE.search(path.name) is not None and path.is_dir()
        )
    except OSError:
        return []


def is_windows_junction(path: Path) -> bool:
    junction_probe = getattr(path, "is_junction", None)
    if callable(junction_probe):
        try:
            return bool(junction_probe())
        except OSError:
            return False
    try:
        return path.is_dir() and bool(
            os.lstat(path).st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
        )
    except (OSError, AttributeError):
        return False


def is_indirect_directory(path: Path) -> bool:
    return path.is_symlink() or is_windows_junction(path)


def env_active_lane_names(env: Mapping[str, str] = os.environ) -> set[str]:
    raw = env.get("CODEX_CARGO_LANE_ACTIVE_NAMES", "")
    active = set()
    for chunk in raw.replace(",", ";").split(";"):
        name = chunk.strip()
        if name:
            active.add(name)
    return active


def is_timestamped_lane(name: str) -> bool:
    return TIMESTAMPED_LANE_RE.match(name) is not None


def warm_lane_base(name: str) -> str:
    if match := TIMESTAMPED_LANE_RE.match(name):
        return match.group("base")
    if match := LANE_SUFFIX_RE.match(name):
        return match.group("base")
    return name


def warm_lane_rank(name: str) -> int:
    if match := LANE_SUFFIX_RE.match(name):
        try:
            return int(match.group("suffix"))
        except ValueError:
            return 0
    return 0


def protected_warm_lanes(
    lane_dirs: Sequence[Path],
    *,
    keep_warm_per_base: int,
    lane_mtime: Callable[[Path], float] | None = None,
) -> set[str]:
    if keep_warm_per_base <= 0:
        return set()

    lane_mtime = lane_last_used_mtime if lane_mtime is None else lane_mtime
    grouped: dict[tuple[Path, str], list[Path]] = {}
    for path in lane_dirs:
        if is_timestamped_lane(path.name) or not _is_warm_lane_dir(path):
            continue
        base = warm_lane_base(path.name)
        alternate = path.with_name(path.name.swapcase())
        try:
            # Prove the filesystem aliases casing before sharing a deletion
            # quota. Even Windows may host a case-sensitive lane directory.
            if alternate.name != path.name and path.samefile(alternate):
                base = base.casefold()
        except OSError:
            pass
        grouped.setdefault((path.parent, base), []).append(path)

    protected: set[str] = set()
    for lanes in grouped.values():
        ranked = sorted(
            lanes,
            key=lambda path: (
                -lane_mtime(path),
                warm_lane_rank(path.name),
                path.name.casefold(),
                path.name,
            ),
        )
        protected.update(str(path) for path in ranked[:keep_warm_per_base])
    return protected


def prunable_lane_dirs(
    *,
    repo_root: Path = REPO_ROOT,
    processes: Sequence[RustProcess] | None = None,
    snapshot: BuildStatusSnapshot | None = None,
    keep_warm_per_base: int = DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    max_age_days: float | None = DEFAULT_PRUNE_MAX_AGE_DAYS,
    max_lane_bytes: int | None = None,
    max_total_lane_bytes: int | None = None,
    max_total_target_bytes: int | None = None,
    now_timestamp: float | None = None,
    lane_mtime: Callable[[Path], float] | None = None,
    lane_size: Callable[[Path], tuple[int, int]] | None = None,
    size_workers: int = DEFAULT_LANE_SIZE_WORKERS,
    _report_warm_protection: tuple[Sequence[Path], set[str]] | None = None,
) -> list[Path]:
    lane_roots = cargo_lanes_roots(repo_root, validate=True)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
    )
    # Every prune, plan and report selects through here. Without process
    # evidence, "no activity seen" is a guess and must not authorize deletion.
    if snapshot.process_scan_error is not None:
        raise RustProcessScanError(
            "refusing to select Cargo lanes for pruning; lane activity is "
            f"unverified: {snapshot.process_scan_error}"
        )
    lane_dirs = [path for path in snapshot.stale_lanes if path.parent in lane_roots]
    for path in lane_dirs:
        if path not in snapshot._lane_generations:
            snapshot._lane_generations[path] = _lane_prune_generation(path)
    if _report_warm_protection is not None and lane_dirs == _report_warm_protection[0]:
        protected = _report_warm_protection[1]
    else:
        protected = protected_warm_lanes(
            lane_dirs,
            keep_warm_per_base=keep_warm_per_base,
            lane_mtime=snapshot.lane_mtime,
        )
    lane_dirs = [path for path in lane_dirs if _has_prunable_cargo_cache(path)]
    now = time.time() if now_timestamp is None else now_timestamp
    prunable: set[Path] = set()
    size_candidates: list[Path] = []
    effective_max_total_lane_bytes = max_total_lane_bytes
    if max_total_target_bytes is not None:
        non_lane_size_bytes, _errors = snapshot.non_lane_size(
            lane_roots[0], size_workers=size_workers
        )
        target_lane_budget = max(0, max_total_target_bytes - non_lane_size_bytes)
        effective_max_total_lane_bytes = (
            target_lane_budget
            if effective_max_total_lane_bytes is None
            else min(effective_max_total_lane_bytes, target_lane_budget)
        )

    for path in lane_dirs:
        if is_timestamped_lane(path.name):
            prunable.add(path)
            continue
        if (
            max_age_days is not None
            and now - snapshot.lane_mtime(path) > max_age_days * 86400
        ):
            prunable.add(path)
            continue
        if keep_warm_per_base > 0 and str(path) not in protected:
            prunable.add(path)
            continue
        if max_lane_bytes is not None:
            size_candidates.append(path)
            continue
        if (
            keep_warm_per_base <= 0
            and max_age_days is None
            and max_lane_bytes is None
            and effective_max_total_lane_bytes is None
        ):
            prunable.add(path)

    if max_lane_bytes is not None and size_candidates:
        for path, (size_bytes, _errors) in snapshot.lane_sizes(
            size_candidates,
            size_workers=size_workers,
            lane_size=lane_size,
        ).items():
            if size_bytes > max_lane_bytes:
                prunable.add(path)

    if effective_max_total_lane_bytes is not None and snapshot.lane_dirs:
        lane_sizes = snapshot.lane_sizes(
            [path for path in snapshot.lane_dirs if path.parent in lane_roots],
            size_workers=size_workers,
            lane_size=lane_size,
        )
        projected_total_bytes = sum(
            size_bytes for size_bytes, _errors in lane_sizes.values()
        )
        reclaimable = directory_sizes_bytes(
            lane_dirs, size_workers=size_workers, size_func=_reclaimable_cargo_cache_size,
        )
        projected_total_bytes -= sum(reclaimable[path][0] for path in prunable)
        if projected_total_bytes > effective_max_total_lane_bytes:
            lru_candidates = sorted(
                (path for path in lane_dirs if path not in prunable),
                key=lambda path: (
                    snapshot.lane_mtime(path),
                    path.name.casefold(),
                    path.name,
                ),
            )
            for path in lru_candidates:
                prunable.add(path)
                projected_total_bytes -= reclaimable[path][0]
                if projected_total_bytes <= effective_max_total_lane_bytes:
                    break

    return sorted(prunable)


def _inspect_deferred_trash(path: Path) -> tuple[tuple[int, int] | None, str | None]:
    try:
        info = _lane_path_observation(path)
        if info is None:
            return None, None
        if _observation_is_indirect(info) or not stat.S_ISDIR(info.st_mode):
            return None, "indirect-or-not-directory"
        if _lane_path_observation(path / ".lane-cleanup-unconfirmed") is not None:
            return None, "unconfirmed-cleanup"
        if cargo_lock_is_busy(path) or lane_active_lock_is_held(path):
            return None, "active-or-uninspectable-lock"
        if (_lane_path_observation(path / "test-runner-logs") is not None
                or any(child.name.casefold().startswith(".cargo-messages-") for child in path.iterdir())):
            return None, "retained-validation-evidence"
        if _has_cargo_layout_lock(path) or next(_prunable_cargo_profiles(path), None) is not None:
            return None, "retained-cargo-lock-inode"
        return (info.st_dev, info.st_ino), None
    except OSError:
        return None, "uninspectable"


def _deferred_trash_selection(
    lane_roots: Sequence[Path],
) -> tuple[dict[Path, tuple[int, int]], list[dict[str, str]]]:
    selected, excluded = {}, []
    for root in lane_roots:
        for path in lane_trash_dirs(root):
            identity, reason = _inspect_deferred_trash(path)
            if identity is not None:
                selected[path] = identity
            elif reason is not None:
                excluded.append({"path": str(path), "reason": reason})
    return selected, excluded


def prune_stale_lanes(
    *,
    repo_root: Path = REPO_ROOT,
    processes: Sequence[RustProcess] | None = None,
    snapshot: BuildStatusSnapshot | None = None,
    dry_run: bool = False,
    keep_warm_per_base: int = DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    max_age_days: float | None = DEFAULT_PRUNE_MAX_AGE_DAYS,
    max_lane_bytes: int | None = None,
    max_total_lane_bytes: int | None = None,
    max_total_target_bytes: int | None = None,
    now_timestamp: float | None = None,
    lane_mtime: Callable[[Path], float] | None = None,
    lane_size: Callable[[Path], tuple[int, int]] | None = None,
    size_workers: int = DEFAULT_LANE_SIZE_WORKERS,
) -> list[Path]:
    lane_roots = cargo_lanes_roots(repo_root, validate=True)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
    )
    deferred, excluded = _deferred_trash_selection(lane_roots)
    removed: list[Path] = []
    failures: list[Path] = []
    for path in prunable_lane_dirs(
        repo_root=repo_root,
        processes=snapshot.processes,
        snapshot=snapshot,
        keep_warm_per_base=keep_warm_per_base,
        max_age_days=max_age_days,
        max_lane_bytes=max_lane_bytes,
        max_total_lane_bytes=max_total_lane_bytes,
        max_total_target_bytes=max_total_target_bytes,
        now_timestamp=now_timestamp,
        lane_mtime=lane_mtime,
        lane_size=lane_size,
        size_workers=size_workers,
    ):
        if not path.exists():
            continue
        if is_indirect_directory(path):
            print(f"warning: skipping indirect lane path: {path}", file=sys.stderr)
            continue
        lane_root = path.parent
        resolved_lane_root = lane_root.resolve()
        resolved_path = path.resolve()
        if resolved_lane_root not in lane_roots or resolved_path.parent != resolved_lane_root:
            # A reparse point that escapes the lanes root should not brick
            # every future prune run; skip it loudly instead.
            print(
                f"warning: skipping lane outside {resolved_lane_root}: {resolved_path}",
                file=sys.stderr,
            )
            continue
        if cargo_lock_is_busy(path) or lane_active_lock_is_held(path):
            continue
        if not dry_run:
            trash_path: Path | None = None
            try:
                with cargo_lane_coordination_lock(lane_root, purpose="lane prune"):
                    if not path.exists():
                        continue
                    if is_indirect_directory(path):
                        print(
                            f"warning: lane became an indirect path before prune: {path}",
                            file=sys.stderr,
                        )
                        continue
                    if cargo_lock_is_busy(path) or lane_active_lock_is_held(path):
                        continue
                    generation = snapshot._lane_generations.get(path)
                    if generation is None or _lane_prune_generation(path) != generation:
                        # A completed reservation or same-name replacement invalidates
                        # the old plan, even when its locks have already been released.
                        continue
                    timestamp = time.strftime("%Y%m%d%H%M%S", time.gmtime())
                    centiseconds = int((time.time() % 1) * 100)
                    trash_path = path.with_name(
                        f"{path.name}.trash-{timestamp}{centiseconds:02d}0"
                    )
                    if trash_path.exists():
                        raise FileExistsError(trash_path)
                    if not _detach_expendable_lane_cache(path, trash_path):
                        continue
                # The live lane and its lock slots remain usable. Delete only
                # detached caches after releasing the coordination lock.
                remove_tree_allow_readonly(trash_path)
            except OSError as exc:
                if (
                    isinstance(exc, FileNotFoundError)
                    and not (trash_path if trash_path is not None else path).exists()
                ):
                    continue
                if trash_path is None:
                    if cargo_lock_is_busy(path) or lane_active_lock_is_held(path):
                        continue
                    failures.append(path)
                    print(
                        f"warning: failed to prune lane {path}: {exc}",
                        file=sys.stderr,
                    )
                    continue
                failures.append(trash_path)
                print(
                    f"warning: lane moved to deferred cleanup path {trash_path}: {exc}",
                    file=sys.stderr,
                )
                continue
        removed.append(path)
    # Only retry detached trees that were present when this prune selected targets.
    # Newly detached lanes are handled by their own operation above.
    for entry in excluded:
        if entry["reason"] == "retained-validation-evidence":
            print(f"warning: retained validation evidence in {entry['path']}", file=sys.stderr)
            if not dry_run:
                failures.append(Path(entry["path"]))
        elif entry["reason"] == "retained-cargo-lock-inode":
            print(f"warning: retained prior Cargo lock path in {entry['path']}", file=sys.stderr)
        elif entry["reason"] == "unconfirmed-cleanup":
            print(f"warning: retained quarantined Cargo lane {entry['path']}", file=sys.stderr)
    for trash_path, identity in deferred.items():
        if not dry_run:
            try:
                current, reason = _inspect_deferred_trash(trash_path)
                if reason == "retained-validation-evidence":
                    failures.append(trash_path)
                if current != identity:
                    continue
                remove_tree_allow_readonly(trash_path)
            except OSError as exc:
                if isinstance(exc, FileNotFoundError) and not trash_path.exists():
                    continue
                failures.append(trash_path)
                print(
                    f"warning: deferred lane cleanup still pending for {trash_path}: {exc}",
                    file=sys.stderr,
                )
                continue
        removed.append(trash_path)
    if failures:
        raise OSError(f"Cargo lane cleanup incomplete; pending paths: {failures}")
    return removed


def prune_stale_lanes_plan(
    *,
    repo_root: Path = REPO_ROOT,
    processes: Sequence[RustProcess] | None = None,
    snapshot: BuildStatusSnapshot | None = None,
    keep_warm_per_base: int = DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    max_age_days: float | None = DEFAULT_PRUNE_MAX_AGE_DAYS,
    max_lane_bytes: int | None = None,
    max_total_lane_bytes: int | None = None,
    max_total_target_bytes: int | None = None,
    now_timestamp: float | None = None,
    lane_mtime: Callable[[Path], float] | None = None,
    lane_size: Callable[[Path], tuple[int, int]] | None = None,
    size_workers: int = DEFAULT_LANE_SIZE_WORKERS,
) -> dict[str, object]:
    lane_roots = cargo_lanes_roots(repo_root, validate=True)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
    )
    lanes = prunable_lane_dirs(
        repo_root=repo_root,
        processes=snapshot.processes,
        snapshot=snapshot,
        keep_warm_per_base=keep_warm_per_base,
        max_age_days=max_age_days,
        max_lane_bytes=max_lane_bytes,
        max_total_lane_bytes=max_total_lane_bytes,
        max_total_target_bytes=max_total_target_bytes,
        now_timestamp=now_timestamp,
        lane_mtime=lane_mtime,
        lane_size=lane_size,
        size_workers=size_workers,
    )
    strays = prune_stray_cargo_target_dirs(repo_root=repo_root, dry_run=True)
    deferred, excluded = _deferred_trash_selection(lane_roots)
    return {
        "type": "codexKdCargoLanePrunePlan",
        "repoRoot": str(repo_root),
        "keepWarmPerBase": keep_warm_per_base,
        "maxAgeDays": max_age_days,
        "maxLaneBytes": max_lane_bytes,
        "maxTotalLaneBytes": max_total_lane_bytes,
        "maxTotalTargetBytes": max_total_target_bytes,
        "lanes": [str(path) for path in lanes],
        "deferredTrash": [str(path) for path in deferred],
        "excludedDeferredTrash": excluded,
        "strayTargetDirs": [str(path) for path in strays],
    }


def remove_tree_allow_readonly(path: Path) -> None:
    def handle_remove_error(
        function: Callable[[str], None],
        name: str,
        _exc: object,
    ) -> None:
        os.chmod(name, 0o700)
        function(name)

    shutil.rmtree(path, onexc=handle_remove_error)


def prune_stray_cargo_target_dirs(
    *,
    repo_root: Path = REPO_ROOT,
    dry_run: bool = False,
) -> list[Path]:
    target_root = repo_root / "codex-rs" / "target"
    if not target_root.exists():
        return []
    resolved_target_root = target_root.resolve()
    detected: list[Path] = []
    for path in stray_cargo_target_dirs(repo_root=repo_root):
        if is_indirect_directory(path):
            print(f"warning: skipping indirect target path: {path}", file=sys.stderr)
            continue
        resolved_path = path.resolve()
        if resolved_path.parent != resolved_target_root:
            print(
                f"warning: skipping stray target outside {resolved_target_root}: {resolved_path}",
                file=sys.stderr,
            )
            continue
        # Raw Cargo commands do not participate in the lane reservation
        # protocol. A second liveness check therefore cannot close the race
        # between inspection and recursive deletion. Keep these paths visible
        # in plans and reports, but never auto-delete them.
        detected.append(path)
    return detected


def prune_stale_lanes_report(
    *,
    repo_root: Path = REPO_ROOT,
    processes: Sequence[RustProcess] | None = None,
    snapshot: BuildStatusSnapshot | None = None,
    dry_run: bool = False,
    warn_bytes: int = DEFAULT_TARGET_WARN_BYTES,
    keep_warm_per_base: int = DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    max_age_days: float | None = DEFAULT_PRUNE_MAX_AGE_DAYS,
    max_lane_bytes: int | None = None,
    max_total_lane_bytes: int | None = None,
    max_total_target_bytes: int | None = None,
    include_disk_report: bool = True,
    size_workers: int = DEFAULT_LANE_SIZE_WORKERS,
) -> str:
    validate_cargo_lanes_root(repo_root)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
    )
    if dry_run and include_disk_report and snapshot.process_scan_error is None:
        # Seed both budget selection and the final report from one observation.
        # Actual deletion must report a new post-prune size instead.
        snapshot.target_size()
    removed = prune_stale_lanes(
        repo_root=repo_root,
        processes=snapshot.processes,
        snapshot=snapshot,
        dry_run=dry_run,
        keep_warm_per_base=keep_warm_per_base,
        max_age_days=max_age_days,
        max_lane_bytes=max_lane_bytes,
        max_total_lane_bytes=max_total_lane_bytes,
        max_total_target_bytes=max_total_target_bytes,
        size_workers=size_workers,
    )
    detected_strays = prune_stray_cargo_target_dirs(
        repo_root=repo_root,
        dry_run=dry_run,
    )
    action = "would prune" if dry_run else "pruned"
    lines = ["target prune report"]
    if keep_warm_per_base > 0:
        lines.append(f"warm lanes kept per base: {keep_warm_per_base}")
    if max_age_days is not None:
        lines.append(f"max lane age: {max_age_days:g} days")
    if max_lane_bytes is not None:
        lines.append(f"max lane size: {format_bytes(max_lane_bytes)}")
    if max_total_lane_bytes is not None:
        lines.append(f"max aggregate lane size: {format_bytes(max_total_lane_bytes)}")
    if max_total_target_bytes is not None:
        lines.append(
            f"max aggregate target size: {format_bytes(max_total_target_bytes)}"
        )
    if removed:
        for path in removed:
            lines.append(f"{action}: {path}")
    else:
        lines.append("no stale lanes to prune")
    if detected_strays:
        for path in detected_strays:
            lines.append(f"detected stray target (not auto-pruned): {path}")
        lines.append("stray targets are diagnostic-only and were preserved")
    else:
        lines.append("no stray cargo target dirs detected")
    if include_disk_report:
        lines.extend(
            target_disk_report_lines(
                repo_root=repo_root,
                warn_bytes=warn_bytes,
                snapshot=snapshot if dry_run else None,
            )
        )
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Inspect local Rust build health.")
    subparsers = parser.add_subparsers(dest="command", required=True)
    rewrite_parser = subparsers.add_parser("rewrite-lane-command")
    rewrite_parser.add_argument("--target-only", action="store_true")
    subparsers.add_parser("lanes", help="Show active/stale Cargo target lanes.")
    disk_parser = subparsers.add_parser(
        "disk", help="Show codex-rs/target disk usage and warnings."
    )
    disk_parser.add_argument("--warn-gib", type=positive_float, default=250.0)
    maintain_parser = subparsers.add_parser(
        "maintain-lanes", help="Run scheduled managed lane pruning without a disk report."
    )
    maintain_parser.add_argument("--lanes-root", type=Path, required=True)
    prune_parser = subparsers.add_parser(
        "prune", help="Remove inactive target/lanes directories."
    )
    add_prune_arguments(prune_parser)
    prune_parser.add_argument("--skip-disk-report", action="store_true")
    prune_parser.add_argument(
        "--json-plan",
        action="store_true",
        help="Show lane and deferred-trash deletion candidates and retained trash as JSON without deleting anything.",
    )
    optimize_parser = subparsers.add_parser(
        "optimize", help="Prune inactive lanes while retaining warm build directories."
    )
    add_prune_arguments(optimize_parser)
    optimize_parser.add_argument("--include-prune-disk-report", action="store_true")
    run_lane_parser = subparsers.add_parser(
        "run-lane",
        help="Reserve a Cargo target lane for the lifetime of a child command.",
        description="Reserve a build lane without changing the working directory. "
        "Run Cargo from codex-rs to use its pinned toolchain and .cargo configuration. "
        "Explicit manifest overrides remain allowed, but "
        "--manifest-path alone does not select codex-rs's pinned toolchain "
        "or .cargo configuration.",
    )
    run_lane_parser.add_argument("--lane", required=True)
    run_lane_parser.add_argument("--repo-root", type=Path, default=REPO_ROOT)
    run_lane_parser.add_argument(
        "--materialize-internal-file-links", action="store_true",
        help="With --source-mirror always, materialize verified relative internal file symlinks; never directories, junctions or external targets.",
    )
    run_lane_parser.add_argument("--lanes-root", type=Path)
    run_lane_parser.add_argument(
        "--warm-wait-seconds",
        type=_nonnegative_wait_seconds,
        default=0.0,
        help="Wait this long for a busy warm lane before starting a cold sibling, for sealed snapshots "
        f"and with --allow-cold-overflow. Other in-place and shared-checkout mirror builds start a sibling after {IN_PLACE_SIBLING_WAIT_SECONDS:g}s; "
        "with --no-cold-overflow, wait until a lane is free.",
    )
    overflow_options = run_lane_parser.add_mutually_exclusive_group()
    overflow_options.add_argument(
        "--allow-cold-overflow", action="store_true", default=None,
        help="Start a cold sibling as soon as --warm-wait-seconds has passed. Without this flag "
        "the default delay depends on the lane type (see --warm-wait-seconds).",
    )
    overflow_options.add_argument(
        "--no-cold-overflow", dest="allow_cold_overflow", action="store_false",
        help="Wait for a busy reusable lane instead of starting a cold sibling, including for mirrors.",
    )
    run_lane_parser.add_argument(
        "--max-active-lanes",
        type=positive_int,
        help="Lanes of this family that may build at once (default: "
        "CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE, or "
        f"{IN_PLACE_MAX_ACTIVE_LANES_PER_BASE} in place and {DEFAULT_MAX_ACTIVE_LANES_PER_BASE} mirrored).",
    )
    run_lane_parser.add_argument(
        "--timing-json",
        type=Path,
        help="Write wall-clock duration and source/tool evidence to a new JSON file (never overwrite).",
    )
    run_lane_parser.add_argument(
        "--lock-timeout-seconds",
        type=positive_float,
        default=LANE_COORDINATION_GRACE_SECONDS,
        help="Short creation/prune lock grace (default: 1 second). Does not wait for busy builds. "
        "Lane reservation reports an expired grace with its holder and keeps waiting.",
    )
    run_lane_parser.add_argument(
        "--source-mirror",
        choices=SOURCE_MIRROR_MODES,
        default=os.environ.get("CODEX_CARGO_LANE_SOURCE_MIRROR", "auto"),
        help="auto (default): --freeze-bundle builds and sealed external "
        "snapshots (no .git, no warm lane of their own) build incrementally in the "
        "nearest free shared slot through a content-synced copy taken when the lane "
        "is reserved, so later source edits cannot reach the build; always: require "
        "that; never: build in place in the source-root lane, except that a "
        "--freeze-bundle from a shared checkout still builds from the copy.",
    )
    run_lane_parser.add_argument(
        "--freeze-bundle",
        type=Path,
        help="New directory: copy built (or reused) executables and requested link artifacts "
        f"there (read-only) with {BUNDLE_RECEIPT_NAME} before the lane is released. "
        "At least one artifact is required. Eligible sealed-snapshot Cargo builds without this option "
        "freeze executables into the local bundle store.",
    )
    run_lane_parser.add_argument(
        "--observe-units", action="store_true",
        help="With --timing-json, run fresh Cargo and collect detailed unit evidence. "
        "Direct cargo check also records diagnostic-only control and dep-info observations.",
    )
    run_lane_parser.add_argument(
        "--record-link-crate", action="append", default=[],
        help="With --freeze-bundle, retain exact Cargo rlibs/fingerprints and source hashes for a named crate; repeatable. No binary-only reuse.",
    )
    run_lane_parser.add_argument(
        "--rebuild",
        action="store_true",
        help="Build even when an exact frozen bundle already exists.",
    )
    run_lane_parser.add_argument("command_args", nargs=argparse.REMAINDER)
    find_parser = subparsers.add_parser(
        "find-bundle",
        help="Print a frozen bundle built from identical compiled inputs and settings.",
        description="Run from the source's codex-rs with the exact run-lane command. "
        "Candidates come from the local bundle index (written by every freeze). "
        "Exit 0 prints the newest matching bundle directory (or its existing JSON "
        "receipt with --receipt); exit 1 means build it; "
        "exit 3 (--include-legacy only) prints a pre-receipt bundle candidate.",
    )
    find_output = find_parser.add_mutually_exclusive_group()
    find_output.add_argument(
        "--receipt",
        action="store_true",
        help=f"Print the existing {BUNDLE_RECEIPT_NAME} JSON instead of the bundle "
        "directory; never build or synthesize a receipt for legacy bundles.",
    )
    find_output.add_argument(
        "--include-legacy",
        action="store_true",
        help="On a miss, also match pre-receipt *provenance*.json files below the "
        "search roots by recorded per-file source hashes, command and binary hashes.",
    )
    find_parser.add_argument("--repo-root", type=Path, required=True)
    find_parser.add_argument(
        "--search-root",
        type=Path,
        action="append",
        default=[],
        help="Also scan (and index) receipts below this directory; repeatable.",
    )
    find_parser.add_argument("command_args", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    if os.name != "nt":
        parser.error("KD4 Rust build management requires Windows")
    keep_warm_per_base = getattr(args, "keep_warm_per_base", None)
    max_age_days = getattr(args, "max_age_days", None)
    if getattr(args, "all", False):
        keep_warm_per_base = 0
        max_age_days = None

    try:
        if args.command == "rewrite-lane-command":
            request = json.load(sys.stdin)
            if (not isinstance(request, dict) or not isinstance(request.get("command"), list)
                    or not all(isinstance(value, str) for value in request["command"])
                    or not all(isinstance(request.get(key), str) for key in ("targetDir", "workingDir"))):
                raise ValueError("rewrite-lane-command requires command, targetDir, and workingDir")
            command = _cargo_command_with_target_dir(
                request["command"], Path(request["targetDir"]), working_dir=Path(request["workingDir"]),
                pin_build_dir=not args.target_only,
            )
            print(json.dumps({"command": command}))
        elif args.command == "lanes":
            print(lane_report())
        elif args.command == "disk":
            print(target_disk_report(warn_bytes=warn_bytes_from_gib(args.warn_gib)))
        elif args.command == "maintain-lanes":
            maintain_cargo_lanes(REPO_ROOT, args.lanes_root)
        elif args.command == "prune":
            if args.json_plan:
                print(
                    json.dumps(
                        prune_stale_lanes_plan(
                            keep_warm_per_base=keep_warm_per_base,
                            max_age_days=max_age_days,
                            max_lane_bytes=max_lane_bytes_from_args(args),
                            max_total_lane_bytes=max_total_lane_bytes_from_args(args),
                            max_total_target_bytes=max_total_target_bytes_from_args(
                                args
                            ),
                            size_workers=args.size_workers,
                        ),
                        separators=(",", ":"),
                    )
                )
            else:
                print(
                    prune_stale_lanes_report(
                        dry_run=args.dry_run,
                        warn_bytes=warn_bytes_from_gib(args.warn_gib),
                        keep_warm_per_base=keep_warm_per_base,
                        max_age_days=max_age_days,
                        max_lane_bytes=max_lane_bytes_from_args(args),
                        max_total_lane_bytes=max_total_lane_bytes_from_args(args),
                        max_total_target_bytes=max_total_target_bytes_from_args(args),
                        include_disk_report=not args.skip_disk_report,
                        size_workers=args.size_workers,
                    )
                )
        elif args.command == "optimize":
            print(
                target_optimize_report(
                    dry_run=args.dry_run,
                    warn_bytes=warn_bytes_from_gib(args.warn_gib),
                    keep_warm_per_base=keep_warm_per_base,
                    max_age_days=max_age_days,
                    max_lane_bytes=max_lane_bytes_from_args(args),
                    max_total_lane_bytes=max_total_lane_bytes_from_args(args),
                    max_total_target_bytes=max_total_target_bytes_from_args(args),
                    include_prune_disk_report=args.include_prune_disk_report,
                    size_workers=args.size_workers,
                )
            )
        elif args.command == "run-lane":
            command_args = list(args.command_args)
            if command_args[:1] == ["--"]:
                command_args = command_args[1:]
            return run_in_cargo_lane(
                repo_root=args.repo_root.absolute(),
                requested_lane=args.lane,
                command=command_args,
                lane_root=args.lanes_root,
                lock_timeout_seconds=args.lock_timeout_seconds,
                timing_path=args.timing_json,
                warm_wait_seconds=args.warm_wait_seconds,
                allow_cold_overflow=args.allow_cold_overflow,
                max_active_lanes=args.max_active_lanes,
                source_mirror=args.source_mirror,
                freeze_bundle_dir=args.freeze_bundle,
                record_link_crates=args.record_link_crate,
                observe_units=args.observe_units,
                rebuild=args.rebuild,
                materialize_internal_file_links=args.materialize_internal_file_links,
            )
        elif args.command == "find-bundle":
            command_args = list(args.command_args)
            if command_args[:1] == ["--"]:
                command_args = command_args[1:]
            if not command_args:
                raise ValueError("find-bundle requires the build command after --")
            reuse_decisions: list[dict[str, object]] = []
            bundle, scanned = find_reusable_bundle(
                repo_root=args.repo_root.absolute(),
                command=command_args,
                search_roots=args.search_root,
                decisions=reuse_decisions,
            )
            print("Frozen-binary reuse: " + json.dumps(_cache_evidence_summary({
                "status": "hit" if bundle is not None else _bundle_miss_status(reuse_decisions),
                "decisions": reuse_decisions,
                "cargoFreshness": "not_run", "compilerCache": "not_run",
            })), file=sys.stderr)
            if bundle is None and args.include_legacy:
                legacy = find_legacy_bundles(
                    repo_root=args.repo_root.absolute(),
                    command=command_args,
                    search_roots=args.search_root,
                )
                if legacy:
                    bundle, provenance, caveat = legacy[0]
                    print(f"{caveat} ({provenance})", file=sys.stderr)
                    print(bundle)
                    return 3
            if bundle is None:
                lookup_status = _bundle_miss_status(reuse_decisions)
                if lookup_status == "ineligible":
                    print("build command is ineligible for authenticated frozen-bundle reuse", file=sys.stderr)
                elif lookup_status == "unavailable":
                    print(f"frozen-bundle lookup incomplete ({scanned} receipts scanned)", file=sys.stderr)
                else:
                    print(f"no matching bundle ({scanned} receipts scanned)", file=sys.stderr)
                return 1
            _report_bundle_receipt(bundle, emit_json=args.receipt)
            if not args.receipt:
                print(bundle)
        else:
            parser.error(f"unknown command {args.command}")
    except KeyboardInterrupt as exc:
        print("Cargo lane operation interrupted", file=sys.stderr)
        for note in getattr(exc, "__notes__", ()):
            print(f"note: {note}", file=sys.stderr)
        return 130
    except (CargoLanesRootValidationError, OSError, RuntimeError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        for note in getattr(exc, "__notes__", ()):
            print(f"note: {note}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    # Resource budgeting and report helpers import the canonical module.
    # When serving the CLI, let them use this initialized instance.
    sys.modules.setdefault("scripts.build.rust_build_status", sys.modules[__name__])
    sys.exit(main())
