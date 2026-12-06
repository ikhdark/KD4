"""Discover active Rust work and collect a consistent lane-status snapshot."""

from __future__ import annotations

from dataclasses import dataclass
from dataclasses import field
import json
import os
from pathlib import Path
from pathlib import PureWindowsPath
import re
import shutil
import subprocess
from typing import Callable
from typing import Sequence

from scripts.build.rust_build_status_support import (
    directory_size_bytes,
    directory_sizes_bytes,
    target_non_lane_size_bytes,
)
from scripts.common.tool_versions import cargo_lane_patterns

from .locking import locked_lane_names
from .paths import (
    _lane_prune_generation,
    cargo_lanes_root,
    env_active_lane_names,
    existing_lane_dirs,
    lane_last_used_mtime,
    REPO_ROOT,
    TARGET_ROOT,
)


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
WINDOWS_RUST_PROCESS_FILTER = " OR ".join(
    f"Name = '{name}.exe'"
    for name in sorted(RUST_PROCESS_CANDIDATE_NAMES)
)
WINDOWS_PROCESS_SCAN_TIMEOUT_SECONDS = 10
RUST_PROCESS_TOKEN_RE = re.compile(
    r"(?<![A-Za-z0-9_.-])(?:cargo|cargo-clippy|cargo-nextest|clippy-driver|rustc|rustup)(?:\.exe)?(?![A-Za-z0-9_.-])",
    re.IGNORECASE,
)


class RustProcessScanError(RuntimeError):
    """Process discovery failed: Rust activity is unknown, not absent."""


@dataclass(frozen=True)
class RustProcessClassification:
    is_rust: bool
    lane_name: str | None
    target_dir: str | None = None
    checkout_root: str | None = None
    unresolved_target: bool = False


@dataclass(frozen=True)
class RustProcess:
    pid: int
    name: str
    command_line: str
    cwd: str | None = None
    argv: tuple[str, ...] | None = field(default=None, kw_only=True, repr=False, compare=False)
    argv_is_display: bool = field(default=False, kw_only=True, repr=False, compare=False)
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
    _lane_mtimes: dict[str, float] = field(default_factory=dict, repr=False)
    _lane_generations: dict[str, tuple[int, ...] | None] = field(
        default_factory=dict, repr=False
    )
    _lane_sizes: dict[str, tuple[int, int]] = field(default_factory=dict, repr=False)
    _non_lane_sizes: dict[Path, tuple[int, int]] = field(
        default_factory=dict, repr=False
    )
    _target_size: tuple[int, int] | None = field(default=None, repr=False)

    @classmethod
    def collect(
        cls,
        *,
        repo_root: Path = REPO_ROOT,
        processes: Sequence[RustProcess] | None = None,
        lane_mtime: Callable[[Path], float] | None = None,
        lane_root: Path | None = None,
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
            if process.classification.is_rust and not process.command_line.strip() and not process.argv
        ]
        if hidden and process_scan_error is None:
            process_scan_error = (
                "command line unreadable for Rust process id(s) "
                + ", ".join(str(pid) for pid in sorted(hidden))
            )
        lane_root = cargo_lanes_root(repo_root) if lane_root is None else lane_root
        lane_dirs = existing_lane_dirs(lane_root)
        lane_generations = {path.name: _lane_prune_generation(path) for path in lane_dirs}
        names_by_identity = {
            generation[:2]: name
            for name, generation in lane_generations.items()
            if generation is not None
        }

        def lane_for_path(path: Path) -> str | None:
            # Ask the filesystem, not Path equality (which case-folds on Windows).
            try:
                info = path.stat()
            except (FileNotFoundError, NotADirectoryError):
                return None
            return names_by_identity.get((info.st_dev, info.st_ino))

        def lane_for_name(name: str) -> str | None:
            if name in lane_generations:
                return name
            if name not in {"", ".", ".."} and not any(c in name for c in "/\\:"):
                return lane_for_path(lane_root / name)
            return None

        lane_names_by_process: dict[tuple[int, str, str], str] = {}
        for process in process_list:
            observation = process.classification
            if not observation.is_rust:
                continue
            lane_name = None
            target = observation.target_dir
            root = observation.checkout_root
            unresolved = observation.unresolved_target
            try:
                if not unresolved and target is not None:
                    path = Path(target)
                    if not path.is_absolute() and process.cwd and not path.drive:
                        path = Path(process.cwd) / path
                    if path.is_absolute():
                        lane_name = lane_for_path(path)
                    else:
                        unresolved = True
                elif not unresolved and root is not None:
                    if _same_process_path(Path(root), repo_root) and observation.lane_name is not None:
                        lane_name = lane_for_name(observation.lane_name) or observation.lane_name
                else:
                    unresolved = True
            except (OSError, ValueError):
                unresolved = True
            if lane_name is not None:
                lane_names_by_process[rust_process_key(process)] = lane_name
            elif unresolved and process_scan_error is None:
                process_scan_error = "Rust process checkout/target ownership is unknown; pruning remains unavailable"

        active_lanes = set(lane_names_by_process.values()) | locked_lane_names(lane_dirs)
        for name in env_active_lane_names():
            try:
                active_lanes.add(lane_for_name(name) or name)
            except OSError as exc:
                if process_scan_error is None:
                    process_scan_error = f"cannot identify active Cargo lane {name!r}: {exc}"
        stale_lanes = [path for path in lane_dirs if path.name not in active_lanes]
        return cls(
            repo_root=repo_root,
            processes=process_list,
            lane_dirs=lane_dirs,
            lane_names_by_process=lane_names_by_process,
            active_lanes=active_lanes,
            stale_lanes=stale_lanes,
            _lane_mtime=(lane_last_used_mtime if lane_mtime is None else lane_mtime),
            _lane_generations=lane_generations,
            process_scan_error=process_scan_error,
            quarantined_lanes={
                path.name
                for path in lane_dirs
                if os.path.exists(path / ".lane-cleanup-unconfirmed")
            },
        )

    def lane_mtime(self, path: Path) -> float:
        key = str(path)
        if key not in self._lane_mtimes:
            self._lane_mtimes[key] = self._lane_mtime(path)
        return self._lane_mtimes[key]

    def target_size(self) -> tuple[int, int]:
        if self._target_size is not None:
            return self._target_size
        target_root = TARGET_ROOT.resolve()
        lane_root = cargo_lanes_root(self.repo_root).resolve()
        # Path dictionaries and the shared tree walker normalize case on
        # Windows. Do not seed per-lane sizes from that walk if distinct
        # case-sensitive names would collide; standalone scans stay exact.
        sizes = {
            path: (0, 0)
            for path in self.lane_dirs
            if path.resolve().is_relative_to(target_root)
        } if len(set(self.lane_dirs)) == len(self.lane_dirs) else {}
        partitions: dict[Path, tuple[int, int]] = {}
        result = directory_size_bytes(
            target_root,
            subtree_sizes=sizes,
            partition_sizes=partitions,
            partition_exclude=lane_root,
        )
        self._lane_sizes.update((str(path), size) for path, size in sizes.items())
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
        return dict(self.lane_size_rows(paths, size_workers=size_workers, lane_size=lane_size))

    def lane_size_rows(
        self,
        paths: Sequence[Path],
        *,
        size_workers: int,
        lane_size: Callable[[Path], tuple[int, int]] | None = None,
    ) -> list[tuple[Path, tuple[int, int]]]:
        missing = [path for path in paths if str(path) not in self._lane_sizes]
        if missing:
            size_func = directory_size_bytes if lane_size is None else lane_size
            if len(set(missing)) == len(missing):
                sizes = directory_sizes_bytes(missing, size_workers=size_workers, size_func=size_func)
                self._lane_sizes.update((str(path), size) for path, size in sizes.items())
            else:
                self._lane_sizes.update((str(path), size_func(path)) for path in missing)
        return [(path, self._lane_sizes[str(path)]) for path in paths]


def active_rust_processes() -> list[RustProcess]:
    if os.name != "nt":
        raise RustProcessScanError("Rust process scanning requires Windows")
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
    for index, row in enumerate(rows, 1):
        if not isinstance(row, dict):
            raise RustProcessScanError(f"Windows Rust process scan row {index} is not an object")
        name, pid = row.get("Name"), row.get("ProcessId")
        command_line = row.get("CommandLine")
        if (not isinstance(name, str) or not name.strip()
                or type(pid) is not int or not 0 < pid < 2**32
                or "CommandLine" not in row
                or command_line is not None and not isinstance(command_line, str)):
            raise RustProcessScanError(f"Windows Rust process scan row {index} has invalid process fields")
        if pid == os.getpid():
            continue
        process = RustProcess(pid=pid, name=name, command_line=command_line or "")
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
        return str(PureWindowsPath(value)).replace("\\", "/").rstrip("/").casefold()
    return str(Path(value).resolve()).replace("\\", "/").rstrip("/")


def _same_process_path(first: Path, second: Path) -> bool:
    try:
        return first.samefile(second)
    except (FileNotFoundError, NotADirectoryError):
        return False


def _windows_process_argv(command_line: str) -> list[str]:
    import ctypes
    from ctypes import wintypes

    # CommandLineToArgvW accepts an unfinished quote; a partial path is not
    # sufficient evidence to rule out ownership of a managed lane.
    if len(re.findall(r'(?<!\\)(?:\\\\)*"', command_line)) % 2:
        raise ValueError("unfinished quote")
    shell32 = ctypes.WinDLL("shell32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    split = shell32.CommandLineToArgvW
    split.argtypes = (wintypes.LPCWSTR, ctypes.POINTER(ctypes.c_int))
    split.restype = ctypes.POINTER(wintypes.LPWSTR)
    free = kernel32.LocalFree
    free.argtypes = (wintypes.HLOCAL,)
    free.restype = wintypes.HLOCAL
    argc = ctypes.c_int()
    argv = split(command_line, ctypes.byref(argc))
    if not argv:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        return argv[:argc.value]
    finally:
        free(ctypes.cast(argv, wintypes.HLOCAL))


def _classify_rust_process(process: RustProcess) -> RustProcessClassification:
    executable = process.name.lower().removesuffix(".exe")
    if executable not in RUST_PROCESS_CANDIDATE_NAMES:
        return RustProcessClassification(False, None)
    if not process.command_line.strip() and not process.argv:
        return RustProcessClassification(True, None, unresolved_target=True)
    parse_failed = False
    try:
        if process.argv is not None:
            tokens = list(process.argv)
        else:
            tokens = _windows_process_argv(process.command_line)
    except (ValueError, OSError):
        parse_failed = True
        tokens = []
    scripts = {"cargo-lane.ps1", "rust_build_status.py"}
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
    embedded_command = False
    if executable in {*RUST_WRAPPER_PROCESS_NAMES, "sh", "bash", "zsh", "cmd"}:
        candidates = tokens
        for index, token in enumerate(tokens):
            if token.lower() in {"-command", "-c", "/c"} and index + 1 < len(tokens):
                embedded_command = True
                inner = tokens[index + 1]
                candidates = [inner]
                try:
                    split = _windows_process_argv(inner)
                    candidates.extend(split[:1])
                except (ValueError, OSError):
                    pass
                break
        is_rust = is_rust or any(
            Path(token.replace("\\", "/")).name.lower().removesuffix(".exe")
            in RUST_PROCESS_NAMES
            for token in candidates
        )
    if not is_rust:
        is_rust = parse_failed and (
            _lane_name_from_command_line(process.command_line) is not None
            or RUST_PROCESS_TOKEN_RE.search(process.command_line) is not None
        )
        return RustProcessClassification(is_rust, None, unresolved_target=is_rust)
    target = None
    # The shell controls expansion and quoting of an embedded command;
    # the wrapper's argv does not establish the Cargo child's target.
    unresolved = parse_failed or process.argv_is_display or embedded_command
    for index, token in enumerate(tokens[1:], 1):
        if token == "--":
            break
        option, equals, value = token.partition("=")
        if option == "--target-dir" or executable == "rustc" and option == "--out-dir":
            if not equals:
                value = tokens[index + 1] if index + 1 < len(tokens) else ""
            if not value or (not equals and value.startswith("-")) or "\0" in value:
                unresolved = True
                continue
            if '"' in value:
                unresolved = True
                continue
            if option == "--target-dir":
                target = value
            elif match := LANE_RE.search(value):
                target = value[:match.end(1)]
    root = None
    if script and (Path(script).is_absolute() or PureWindowsPath(script).is_absolute()):
        parents = (PureWindowsPath(script) if PureWindowsPath(script).is_absolute() else Path(script)).parents
        # A script closer than three levels to the drive root cannot sit in a checkout: ownership stays unknown.
        root = str(parents[2]) if len(parents) > 2 else None
    return RustProcessClassification(
        is_rust, _lane_name_from_command_line(process.command_line), target, root, unresolved,
    )


def lane_name_for_process(process: RustProcess) -> str | None:
    return process.classification.lane_name
