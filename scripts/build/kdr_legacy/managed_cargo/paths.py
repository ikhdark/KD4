"""Managed Cargo storage, lane names, and filesystem layout."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import sys
from typing import Callable
from typing import Iterator
from typing import Mapping


from scripts import build_checkout_root
from scripts.common import checkout_root_from


RUNNER_ROOT = (Path(sys.modules["scripts"].__file__).resolve().parents[1]
               if Path(__file__).resolve().parents[1].name in ("kdr_legacy", "kdr_build_shared")
               else Path(__file__).resolve().parents[3])
REPO_ROOT = checkout_root_from(RUNNER_ROOT)
STORAGE_CHECKOUT = build_checkout_root(REPO_ROOT)
BUILD_ROOT = STORAGE_CHECKOUT / ".local" / "builds"
TARGET_ROOT = BUILD_ROOT / "targets"
BYTES_PER_KIB = 1024
BYTES_PER_MIB = BYTES_PER_KIB * 1024
BYTES_PER_GIB = BYTES_PER_MIB * 1024
DEFAULT_TARGET_WARN_BYTES = 250 * BYTES_PER_GIB
TIMESTAMPED_LANE_RE = re.compile(r"^(?P<base>.+)-\d{14}$")
# Reservations create siblings `<base>-2` through `<base>-65` only. A wider
# match would group names like `cargo-12345678` (an all-digit auto-lane
# digest) as siblings and let the warm budget prune them before they expire.
LANE_SUFFIX_RE = re.compile(r"^(?P<base>.+)-(?P<suffix>[2-9]|[1-5][0-9]|6[0-5])$")
# Pruning renames a lane to `<name>.trash-<17 digits>` before deleting it.
LANE_TRASH_RE = re.compile(r"\.trash-\d{17}$", re.IGNORECASE)
DEFAULT_LANE_SIZE_WORKERS = 32
MAX_LANE_SIZE_WORKERS = 32
DEFAULT_PRUNE_KEEP_WARM_PER_BASE = 1
# Explicit prune has a wider selection policy. Automatic cleanup only
# consumes settled generations reported by the native KDR retention owner.
DEFAULT_PRUNE_MAX_AGE_DAYS = 7.0
LANE_LAST_USED_STAMP = ".lane-last-used"
LANE_SEED_PENDING = ".lane-seed-pending"
LANE_SEED_STAGE = ".lane-seed-pending.tmp"
LANE_RELEASE_TAG = b"final-consumer:"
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


class CargoLanesRootValidationError(ValueError):
    pass


def default_cargo_lanes_root(repo_root: Path = REPO_ROOT) -> Path:
    return (TARGET_ROOT / "lanes").absolute()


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
    *,
    lane_root: Path | None = None,
) -> Path:
    lane_root = _checked_cargo_lanes_path(
        cargo_lanes_root(repo_root, env) if lane_root is None else lane_root
    )
    if lane_root == default_cargo_lanes_root(repo_root):
        return lane_root

    marker = lane_root / CARGO_LANES_ROOT_MARKER
    try:
        info = marker.lstat()
        marker_is_valid = (
            lane_root.is_dir()
            and not _observation_is_indirect(info)
            and stat.S_ISREG(info.st_mode)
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


def _is_direct_lane_dir(path: Path) -> bool:
    try:
        observation = _lane_path_observation(path)
    except OSError:
        return False
    return (observation is not None and stat.S_ISDIR(observation.st_mode)
            and not _observation_is_indirect(observation))


def lane_seed_pending(path: Path) -> bool:
    # A reparse point or malformed marker also blocks warmth. Only the native
    # recovery owner may decide that the observed entry authorizes cleanup.
    return _lane_path_observation(path / LANE_SEED_PENDING) is not None


def _is_warm_lane_dir(path: Path) -> bool:
    # Cargo places configurable profiles at the root or under a target
    # name. Only local Cargo metadata can qualify a lane as warm.
    def direct_dirs(parent: Path) -> Iterator[Path]:
        try:
            for child in parent.iterdir():
                if _is_direct_lane_dir(child):
                    yield child
        except FileNotFoundError:
            # An active Cargo build can replace an output while we rank lanes.
            return

    return _is_direct_lane_dir(path) and not lane_seed_pending(path) and any(
        is_cargo_artifact_dir(child, direct_only=True)
        or any(is_cargo_artifact_dir(profile, direct_only=True) for profile in direct_dirs(child))
        for child in direct_dirs(path)
    )


def is_protected_target_dir_name(name: str) -> bool:
    return name in PROTECTED_TARGET_DIR_NAMES or any(
        name.startswith(prefix) for prefix in PROTECTED_TARGET_DIR_PREFIXES
    )


def is_cargo_artifact_dir(path: Path, *, direct_only: bool = False) -> bool:
    is_dir = _is_direct_lane_dir if direct_only else Path.is_dir
    return (
        is_dir(path / ".fingerprint")
        and is_dir(path / "deps")
        and (is_dir(path / "build") or is_dir(path / "incremental"))
    ) or _has_build_unit_fingerprint(path, direct_only=direct_only)


def _has_build_unit_fingerprint(path: Path, *, direct_only: bool = False) -> bool:
    # Newer Cargo build-dir layout (default in Cargo 1.100; 1.99.1 lanes use the
    # older one): per-unit fingerprints live in build/<package>/<hash>/fingerprint,
    # with no .fingerprint/ or deps/. The older layout has none there.
    build = path / "build"
    is_dir = _is_direct_lane_dir if direct_only else Path.is_dir
    try:
        if direct_only and not is_dir(build):
            return False
        return any(
            (not direct_only or is_dir(unit)) and is_dir(unit / "fingerprint")
            for package in build.iterdir() if is_dir(package)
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
    target_root = TARGET_ROOT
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
        if stamp.is_file():
            return stamp.stat().st_mtime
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


def warm_lane_base_map(names: set[str]) -> dict[str, str]:
    return {name: warm_lane_base(name) for name in names}


def warm_lane_rank(name: str) -> int:
    if match := LANE_SUFFIX_RE.match(name):
        try:
            return int(match.group("suffix"))
        except ValueError:
            return 0
    return 0


def remove_tree_allow_readonly(path: Path) -> None:
    def handle_remove_error(
        function: Callable[[str], None],
        name: str,
        _exc: object,
    ) -> None:
        os.chmod(name, 0o700)
        function(name)

    if sys.version_info >= (3, 12):
        shutil.rmtree(path, onexc=handle_remove_error)
    else:
        shutil.rmtree(path, onerror=handle_remove_error)
