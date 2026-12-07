
from __future__ import annotations

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    owner = _Path(__file__).resolve()
    if owner.parent.name == "kdr_legacy":
        checkout = owner.parents[4] / "KDR"
        launcher = checkout / "scripts" / "backend"
        if (launcher / "kdr" / "__init__.py").is_file():
            _sys.path[:0] = [str(checkout), str(launcher)]
        else:
            _sys.path.insert(0, str(checkout / "backend"))
    else:
        _sys.path.insert(0, str(owner.parents[2]))


import argparse
import base64
from contextlib import contextmanager
from contextlib import ExitStack
from contextvars import ContextVar
from dataclasses import dataclass
from dataclasses import field
import errno
import hashlib
import json
import math
import os
import platform
from pathlib import Path
from pathlib import PureWindowsPath
import re
import shutil
import stat
import subprocess
import sys
import time
import tomllib
import uuid
from typing import Callable
from typing import BinaryIO
from typing import Iterator
from typing import Mapping
from typing import Sequence
from typing import TextIO

# Keep the original runner import surface. Workload scripts and older integrations
# also import private helpers; implementation modules import their owners directly.
from scripts.build.managed_cargo.paths import REPO_ROOT  # noqa: E402

if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.common.process_owner import run_owned, CleanupFailed, check_operation  # noqa: E402
from scripts.build.cargo_resources import BuildLease, _inherited_lease, budget_command, run_build  # noqa: E402
from scripts.common.atomic_json import write_bytes_atomic, write_json_atomic  # noqa: E402
from scripts.common.owned_files import owned_file  # noqa: E402

from scripts.common.tool_versions import cargo_lane_patterns  # noqa: E402
from scripts.build.rust_tool_env import cargo_package_specs, local_rust_env  # noqa: E402
from scripts.build import lane_seed  # noqa: E402

from scripts.build.rust_build_status_support import (  # noqa: E402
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

from scripts.build.managed_cargo.build_context import (
    _check_cargo_toolchain,
    _external_target,
    _guard_cargo_checkout_cwd,
    _relocated_cargo_env,
    _rustc_identity,
    _rustup_active_toolchain,
    cargo_build_context,
    cargo_lane_native_output_path,
    cargo_lane_root_for_build,
    RUST_MIN_STACK_BYTES,
)
from scripts.build.managed_cargo.bundle import (
    _build_unit_dir,
    _bundle_execution_identity,
    _cache_evidence_summary,
    _cargo_executables,
    _cargo_tail,
    _file_sha256,
    _indexed_bundle_paths,
    _newest_indexed_bundle,
    _observe_bundle_producer,
    _package_option_spelling,
    _provenance_path_parts,
    _prune_bundle_store,
    _recorded_file_match,
    _recover_managed_bundle,
    _report_bundle_receipt,
    _reuse_bundle,
    _reuse_decision,
    _reuse_key,
    _verified_receipt,
    _write_receipt,
    bundle_index_path,
    ARTIFACT_RECEIPT_NAME,
    BUNDLE_RECEIPT_NAME,
    BUNDLE_RECEIPT_VERSION,
    bundle_store_root,
    find_reusable_bundle,
    freeze_bundle,
    index_bundle,
    verify_bundle_provenance,
)
from scripts.build.managed_cargo.cargo_command import (
    _auto_lane_base,
    _cargo_command_with_message_format,
    _cargo_command_with_target_dir,
    _cargo_profile_options,
    _cargo_subcommand_index,
    _cargo_target_dir_is_present,
    _cargo_watch_exec_with_target_dir,
    _normalized_target_dir,
    _pin_native_cargo_build_dir,
    _require_reserved_target_dir,
    FREEZE_MESSAGE_FORMAT,
    NEXTEST_GLOBAL_OPTIONS_WITH_VALUES,
)
from scripts.build.managed_cargo.execution import (
    _build_storage_volume,
    _preflight_build_storage,
    run_in_cargo_lane,
)
from scripts.build.managed_cargo.locking import (
    _binary_file_lock_is_busy,
    _cargo_lock_file_is_busy,
    _cargo_profile_locks_are_busy,
    _is_file_lock_contention,
    _is_v8_gn_source_link,
    _lock_open_denial,
    _process_is_running,
    _release_binary_file_lock,
    _try_acquire_binary_file_lock,
    _write_lane_coordination_holder,
    cargo_lane_coordination_lock,
    cargo_lock_is_busy,
    describe_lane_coordination_holder,
    lane_active_lock_is_held,
    LaneCoordinationTimeout,
    locked_lane_names,
)
from scripts.build.managed_cargo.paths import (
    _checked_cargo_lanes_path,
    _has_build_unit_fingerprint,
    _is_warm_lane_dir,
    _lane_path_observation,
    _lane_prune_generation,
    _observation_is_indirect,
    _safe_lane_name,
    BUILD_ROOT,
    BYTES_PER_GIB,
    BYTES_PER_KIB,
    BYTES_PER_MIB,
    cargo_lanes_root,
    CARGO_LANES_ROOT_MARKER,
    CARGO_LANES_ROOT_MARKER_CONTENT,
    CargoLanesRootValidationError,
    default_cargo_lanes_root,
    DEFAULT_LANE_SIZE_WORKERS,
    DEFAULT_PRUNE_KEEP_WARM_PER_BASE,
    DEFAULT_PRUNE_MAX_AGE_DAYS,
    DEFAULT_TARGET_WARN_BYTES,
    env_active_lane_names,
    existing_lane_dirs,
    is_cargo_artifact_dir,
    is_indirect_directory,
    is_protected_target_dir_name,
    is_stray_cargo_target_dir,
    is_timestamped_lane,
    is_windows_junction,
    lane_last_used_mtime,
    LANE_LAST_USED_STAMP,
    LANE_SUFFIX_RE,
    lane_trash_dirs,
    LANE_TRASH_RE,
    MAX_LANE_SIZE_WORKERS,
    PROTECTED_TARGET_DIR_NAMES,
    PROTECTED_TARGET_DIR_PREFIXES,
    remove_tree_allow_readonly,
    source_lane_name,
    source_root_identity,
    stray_cargo_target_dirs,
    TARGET_ROOT,
    TIMESTAMPED_LANE_RE,
    validate_cargo_lanes_root,
    warm_lane_base,
    warm_lane_base_map,
    warm_lane_rank,
)
from scripts.build.managed_cargo.pruning import (
    _deferred_trash_selection,
    _detach_expendable_lane_cache,
    _seed_template_max_age_days,
    enforce_kdr_cargo_headroom,
    protected_warm_lane_names,
    prunable_lane_dirs,
    prune_stale_lanes,
    prune_stale_lanes_plan,
    prune_stale_lanes_report,
    prune_stray_cargo_target_dirs,
    reclaim_cargo_incremental,
)
from scripts.build.managed_cargo.reservation import (
    _busy_lane_paths,
    _lane_cache_affinity,
    _lane_compile_kind,
    _lane_duration_samples,
    _lane_reservation_candidates,
    _LaneQueueTicket,
    _lanes_in_use,
    _nonnegative_wait_seconds,
    _observe_lane_duration,
    _prefer_busy_warm_lane,
    _prefer_warm_auto_family,
    _read_lane_build_context,
    _reservation_coordination_lock,
    _reservation_pass,
    _ReservationProgress,
    _retain_cleanup_failure,
    DEFAULT_LANE_SEED_REFRESH_SECONDS,
    DEFAULT_MAX_ACTIVE_LANES_PER_BASE,
    initialize_cargo_lanes_root,
    LANE_COORDINATION_DENIED_LIMIT_SECONDS,
    LANE_COORDINATION_GRACE_SECONDS,
    LANE_COORDINATION_RETRY_FLOOR_SECONDS,
    lane_fifo_enabled,
    LANE_QUEUE_TICKET_STALE_SECONDS,
    lane_seed_refresh_seconds,
    lane_seeding_enabled,
    LaneReservationCandidate,
    max_active_lanes_per_base,
    reserve_cargo_lane,
)
from scripts.build.managed_cargo.source_tree import (
    _capture_build_source,
    _cargo_configs_from,
    _CHECKOUT_INVENTORY,
    _in_source_inventory,
    _internal_source_link,
    _manifest_sha256,
    _mirror_slot_distance,
    _mirror_state_path,
    _parse_expected_source_files,
    _pin_verification_source,
    _posix_parents,
    _require_captured_manifest,
    _require_removed_source_files,
    _require_source_output_separation,
    _rust_compile_time_macros,
    _source_file_stamp,
    _source_generation_matches,
    _source_manifest,
    _source_mirror_ineligibility,
    _source_mirror_skip_reason,
    _source_mode,
    _SourceManifest,
    checkout_inventory,
    SOURCE_MIRROR_CONTENT_CACHE_BYTES,
    SOURCE_MIRROR_MODES,
    SOURCE_MIRROR_SUBCOMMANDS,
    source_mirrors_root,
    SOURCE_MIRRORS_ROOT_ENV,
    SOURCE_TREE_DIRS,
    SOURCE_TREE_FILES,
    source_tree_files,
    source_tree_manifest,
    SOURCE_TREE_SKIP_DIRS,
    sync_source_mirror,
)
from scripts.build.managed_cargo.status import (
    _CARGO_LANE_PATTERNS,
    _classify_rust_process,
    _lane_name_from_command_line,
    _process_path_key,
    active_rust_processes,
    active_rust_processes_windows,
    BuildStatusSnapshot,
    JUST_FIXED_LANE_NAMES,
    JUST_FIXED_LANE_RE,
    JUST_LANE_RE,
    lane_name_for_process,
    LANE_RE,
    RUST_PROCESS_CANDIDATE_NAMES,
    rust_process_key,
    RUST_PROCESS_NAMES,
    RUST_PROCESS_TOKEN_RE,
    RUST_WRAPPER_PROCESS_NAMES,
    RustProcess,
    RustProcessClassification,
    RustProcessScanError,
    SCRIPT_LANE_RE,
    WINDOWS_PROCESS_SCAN_TIMEOUT_SECONDS,
    WINDOWS_RUST_PROCESS_FILTER,
)
from scripts.build.managed_cargo.timing import (
    _physical_memory_gib,
    _timing_profile_inputs,
    build_timing_profile,
)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Build or locate source-bound Cargo artifacts and inspect managed lanes.",
        epilog="Use the smallest Cargo target that satisfies the artifact contract. "
        "Run from the selected checkout's codex-rs. For isolated edits use "
        "kdr tools workspace; for a declared source A/B use controlled_ab.py.",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)
    subparsers.add_parser(
        "lane-affinity", help="Compute Cargo lane affinity from a JSON argument array on stdin."
    )
    subparsers.add_parser("lanes", help="Show active/stale Cargo target lanes.")
    disk_parser = subparsers.add_parser(
        "disk", help="Show KDR's managed Cargo target disk usage and warnings."
    )
    disk_parser.add_argument("--warn-gib", type=positive_float, default=250.0)
    prune_parser = subparsers.add_parser(
        "prune", help="Remove inactive target/lanes directories."
    )
    add_prune_arguments(prune_parser)
    prune_parser.add_argument("--skip-disk-report", action="store_true")
    prune_parser.add_argument(
        "--json-plan",
        action="store_true",
        help="Emit the destructive prune plan as JSON without deleting anything.",
    )
    optimize_parser = subparsers.add_parser(
        "optimize", help="Prune inactive lanes while retaining warm build directories."
    )
    add_prune_arguments(optimize_parser)
    source_parser = subparsers.add_parser(
        "source-manifest", help="Print the managed source manifest of an isolated in-place build input."
    )
    source_parser.add_argument("--repo-root", type=Path, required=True)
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
    run_lane_parser.add_argument("--repo-root", type=Path, required=True)
    run_lane_parser.add_argument("--lanes-root", type=Path)
    run_lane_parser.add_argument(
        "--warm-wait-seconds",
        type=_nonnegative_wait_seconds,
        default=None,
        help="Mirrored builds: wait this long for a busy warm lane before starting a cold sibling; omit for "
        "advisory warm/overflow estimates. In-place builds start a sibling after 60s.",
    )
    run_lane_parser.add_argument(
        "--no-cold-overflow", action="store_true",
        help="Forbid cold siblings behind a busy reusable lane.",
    )
    run_lane_parser.add_argument(
        "--max-active-lanes",
        type=positive_int,
        help="Lanes of this family that may build at once (default: "
        "CODEX_CARGO_LANE_MAX_ACTIVE_PER_BASE, or 3 in place and "
        f"{DEFAULT_MAX_ACTIVE_LANES_PER_BASE} mirrored).",
    )
    run_lane_parser.add_argument(
        "--timing-json",
        type=Path,
        help="Write a new JSON receipt with wall time, lane/resource admission, Cargo execution "
        "and reuse observations (never overwrite).",
    )
    run_lane_parser.add_argument(
        "--observe-units", action="store_true",
        help="With --timing-json, report actual Cargo artifact freshness and unit identities; run Cargo.",
    )
    compare_parser = subparsers.add_parser(
        "compare-timing-profiles", help="Compare captured managed Cargo build settings before combining timings.",
    )
    compare_parser.add_argument("baseline", type=Path)
    compare_parser.add_argument("candidate", type=Path)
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
        help="auto (default): eligible --freeze-bundle builds and sealed external "
        "snapshots (no .git, no warm lane of their own) build incrementally in the "
        "nearest free shared slot through a content-synced copy; always: require "
        "that; never: build in place in the "
        "source-root lane.",
    )
    run_lane_parser.add_argument(
        "--freeze-bundle",
        type=Path,
        help="New directory: copy the built (or reused) executables there "
        f"(read-only) with {BUNDLE_RECEIPT_NAME} before the lane is released. "
        "Before reuse or admission, binds the output to the workspace and source manifest. "
        "If an in-place checkout changes during a successful build, paths that were not compiled "
        "inputs of it are recorded as sourceDrift and the bundle stays verified for the pre-build "
        "manifest; a changed compiled input rebuilds automatically, at most twice. If inputs still "
        f"change, an ordinary freeze retains the executables with {ARTIFACT_RECEIPT_NAME} instead: "
        "no source verification or exact reuse. "
        "Explicit source pins and requested source or link captures still require source proof. "
        "If an attempt ends before publication, retry the same destination from the same workspace "
        "with a new timing path; a retry after the checkout moved builds the current source. "
        "Sealed snapshots without it freeze into the local bundle store.",
    )
    run_lane_parser.add_argument(
        "--expected-source-sha256",
        help="With --freeze-bundle, require the already pinned managed source manifest SHA-256.",
    )
    run_lane_parser.add_argument(
        "--expected-source-file", action="append", default=[], metavar="PATH=SHA256|absent",
        help="With --freeze-bundle, require an edit or delivery's source identity before reuse or Cargo. "
        "Use a repository-relative POSIX path and the post-edit SHA-256 (or absent for a deletion); repeatable.",
    )
    run_lane_parser.add_argument(
        "--record-link-crate", action="append", default=[],
        help="With --freeze-bundle, retain exact Cargo rlibs/fingerprints and source hashes for a named crate; repeatable. No binary-only reuse.",
    )
    run_lane_parser.add_argument(
        "--capture-source-file", action="append", default=[], metavar="REPO_RELATIVE_PATH",
        help="Retain exact pre-Cargo source bytes in the receipt; repeatable, 4 MiB encoded total. Requires an explicit freeze and executes Cargo.",
    )
    run_lane_parser.add_argument(
        "--rebuild",
        action="store_true",
        help="Build even when an exact frozen bundle already exists.",
    )
    run_lane_parser.add_argument("command_args", nargs=argparse.REMAINDER)
    provenance = subparsers.add_parser(
        "verify-bundle", help="Check a known frozen binary and selected sources against its receipt.",
        description="Read the adjacent build receipt and hash the requested binary and source files. "
        "Does not run Cargo, search bundle stores, or establish full source freshness or reuse eligibility.",
        epilog="Exit 0: all requested identities match. Exit 1: mismatch with no unavailable "
        "evidence. Exit 2: invalid or unavailable evidence.",
    )
    provenance.add_argument("--bundle", type=Path, required=True, help="known frozen bundle directory")
    provenance.add_argument("--binary", required=True, help="exact local executable name from the receipt")
    provenance.add_argument("--repo-root", type=Path, required=True, help="expected recorded source checkout")
    provenance.add_argument("--source-file", action="append", default=[], metavar="REPO_RELATIVE_PATH",
                            help="also compare this source file with its recorded raw SHA-256 (repeatable)")
    find_parser = subparsers.add_parser(
        "find-bundle",
        help="Print a frozen bundle built from identical compiled inputs and settings.",
        description="Run from the source's codex-rs with the exact run-lane command. "
        "Candidates come from the local bundle index (artifact-only receipts are never indexed). "
        "Exit 0 prints the newest matching bundle directory (or its existing JSON "
        "receipt with --receipt). Exit 1 reports no exact match; never builds.",
    )
    find_output = find_parser.add_mutually_exclusive_group()
    find_output.add_argument(
        "--receipt",
        action="store_true",
        help=f"Print the existing {BUNDLE_RECEIPT_NAME} JSON instead of the bundle "
        "directory; never build or synthesize a receipt.",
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
    keep_warm_per_base = getattr(args, "keep_warm_per_base", None)
    max_age_days = getattr(args, "max_age_days", None)
    if getattr(args, "all", False):
        keep_warm_per_base = 0
        max_age_days = None

    try:
        if args.command == "lane-affinity":
            command = json.load(sys.stdin)
            if not isinstance(command, list) or not all(isinstance(value, str) for value in command):
                raise ValueError("lane-affinity requires a JSON array of strings")
            print(_auto_lane_base(command))
        elif args.command == "lanes":
            print(lane_report())
        elif args.command == "disk":
            print(target_disk_report(warn_bytes=warn_bytes_from_gib(args.warn_gib)))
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
                    size_workers=args.size_workers,
                )
            )
        elif args.command == "source-manifest":
            root = _checked_cargo_lanes_path(args.repo_root)
            if not root.is_dir():
                raise ValueError(f"--repo-root is not a directory: {root}")
            print(json.dumps(source_tree_manifest(root), sort_keys=True))
        elif args.command == "run-lane":
            if args.expected_source_sha256 is not None:
                if args.freeze_bundle is None:
                    raise ValueError("--expected-source-sha256 requires --freeze-bundle")
                if not re.fullmatch(r"[0-9a-fA-F]{64}", args.expected_source_sha256):
                    raise ValueError("--expected-source-sha256 must be a 64-digit SHA-256")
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
                forbid_cold_overflow=args.no_cold_overflow,
                max_active_lanes=args.max_active_lanes,
                source_mirror=args.source_mirror,
                freeze_bundle_dir=args.freeze_bundle,
                record_link_crates=args.record_link_crate,
                capture_source_files=args.capture_source_file,
                observe_units=args.observe_units,
                rebuild=args.rebuild,
                expected_source_sha256=(args.expected_source_sha256.lower()
                                        if args.expected_source_sha256 is not None else None),
                expected_source_files=args.expected_source_file,
            )
        elif args.command == "compare-timing-profiles":
            baseline = build_timing_profile(args.baseline)
            candidate = build_timing_profile(args.candidate)
            differences = sorted(key for key, value in baseline["settings"].items()
                                 if candidate["settings"][key] != value)
            print(json.dumps({"compatible": not differences, "differences": differences,
                              "baseline": baseline, "candidate": candidate}))
            return 1 if differences else 0
        elif args.command == "verify-bundle":
            result, code = verify_bundle_provenance(args.bundle, args.binary, args.repo_root, args.source_file)
            print(json.dumps(result, indent=2))
            return code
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
                "status": "hit" if bundle is not None else "miss", "decisions": reuse_decisions,
                "cargoFreshness": "not_run", "compilerCache": "not_run",
            })), file=sys.stderr)
            if bundle is None:
                print(f"no matching bundle ({scanned} receipts scanned)", file=sys.stderr)
                return 1
            _report_bundle_receipt(bundle, emit_json=args.receipt)
            if not args.receipt:
                print(bundle)
        else:
            parser.error(f"unknown command {args.command}")
    except (CargoLanesRootValidationError, OSError, RuntimeError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        if isinstance(exc, CleanupFailed):
            for note in getattr(exc, "__notes__", ()):
                print(f"note: {note}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
