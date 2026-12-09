"""Plan and carry out Cargo lane and target reclamation."""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import time
import uuid
from typing import Callable
from typing import Iterator
from typing import Sequence

from scripts.build import lane_seed
from scripts.common.process_owner import check_operation, run_owned
from scripts.build.rust_build_status_support import (
    format_bytes,
    HARDLINK_CHECK_MIN_BYTES,
    target_disk_report_lines,
)

from .locking import (
    cargo_lane_coordination_lock,
    cargo_lock_is_busy,
    cargo_profile_dirs,
    has_cargo_layout_lock,
    hold_cargo_layout_locks,
    lane_active_lock_is_held,
)
from .paths import (
    _checked_cargo_lanes_path,
    _is_warm_lane_dir,
    _lane_path_observation,
    _lane_prune_generation,
    _observation_is_indirect,
    _safe_lane_name,
    CARGO_LANES_ROOT_MARKER,
    CARGO_LANES_ROOT_MARKER_CONTENT,
    CargoLanesRootValidationError,
    DEFAULT_LANE_SIZE_WORKERS,
    DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    DEFAULT_PRUNE_MAX_AGE_DAYS,
    DEFAULT_TARGET_WARN_BYTES,
    default_cargo_lanes_root,
    existing_lane_dirs,
    is_indirect_directory,
    is_timestamped_lane,
    lane_last_used_mtime,
    lane_trash_dirs,
    LANE_LAST_USED_STAMP,
    LANE_RELEASE_TAG,
    remove_tree_allow_readonly,
    REPO_ROOT,
    STORAGE_CHECKOUT,
    stray_cargo_target_dirs,
    TARGET_ROOT,
    validate_cargo_lanes_root,
    warm_lane_base_map,
    warm_lane_rank,
)
from .status import (
    BuildStatusSnapshot,
    RustProcess,
    RustProcessScanError,
    active_rust_processes,
)


_CARGO_CACHE_DIRS = frozenset({".fingerprint", "build", "deps", "examples", "incremental"})


def _direct_file(info: os.stat_result | None) -> bool:
    return info is not None and stat.S_ISREG(info.st_mode) and not _observation_is_indirect(info)


def release_managed_lane_cache(
    repo_root: Path, path: Path, generation: tuple[int, ...] | None, *, settled_token: bytes | None = None,
) -> None:
    """Reclaim only the final consumer's generation, not other idle lanes."""
    _release_managed_lane_caches(repo_root, path.parent, [(path, generation, settled_token)])


def _warn_lane_release(path: Path, trash: Path | None, error: Exception) -> None:
    retained = f" (deferred at {trash})" if trash is not None and trash.exists() else ""
    print(f"warning: Cargo lane release cleanup incomplete for {path}{retained}: {error}", file=sys.stderr)


def _release_managed_lane_caches(
    repo_root: Path, lane_root: Path,
    candidates: Sequence[tuple[Path, tuple[int, ...] | None, bytes | None]],
) -> None:
    """Observe activity once, then detach under the existing per-lane guards."""
    if not candidates:
        return
    detached: list[tuple[Path, Path]] = []
    activity = None
    try:
        check_operation()
        root = validate_cargo_lanes_root(repo_root, lane_root=lane_root)
        root_observation = _lane_path_observation(root)
        if root_observation is None or root != lane_root:
            return
        for path, generation, settled_token in candidates:
            check_operation()
            trash = None
            try:
                if (path.parent != root or generation is None or is_indirect_directory(path)
                        or _lane_prune_generation(path) != generation or not _lane_cache_entries(path)):
                    continue
                if activity is None:
                    # This wrapper has finished using a released lane; other processes still count.
                    try:
                        processes = [process for process in active_rust_processes() if process.pid != os.getpid()]
                        activity = BuildStatusSnapshot.collect(
                            repo_root=repo_root, processes=processes, lane_root=root,
                        )
                    except OSError as error:
                        raise RustProcessScanError(f"cannot observe lane activity: {error}") from error
                    if activity.process_scan_error is not None:
                        raise RustProcessScanError(activity.process_scan_error)
                if path.name in activity.active_lanes:
                    continue
                coordinator = _lane_path_observation(root / ".lane-coordination.lock")
                if not _direct_file(coordinator):
                    raise CargoLanesRootValidationError(f"not a direct lane coordinator in {root}")
                with cargo_lane_coordination_lock(root, purpose="lane release", timeout_seconds=0.0):
                    current_root = _lane_path_observation(validate_cargo_lanes_root(repo_root, lane_root=root))
                    if (current_root is None or not os.path.samestat(root_observation, current_root)
                            or is_indirect_directory(path) or _lane_prune_generation(path) != generation
                            or _lane_path_observation(path / ".lane-cleanup-unconfirmed") is not None
                            or cargo_lock_is_busy(path) or lane_active_lock_is_held(path)):
                        continue
                    if settled_token is not None:
                        stamp = path / LANE_LAST_USED_STAMP
                        info = _lane_path_observation(stamp)
                        if (not _direct_file(info) or info.st_nlink != 1 or info.st_size > 128
                                or stamp.read_bytes().splitlines()[-1:] != [LANE_RELEASE_TAG + settled_token]):
                            continue
                    timestamp = time.strftime("%Y%m%d%H%M%S", time.gmtime())
                    trash = path.with_name(f"{path.name}.trash-{timestamp}{uuid.uuid4().int % 1000:03d}")
                    if _detach_expendable_lane_cache(path, trash):
                        detached.append((path, trash))
            except (CargoLanesRootValidationError, OSError) as error:
                _warn_lane_release(path, trash, error)
    except (CargoLanesRootValidationError, OSError, RustProcessScanError) as error:
        _warn_lane_release(candidates[0][0] if len(candidates) == 1 else lane_root, None, error)
    finally:
        # Do not age the activity observation by walking detached trees between
        # candidates. Never chmod files that may share retained hardlinks.
        for path, trash in detached:
            try:
                shutil.rmtree(trash)
            except OSError as error:
                _warn_lane_release(path, trash, error)


def release_expired_managed_lane_caches(repo_root: Path) -> None:
    """Use the native cutoff with the existing final-consumer detach owner."""
    owner = Path(__file__).resolve().parents[1]
    launcher = owner.parent / "kdr-native.cmd"
    root = default_cargo_lanes_root(repo_root)
    if owner.name != "kdr_legacy" or not launcher.is_file() or not root.is_dir():
        return
    try:
        root = _checked_cargo_lanes_path(root)
        result = run_owned(
            [str(launcher), "--expired-cargo-lanes"], check=True, timeout=30,
            env=dict(os.environ, KDR_BUILD_CHECKOUT=str(STORAGE_CHECKOUT)), stdout=subprocess.PIPE,
        )
        records = []
        for record in result.stdout.splitlines():
            name, token = record.split(b"\t")
            if re.fullmatch(rb"[0-9a-f]{32}", token) is None:
                raise ValueError("invalid native Cargo retention record")
            records.append((root / _safe_lane_name(name.decode("ascii")), token))
        candidates = [
            (path, _lane_prune_generation(path), token)
            for path, token in records if not is_indirect_directory(path)
        ]
        _release_managed_lane_caches(repo_root, root, candidates)
    except (CargoLanesRootValidationError, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"warning: KDR idle Cargo lane retention incomplete: {error}", file=sys.stderr)


def _profile_cache_entries(profile: Path) -> Iterator[Path]:
    for path in profile.iterdir():
        info = path.lstat()
        if _observation_is_indirect(info):
            continue
        if (stat.S_ISDIR(info.st_mode) and path.name in _CARGO_CACHE_DIRS
                and not has_cargo_layout_lock(path)) or (
            stat.S_ISREG(info.st_mode) and not path.name.startswith(".")
        ):
            # Only caches and uplifted artifacts inside the locked profile.
            # Lane metadata and published validation evidence are outside it.
            yield path


def _detach_expendable_lane_cache(path: Path, trash: Path) -> bool:
    """Detach profile cache only; leave the lane and lock inodes in place."""
    detached = False
    with hold_cargo_layout_locks(path) as root_held:
        if not root_held:
            return False
        for profile in cargo_profile_dirs(path, include_unlocked_artifacts=True):
            if next(_profile_cache_entries(profile), None) is None:
                continue
            with hold_cargo_layout_locks(profile) as held:
                if not held:
                    continue
                for child in _profile_cache_entries(profile):
                    if not detached:
                        trash.mkdir(exist_ok=False)
                    destination = trash / child.relative_to(path)
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    child.replace(destination)
                    detached = True
    return detached


def _profile_cache_bytes(paths: Sequence[Path]) -> int:
    """Conservatively estimate logical bytes that will leave the lane."""
    total = 0
    stack = list(paths)
    while stack:
        path = stack.pop()
        try:
            info = path.lstat()
            if _observation_is_indirect(info):
                continue
            if stat.S_ISDIR(info.st_mode):
                stack.extend(path.iterdir())
            elif stat.S_ISREG(info.st_mode):
                # Above the report's dedup threshold a retained link might
                # still account for these bytes after pruning the cache link.
                if info.st_size < HARDLINK_CHECK_MIN_BYTES or info.st_nlink == 1:
                    total += info.st_size
        except OSError:
            continue
    return total


def _lane_cache_entries(path: Path) -> list[Path]:
    try:
        return [
            child for profile in cargo_profile_dirs(path, include_unlocked_artifacts=True)
            for child in _profile_cache_entries(profile)
        ]
    except OSError:
        return []


def protected_warm_lane_names(
    lane_dirs: Sequence[Path],
    *,
    keep_warm_per_base: int,
    lane_mtime: Callable[[Path], float] | None = None,
) -> set[str]:
    if keep_warm_per_base <= 0:
        return set()

    lane_mtime = lane_last_used_mtime if lane_mtime is None else lane_mtime
    base_by_name = warm_lane_base_map({path.name for path in lane_dirs})
    grouped: dict[str, list[Path]] = {}
    for path in lane_dirs:
        if is_timestamped_lane(path.name) or not _is_warm_lane_dir(path):
            continue
        base = base_by_name[path.name]
        alternate = path.with_name(path.name.swapcase())
        try:
            # Observe this directory's semantics, including case-sensitive
            # directories on Windows and case-insensitive volumes on macOS.
            if alternate.name != path.name and path.samefile(alternate):
                base = base.lower()
        except FileNotFoundError:
            pass
        grouped.setdefault(base, []).append(path)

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
        protected.update(path.name for path in ranked[:keep_warm_per_base])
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
    _budget_report: dict[str, object] | None = None,
    lane_root: Path | None = None,
) -> list[Path]:
    lane_root = validate_cargo_lanes_root(repo_root, lane_root=lane_root)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
        lane_root=lane_root,
    )
    # Every prune, plan and report selects through here. Without process
    # evidence, "no activity seen" is a guess and must not authorize deletion.
    if snapshot.process_scan_error is not None:
        raise RustProcessScanError(
            "refusing to select Cargo lanes for pruning; lane activity is "
            f"unverified: {snapshot.process_scan_error}"
        )
    lane_dirs = snapshot.stale_lanes
    for path in lane_dirs:
        if path.name not in snapshot._lane_generations:
            snapshot._lane_generations[path.name] = _lane_prune_generation(path)
    protected = protected_warm_lane_names(
        lane_dirs,
        keep_warm_per_base=keep_warm_per_base,
        lane_mtime=snapshot.lane_mtime,
    )
    now = time.time() if now_timestamp is None else now_timestamp
    prunable: dict[str, Path] = {}
    cache_entries: dict[str, list[Path]] = {}
    size_candidates: list[Path] = []
    effective_max_total_lane_bytes = max_total_lane_bytes
    non_lane_size_bytes = non_lane_errors = 0
    if max_total_target_bytes is not None:
        non_lane_size_bytes, non_lane_errors = snapshot.non_lane_size(
            lane_root, size_workers=size_workers
        )
        target_lane_budget = max_total_target_bytes - non_lane_size_bytes
        effective_max_total_lane_bytes = (
            target_lane_budget
            if effective_max_total_lane_bytes is None
            else min(effective_max_total_lane_bytes, target_lane_budget)
        )

    def entries(path: Path) -> list[Path]:
        if path.name not in cache_entries:
            cache_entries[path.name] = _lane_cache_entries(path)
        return cache_entries[path.name]

    def select(path: Path) -> None:
        if entries(path):
            prunable[path.name] = path

    for path in lane_dirs:
        if is_timestamped_lane(path.name):
            select(path)
            continue
        if (
            max_age_days is not None
            and now - snapshot.lane_mtime(path) > max_age_days * 86400
        ):
            select(path)
            continue
        if keep_warm_per_base > 0 and path.name not in protected:
            select(path)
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
            select(path)

    if max_lane_bytes is not None and size_candidates:
        for path, (size_bytes, _errors) in snapshot.lane_size_rows(
            size_candidates, size_workers=size_workers, lane_size=lane_size,
        ):
            if size_bytes > max_lane_bytes:
                select(path)

    if effective_max_total_lane_bytes is not None:
        lane_sizes = {
            path.name: size for path, size in snapshot.lane_size_rows(
                snapshot.lane_dirs, size_workers=size_workers, lane_size=lane_size,
            )
        }
        total_bytes = sum(size_bytes for size_bytes, _errors in lane_sizes.values())

        def reclaimable_bytes(path: Path) -> int:
            return min(lane_sizes.get(path.name, (0, 0))[0], _profile_cache_bytes(entries(path)))

        projected_total_bytes = total_bytes - sum(
            reclaimable_bytes(path) for path in prunable.values()
        )
        if projected_total_bytes > effective_max_total_lane_bytes:
            lru_candidates = sorted(
                (path for path in lane_dirs if path.name not in prunable),
                key=lambda path: (
                    snapshot.lane_mtime(path),
                    path.name.casefold(),
                    path.name,
                ),
            )
            for path in lru_candidates:
                amount = reclaimable_bytes(path)
                if not amount:
                    continue
                prunable[path.name] = path
                projected_total_bytes -= amount
                if projected_total_bytes <= effective_max_total_lane_bytes:
                    break
        if _budget_report is not None:
            _budget_report.update(
                laneBytesBefore=total_bytes,
                projectedLaneBytes=projected_total_bytes,
                projectedTargetBytes=projected_total_bytes + non_lane_size_bytes
                if max_total_target_bytes is not None else None,
                unmet=projected_total_bytes > effective_max_total_lane_bytes,
                scanErrors=non_lane_errors + sum(errors for _, errors in lane_sizes.values()),
            )

    return sorted(prunable.values())


def _deferred_trash_selection(lane_root: Path) -> tuple[dict[Path, tuple[int, int]], dict[Path, str]]:
    selected, excluded = {}, {}
    for path in lane_trash_dirs(lane_root):
        info = _lane_path_observation(path)
        if info is None:
            continue
        if _observation_is_indirect(info):
            excluded[path] = "indirect"
        elif cargo_lock_is_busy(path) or lane_active_lock_is_held(path):
            excluded[path] = "active"
        elif ((path / "test-runner-logs").exists()
              or any(child.name.casefold().startswith(".cargo-messages-") for child in path.iterdir())):
            excluded[path] = "retained-validation-evidence"
        elif has_cargo_layout_lock(path) or next(cargo_profile_dirs(path), None) is not None:
            # Old whole-lane trash can contain lock inodes with open waiters.
            excluded[path] = "retained-cargo-lock-inode"
        else:
            selected[path] = (info.st_dev, info.st_ino)
    return selected, excluded


def _seed_template_max_age_days(max_age_days: float | None, keep_warm_per_base: int) -> float | None:
    """Template expiry follows the lane age limit; pruning every idle lane drops all templates."""
    if max_age_days is not None:
        return max_age_days
    return 0.0 if keep_warm_per_base == 0 else None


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
    _budget_report: dict[str, object] | None = None,
    lane_root: Path | None = None,
) -> list[Path]:
    lane_root = validate_cargo_lanes_root(repo_root, lane_root=lane_root)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
        lane_root=lane_root,
    )
    resolved_lane_root = lane_root.resolve()
    removed: list[Path] = []
    failures: list[Path | str] = []
    deferred, excluded = _deferred_trash_selection(lane_root)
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
        _budget_report=_budget_report,
        lane_root=lane_root,
    ):
        if not path.exists():
            continue
        if is_indirect_directory(path):
            print(f"warning: skipping indirect lane path: {path}", file=sys.stderr)
            continue
        resolved_path = path.resolve()
        if not resolved_path.is_relative_to(resolved_lane_root):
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
            detached = False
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
                    generation = snapshot._lane_generations.get(path.name)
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
                    detached = True
                # The lane and profile directories remain available to Cargo.
                # Delete only private detached caches, outside the lane lock.
                remove_tree_allow_readonly(trash_path)
            except OSError as exc:
                if (
                    isinstance(exc, FileNotFoundError)
                    and (trash_path is None or not trash_path.exists())
                    and (detached or not path.exists())
                ):
                    continue
                if not detached:
                    if trash_path is None and (cargo_lock_is_busy(path) or lane_active_lock_is_held(path)):
                        continue
                    failures.append(path)
                    if trash_path is not None and trash_path.exists():
                        # A later child rename can fail after an earlier one
                        # succeeded. Keep the detached entries for retry.
                        failures.append(trash_path)
                    print(
                        f"warning: failed to detach lane {path}: {exc}",
                        file=sys.stderr,
                    )
                    continue
                failures.append(trash_path)
                print(
                    f"warning: lane cache moved to deferred cleanup path {trash_path}: {exc}",
                    file=sys.stderr,
                )
                continue
        removed.append(path)
    # Only retry deferred trash present when the selection was made. New trash
    # is owned by the operation that detached it.
    for trash_path, reason in excluded.items():
        if reason == "retained-validation-evidence":
            print(f"warning: retained validation evidence in {trash_path}", file=sys.stderr)
            if not dry_run:
                failures.append(trash_path)
        elif reason == "retained-cargo-lock-inode":
            print(f"warning: retained legacy Cargo lock path in {trash_path}", file=sys.stderr)
    for trash_path, identity in deferred.items():
        if not dry_run:
            try:
                info = _lane_path_observation(trash_path)
                if (info is None or _observation_is_indirect(info)
                        or (info.st_dev, info.st_ino) != identity
                        or cargo_lock_is_busy(trash_path) or lane_active_lock_is_held(trash_path)):
                    continue
                if ((trash_path / "test-runner-logs").exists()
                        or any(child.name.casefold().startswith(".cargo-messages-")
                               for child in trash_path.iterdir())):
                    failures.append(trash_path)
                    continue
                if has_cargo_layout_lock(trash_path) or next(cargo_profile_dirs(trash_path), None) is not None:
                    continue
                # Like ordinary detached caches, recursive removal must not
                # hold the admission lock or delay compilers on other lanes.
                remove_tree_allow_readonly(trash_path)
            except OSError as exc:
                if isinstance(exc, FileNotFoundError) and not trash_path.exists():
                    continue
                failures.append(trash_path)
                print(f"warning: deferred lane cleanup still pending for {trash_path}: {exc}", file=sys.stderr)
                continue
        removed.append(trash_path)
    template_age_days = _seed_template_max_age_days(max_age_days, keep_warm_per_base)
    if template_age_days is not None:
        seed_failures: list[str] = []
        removed.extend(Path(path) for path in lane_seed.prune_templates(
            lane_root, template_age_days, dry_run=dry_run, failures=seed_failures,
        ))
        failures.extend(seed_failures)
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
    lane_root = validate_cargo_lanes_root(repo_root)
    snapshot = snapshot or BuildStatusSnapshot.collect(
        repo_root=repo_root,
        processes=processes,
        lane_mtime=lane_mtime,
    )
    budget: dict[str, object] = {}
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
        _budget_report=budget,
    )
    strays = prune_stray_cargo_target_dirs(repo_root=repo_root, dry_run=True)
    deferred, excluded = _deferred_trash_selection(lane_root)
    return {
        "type": "codexKdCargoLanePrunePlan",
        "repoRoot": str(repo_root),
        "keepWarmPerBase": keep_warm_per_base,
        "maxAgeDays": max_age_days,
        "maxLaneBytes": max_lane_bytes,
        "maxTotalLaneBytes": max_total_lane_bytes,
        "maxTotalTargetBytes": max_total_target_bytes,
        "sizeMetric": "logical bytes with partial hardlink deduplication",
        "lanes": [str(path) for path in lanes],
        "aggregateBudget": budget or None,
        "deferredTrash": [str(path) for path in deferred],
        "excludedDeferredTrash": [{"path": str(path), "reason": reason} for path, reason in excluded.items()],
        "seedTemplates": lane_seed.prune_template_plan(lane_root, template_age_days)
        if (template_age_days := _seed_template_max_age_days(max_age_days, keep_warm_per_base)) is not None
        else [],
        "strayTargetDirs": [str(path) for path in strays],
    }


def enforce_kdr_cargo_headroom(root: Path, floor: int) -> dict[str, object] | None:
    """Reclaim only when a new build would start below the configured floor."""
    # Closest existing ancestor selects the real volume on first use.
    volume = next(path for path in (root, *root.parents) if path.exists())
    free = shutil.disk_usage(volume).free
    if free >= floor:
        return None
    reclaimed = []
    for lane in sorted(existing_lane_dirs(root), key=lane_last_used_mtime):
        for row in reclaim_cargo_incremental(root, lane):
            reclaimed.append(row)
            print("KDR incremental reclamation: " + json.dumps(row), file=sys.stderr)
        if shutil.disk_usage(volume).free >= floor:
            break
    return {"freeBefore": free, "floor": floor, "reclaimed": reclaimed,
            "freeAfter": shutil.disk_usage(volume).free}


def reclaim_cargo_incremental(root: Path, lane: Path) -> Iterator[dict[str, object]]:
    """Detach only managed compiler intermediates; keep warm artifacts and proof locators."""
    root = _checked_cargo_lanes_path(root)
    if lane.parent != root or not lane.is_dir() or is_indirect_directory(lane):
        return
    marker = root / CARGO_LANES_ROOT_MARKER
    if (is_indirect_directory(marker) or not marker.is_file()
            or marker.read_text(encoding="utf-8").strip() != CARGO_LANES_ROOT_MARKER_CONTENT):
        return
    detached: list[tuple[Path, Path]] = []
    try:
        with cargo_lane_coordination_lock(root, purpose="incremental cache reclaim"):
            if (not lane.is_dir() or is_indirect_directory(lane)
                    or (lane / ".lane-cleanup-unconfirmed").exists()
                    or is_indirect_directory(lane / ".lane-active.lock")
                    or not (lane / ".lane-active.lock").is_file()
                    or lane_active_lock_is_held(lane) or cargo_lock_is_busy(lane)):
                return
            with hold_cargo_layout_locks(lane) as root_held:
                if not root_held:
                    return
                for profile in cargo_profile_dirs(lane):
                    cache = profile / "incremental"
                    if is_indirect_directory(cache) or has_cargo_layout_lock(cache):
                        continue
                    old_trash = [
                        old for old in profile.iterdir()
                        if re.fullmatch(r"\.kdr-incremental-trash-[0-9a-f]{32}", old.name)
                        and old.is_dir() and not is_indirect_directory(old)
                    ]
                    if not old_trash and not cache.is_dir():
                        continue
                    with hold_cargo_layout_locks(profile) as held:
                        if not held:
                            continue
                        detached.extend((cache, old) for old in old_trash)
                        if cache.is_dir():
                            trash = profile / (".kdr-incremental-trash-" + uuid.uuid4().hex)
                            cache.rename(trash)
                            detached.append((cache, trash))
    except (ValueError, OSError, RuntimeError) as error:
        yield {"status": "skipped", "lane": str(lane), "reason": str(error)}
    for cache, trash in detached:
        try:
            # Do not clear read-only attributes: a hardlinked file can share
            # those attributes with counterparts outside a disposable cache.
            shutil.rmtree(trash)
            yield {"status": "removed", "path": str(cache), "trash": str(trash)}
        except OSError as error:
            yield {"status": "detached", "path": str(cache), "trash": str(trash), "reason": str(error)}


def prune_stray_cargo_target_dirs(
    *,
    repo_root: Path = REPO_ROOT,
    dry_run: bool = False,
) -> list[Path]:
    target_root = TARGET_ROOT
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
    budget: dict[str, object] = {}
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
        _budget_report=budget,
    )
    detected_strays = prune_stray_cargo_target_dirs(
        repo_root=repo_root,
        dry_run=dry_run,
    )
    action = "would prune" if dry_run else "pruned"
    lines = ["target prune report"]
    if keep_warm_per_base > 0:
        lines.append(f"idle warm-lane retention quota per family: {keep_warm_per_base} "
                     "(age and size limits still apply; removing compiled caches can cause cold builds)")
    if max_age_days is not None:
        lines.append(f"max lane age: {max_age_days:g} days")
    if max_lane_bytes is not None:
        lines.append(f"max lane logical size: {format_bytes(max_lane_bytes)}")
    if max_total_lane_bytes is not None:
        lines.append(f"max aggregate lane logical size: {format_bytes(max_total_lane_bytes)}")
    if max_total_target_bytes is not None:
        lines.append(
            f"max aggregate target logical size: {format_bytes(max_total_target_bytes)}"
        )
    if budget:
        lines.append(f"projected aggregate lane size: {format_bytes(budget['projectedLaneBytes'])}")
        if budget["projectedTargetBytes"] is not None:
            lines.append(f"projected aggregate target size: {format_bytes(budget['projectedTargetBytes'])}")
    if budget.get("unmet"):
        lines.append(
            "aggregate budget not projected to be met with eligible cache; "
            "active, retained and unverified bytes remain charged"
        )
    if budget.get("scanErrors"):
        lines.append("aggregate budget estimate is incomplete because some paths could not be measured")
    if removed:
        for path in removed:
            lines.append(f"{action}: {path}")
    else:
        lines.append("no eligible stale lane caches to prune")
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
