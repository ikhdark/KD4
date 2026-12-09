"""Run an admitted Cargo workload and publish managed build results."""

from __future__ import annotations

from contextlib import ExitStack
import hashlib
import json
import os
import platform
from pathlib import Path
import re
import shutil
import stat
import sys
import time
import uuid
from typing import Sequence

from scripts.common.process_owner import (
    check_operation,
    CleanupFailed,
    OperationDeadlineExceeded,
)
from scripts.build.cargo_resources import (
    _inherited_lease,
    budget_command,
    BuildLease,
    run_build,
)
from scripts.common.atomic_json import write_json_atomic
from scripts.common.benchmark_attribution import checkout_observation, reconcile_checkout
from scripts.build.rust_tool_env import local_rust_env
from scripts.build import lane_seed
from kdr import implementation_path
from scripts.build.managed_cargo import RUNNER_SOURCE_PATHS

from .build_context import (
    _check_cargo_toolchain,
    _guard_cargo_checkout_cwd,
    _relocated_cargo_env,
    _require_same_cargo_configuration,
    _rustc_identity,
    _rustup_active_toolchain,
    cargo_build_context,
    cargo_lane_native_output_path,
    cargo_lane_root_for_build,
    cargo_needs_native_output_preflight,
    CargoConfigurationChanged,
    RUST_MIN_STACK_BYTES,
)
from .bundle import (
    _bundle_execution_identity,
    _cache_evidence_summary,
    _cargo_executables,
    _follow_cargo_messages,
    _compiled_input_drift,
    _file_sha256,
    _index_published_bundle,
    _lookup_indexed_bundles,
    _observe_bundle_producer,
    _path_preview,
    _recover_managed_bundle,
    _report_bundle_receipt,
    _reuse_bundle,
    _reuse_key,
    _write_artifact_receipt,
    _write_receipt,
    BUNDLE_RECEIPT_VERSION,
    bundle_store_root,
    CompiledInputsChanged,
    freeze_bundle_publication,
    FROZEN_SOURCE_REBUILDS,
    rebuild_for_changed_inputs,
    SOURCE_DRIFT_PATH_LIMIT,
)
from .cargo_command import (
    _auto_lane_base,
    _cargo_command_with_message_format,
    _cargo_command_with_target_dir,
    _cargo_invocation_index,
    _cargo_subcommand_index,
)
from .locking import _try_acquire_binary_file_lock
from .paths import (
    _checked_cargo_lanes_path,
    _is_warm_lane_dir,
    BUILD_ROOT,
    cargo_lanes_root,
    CargoLanesRootValidationError,
    default_cargo_lanes_root,
    lane_seed_pending,
    REPO_ROOT,
    STORAGE_CHECKOUT,
    source_lane_name,
    source_root_identity,
)
from .pruning import enforce_kdr_cargo_headroom, release_expired_managed_lane_caches
from .reservation import (
    _lane_cache_affinity,
    _lane_compile_kind,
    _observe_lane_duration,
    _prefer_warm_auto_family,
    _read_lane_build_context,
    _retain_cleanup_failure,
    IN_PLACE_MAX_ACTIVE_LANES_PER_BASE,
    IN_PLACE_SIBLING_WAIT_SECONDS,
    LANE_COORDINATION_GRACE_SECONDS,
    lane_seed_refresh_seconds,
    lane_seeding_enabled,
    max_active_lanes_per_base,
    reserve_cargo_lane,
)
from .source_tree import (
    AdmittedSourceUnavailable,
    _capture_build_source,
    _mirror_slot_distance,
    _mirror_state_path,
    _parse_expected_source_files,
    _pin_verification_source,
    _require_captured_manifest,
    _require_removed_source_files,
    _require_source_output_separation,
    _source_generation_drift,
    _source_generation_matches,
    _source_manifest,
    _source_mirror_skip_reason,
    SOURCE_MIRROR_MODES,
    source_inventory_scope,
    source_mirrors_root,
    source_tree_manifest,
    sync_source_mirror,
)
from .timing import (
    _physical_memory_gib,
    _timing_profile_inputs,
)


def _build_storage_volume(directory: Path) -> Path:
    """Find the volume for an existing or not-yet-created output directory."""
    for parent in (directory, *directory.parents):
        try:
            mode = parent.stat().st_mode
        except FileNotFoundError:
            if os.path.lexists(parent):
                raise ValueError(f"build output has a dangling directory link: {parent}")
            continue
        if not stat.S_ISDIR(mode):
            raise ValueError(f"build output requires a directory: {parent}")
        return parent
    raise ValueError(f"cannot locate a volume for build output: {directory}")


def _preflight_build_storage(directory: Path, *, bytes_needed: int = 1) -> None:
    # A snapshot, not a reservation: new artifact sizes and later writes
    # cannot be known before Cargo. For a reuse copy the payload size is known.
    free = shutil.disk_usage(_build_storage_volume(directory)).free
    if free < bytes_needed:
        raise ValueError(f"insufficient build output space for {directory}: {free} free, need {bytes_needed} bytes")


def _sample_build_phases(lease, record):
    """Sample only this job. Equal adjacent samples are estimates, not process spans."""
    phases = record["compileAndLink"] = {
        "status": "unobserved", "compilerOnlyMs": None, "linkerPresentMs": None,
        "otherOrUnknownMs": None, "samples": 0, "failedSamples": 0,
        "scope": "250ms job image census; estimates from adjacent matching observations; "
                 "rustc may wait for the linker; short phases, in-process linkers, and tails can be missed",
    }
    last_ms, last_kind = None, None
    linkers = {"link", "lld", "lld-link", "rust-lld", "ld", "ld.lld", "mold"}

    def poll():
        nonlocal last_ms, last_kind
        now = time.perf_counter() * 1000
        if lease.job is None or last_ms is not None and now - last_ms < 250:
            return
        try:
            rows = lease.job.member_memory_receipts(include_census=True)["members"]
            images = {os.path.splitext(os.path.basename(row["image_path"]))[0].casefold()
                      for row in rows if row.get("image_path")}
            kind = ("linkerPresentMs" if images & linkers else
                    "compilerOnlyMs" if "rustc" in images and not any(not r.get("image_path") for r in rows)
                    else "otherOrUnknownMs")
            phases["samples"] += 1
        except (OSError, ValueError, TimeoutError) as error:
            phases["failedSamples"] += 1
            phases["lastError"] = str(error)
            kind = None
        if last_ms is not None:
            bucket = kind if kind is not None and last_kind == kind and now - last_ms <= 500 else "otherOrUnknownMs"
            phases[bucket] = (phases[bucket] or 0) + now - last_ms
        if kind is not None:
            phases["status"] = "sampled"
            if kind != "otherOrUnknownMs":
                phases[kind] = phases[kind] or 0
        last_ms, last_kind = now, kind

    return poll


class _PrelaunchCargoConfigurationRetry(CompiledInputsChanged):
    """A proven configuration conflict eligible for bounded re-admission."""


@rebuild_for_changed_inputs
def run_in_cargo_lane(
    *,
    repo_root: Path,
    requested_lane: str,
    command: Sequence[str],
    lane_root: Path | None = None,
    lock_timeout_seconds: float = LANE_COORDINATION_GRACE_SECONDS,
    timing_path: Path | None = None,
    warm_wait_seconds: float | None = None,
    forbid_cold_overflow: bool = False,
    max_active_lanes: int | None = None,
    source_mirror: str = "auto",
    freeze_bundle_dir: Path | None = None,
    record_link_crates: Sequence[str] = (),
    capture_source_files: Sequence[str] = (),
    observe_units: bool = False,
    rebuild: bool = False,
    expected_source_sha256: str | None = None,
    expected_source_files: Sequence[str] = (),
    source_rebuilds: Sequence[dict[str, object]] = (),
) -> int:
    """Reuse a compatible warm build directory and run the command.

    Sealed external snapshots (no .git) reuse an exact frozen bundle when one
    exists; otherwise they build in the nearest free content-synced mirror slot
    and freeze their executables (into --freeze-bundle or the bundle store). A
    frozen in-place build keeps its source proof when nothing it compiled
    changed meanwhile; `source_rebuilds` lists the earlier attempts of this
    call whose compiled inputs did change.
    """
    if sys.version_info < (3, 14):
        raise ValueError(f"KDR managed builds require Python 3.14+; running {sys.executable}")
    if not command:
        raise ValueError("run-lane requires a command after --")
    if source_mirror not in SOURCE_MIRROR_MODES:
        raise ValueError(f"unknown source mirror mode {source_mirror!r}")
    materialize_internal_file_links = False
    if expected_source_files and freeze_bundle_dir is None:
        raise ValueError("--expected-source-file requires --freeze-bundle")
    lab_root = Path.cwd().resolve()
    lab_custody = repo_root / "kd4-lab-source.json"
    if not os.path.lexists(lab_custody) and lab_root.is_relative_to(repo_root):
        lab_custody = lab_root / "kd4-lab-source.json"
    if os.path.lexists(lab_custody):
        if lab_custody.is_symlink() or lab_custody.is_junction() or not lab_custody.is_file():
            raise ValueError("KD4 lab entrypoint custody is redirected or not a file")
        with lab_custody.open("rb") as custody_stream:
            raw_custody = custody_stream.read(4097)
        if len(raw_custody) > 4096:
            raise ValueError("KD4 lab entrypoint custody exceeds its size bound")
        custody = json.loads(raw_custody)
        if not isinstance(custody, dict):
            raise ValueError("invalid KD4 lab entrypoint custody")
        if custody.get("schema") == "kdr-kd4-lab-entrypoint-v1" and lab_custody.parent == repo_root:
            digest = custody.get("main_sha256")
            if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
                raise ValueError("invalid KD4 lab entrypoint custody")
            expected_source_files = (*expected_source_files, f"main.rs={digest}")
        elif custody.get("schema") == "kdr-kd4-lab-workspace-v2":
            files = custody.get("files")
            if (lab_custody.parent.parent != repo_root / "codex-rs"
                    or not lab_custody.parent.name.startswith(".kdr-native-lab-")
                    or not isinstance(files, dict) or files.keys() != {"Cargo.toml", "Cargo.lock", "main.rs"}
                    or any(not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest)
                           for digest in files.values())):
                raise ValueError("invalid KD4 lab workspace custody")
            if freeze_bundle_dir is None or "--locked" not in command or "--offline" not in command:
                raise ValueError("KD4 native lab requires a frozen bundle and an offline locked build")
            relative = lab_custody.parent.relative_to(repo_root).as_posix()
            expected_source_files = (*expected_source_files,
                                     *(f"{relative}/{name}={digest}" for name, digest in files.items()))
        else:
            raise ValueError("invalid KD4 lab entrypoint custody")
    expected_files = _parse_expected_source_files(expected_source_files)
    # A caller-pinned manifest names one exact source; a later one cannot satisfy it.
    caller_pinned_source = expected_source_sha256 is not None
    requires_source_provenance = (expected_source_sha256 is not None
                                  or bool(expected_files or record_link_crates or capture_source_files))
    expected_removed = [path for path, digest in expected_files.items() if digest is None]
    if record_link_crates:
        if freeze_bundle_dir is None or any(not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name) for name in record_link_crates):
            raise ValueError("--record-link-crate needs crate names and an explicit --freeze-bundle")
        # Existing binary-only receipts cannot prove a requested link-input capture.
        rebuild = True
    if capture_source_files:
        if freeze_bundle_dir is None:
            raise ValueError("--capture-source-file requires --freeze-bundle")
        # Old binary receipts cannot establish bytes that were not retained.
        rebuild = True
    if freeze_bundle_dir is not None:
        freeze_bundle_dir = freeze_bundle_dir.absolute()
        if os.path.lexists(freeze_bundle_dir):
            raise ValueError(f"--freeze-bundle must name a new directory: {freeze_bundle_dir}")
        if timing_path is not None and timing_path.resolve().is_relative_to(freeze_bundle_dir.resolve()):
            raise ValueError("--timing-json must be outside the new --freeze-bundle directory")
    started = time.perf_counter()
    record = {"command": list(command), "requestedLane": requested_lane,
              "cargoBuildJobs": os.environ.get("CARGO_BUILD_JOBS"),
              "exitCode": None, "cargoExitCode": None, "status": "running"}
    if expected_files:
        record["expectedSourceFiles"] = {"files": expected_files, "initialMatch": False}
    if source_rebuilds:
        record["sourceRebuilds"] = [dict(row) for row in source_rebuilds]
    timing_evidence = None
    reuse_source_checked = False
    resource_lease = None
    producer = None
    destination_owner = None
    late_bundle_lookup = None
    bundle_handoff = None
    pin = None
    operation_error = None
    reuse_decisions: list[dict[str, object]] = []
    cache_reuse = {
        "frozenBinary": {"status": "not_requested", "decisions": reuse_decisions},
        "cargoFreshness": {"status": "not_run"},
        "compilerCache": {"status": "not_run"},
    }
    record["cacheReuse"] = cache_reuse
    if freeze_bundle_dir is not None:
        _require_source_output_separation(repo_root, freeze_bundle_dir)
    if timing_path is not None:
        _require_source_output_separation(repo_root, timing_path)
        # Readers may observe a live build. Reserve the destination without
        # exposing an empty/partial JSON file or weakening no-overwrite admission.
        # A rebuild continues the record this call already reserved.
        try:
            write_json_atomic(timing_path, record, exclusive=not source_rebuilds)
        except FileExistsError:
            # The OS text names a temporary file, not the cause. A failed run keeps its
            # record as well, so a retry needs a new destination too.
            raise ValueError(f"--timing-json already exists: {timing_path}; timing records are never "
                             "overwritten, including the record of a failed run, so choose a new path") from None

    def mirror_refusal(reason: str) -> ValueError:
        message = f"--source-mirror always: {reason}"
        message += (". If relocation is optional and the source workspace is isolated, "
                    "retry with --source-mirror never to keep the original Cargo configuration")
        if timing_path is not None:
            message += ". Use a new --timing-json path for any retry; this attempt keeps its receipt"
        return ValueError(message)

    def require_prelaunch_configuration(root, env, snapshot, *, phase, cwd=None):
        try:
            _require_same_cargo_configuration(
                root, command, env, snapshot, phase=phase, cwd=cwd,
            )
        except CargoConfigurationChanged as error:
            if requires_source_provenance or len(source_rebuilds) >= FROZEN_SOURCE_REBUILDS:
                raise
            # Use the same retry budget as source drift. The next attempt
            # starts only after this attempt settles its lane, leases, and
            # receipt. Keep the named destination's source pin under custody.
            raise _PrelaunchCargoConfigurationRetry(
                error.paths, f"Cargo configuration changed {phase}", None,
            ) from error

    try:
        if not repo_root.is_dir():
            # The lane is named for this root; a mistyped root would silently
            # share one mislabeled lane between different sources.
            raise ValueError(f"--repo-root is not a directory: {repo_root}")
        direct_cargo = Path(command[0]).stem.lower() == "cargo"
        cargo_index = _cargo_subcommand_index(command) if direct_cargo else None
        subcommand = command[cargo_index] if cargo_index is not None else None
        capture_commands = ("build", "b", "check", "c")
        if freeze_bundle_dir is not None:
            # Per-target rustc/linker arguments require explicit capture but
            # still do not qualify for frozen binary reuse.
            capture_commands += ("rustc",)
            if subcommand not in capture_commands:
                raise ValueError("--freeze-bundle requires a direct Cargo build, check or rustc command")
        if observe_units and (timing_path is None or subcommand not in capture_commands):
            raise ValueError("--observe-units requires --timing-json and a direct Cargo build or check")
        _guard_cargo_checkout_cwd(command, repo_root)
        if freeze_bundle_dir is not None:
            _preflight_build_storage(freeze_bundle_dir.parent)
        owner_root = repo_root
        explicit_lane_root = lane_root is not None
        external = source_root_identity(repo_root.resolve()) != source_root_identity(REPO_ROOT)
        if external:
            # Snapshot lanes stay with the owning checkout:
            # short target paths and nothing written into the sealed tree.
            owner_root = REPO_ROOT
            if lane_root is None:
                lane_root = cargo_lanes_root(REPO_ROOT)
        child_env = os.environ.copy()
        child_env.update(local_rust_env(child_env, repo_root=repo_root, which=shutil.which))
        child_env.setdefault("RUST_MIN_STACK", RUST_MIN_STACK_BYTES)
        cache_reuse["compilerCache"]["configuredWrapper"] = child_env.get("RUSTC_WRAPPER")
        executable = shutil.which(command[0], path=child_env.get("PATH"))
        if executable is None:
            raise ValueError(f"build command executable not found or not executable: {command[0]}")
        cargo_options = command[:command.index("--")] if "--" in command else command
        config_snapshot = {}
        manages_cargo = _cargo_invocation_index(command) is not None
        build_context = cargo_build_context(
            repo_root, command, child_env, config_observation=config_snapshot if manages_cargo else None,
        )
        # Check native compilation inputs without interpreting configurable
        # aliases, help invocations, or delegated commands as native builds.
        if subcommand in ("build", "check", "rustc") and not {"--help", "-h"}.intersection(cargo_options):
            manifest = build_context["selectedManifest"]
            if not isinstance(manifest, str) or not (repo_root / manifest).is_file():
                raise ValueError(f"Cargo manifest is missing or not a file: {manifest or Path.cwd()}")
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
        if skipped is None and build_context.get("reuseGaps"):
            skipped = "; ".join(build_context["reuseGaps"])
        if skipped is not None and source_mirror == "always":
            raise mirror_refusal(skipped)
        # Snapshot lanes are shared or rebuilt later: only executables copied
        # while the lane is held stay bound to this source, so snapshots freeze.
        freeze = (
            freeze_bundle_dir is not None
            or skipped is None
            or (external and not (repo_root / ".git").exists())
        )
        if not freeze and subcommand == "build":
            print(
                "Build advisory: this Cargo build leaves mutable lane outputs. For behavioral "
                "verification, reconcile overlapping source edits or use a session workspace, "
                "then use --freeze-bundle NEW_DIR to check for exact reuse and run the frozen copy.",
                file=sys.stderr,
            )
        materialize_internal_file_links = skipped is None
        before_git = checkout_observation(repo_root) if freeze else None
        source = _source_manifest(
            repo_root, materialize_internal_file_links=materialize_internal_file_links,
            retain_contents=skipped is None, track_generation=True,
        ) if freeze else None
        source_summary = source.summary() if source is not None else None
        source_checkout = reconcile_checkout(before_git, checkout_observation(repo_root)) if freeze else None
        if source is not None and source.materialized_links:
            build_context["sourceMaterialization"] = "verified_relative_internal_file_links"
        if expected_source_sha256 is not None and (
            source_summary is None or source_summary["sha256"] != expected_source_sha256
        ):
            raise ValueError("source differs from the pinned build manifest; Cargo was not started")
        if expected_files:
            assert source is not None  # The path guard requires a frozen bundle.
            for relative, digest in expected_files.items():
                if digest is None:
                    continue
                actual = source.entries.get(relative)
                if actual != digest:
                    raise ValueError(
                        f"expected source file {relative!r} to match {digest}, "
                        f"found {actual or 'no captured input'}; Cargo was not started"
                    )
            _require_removed_source_files(repo_root, expected_removed)
            record["expectedSourceFiles"]["initialMatch"] = True
        if source is not None:
            if skipped is None and source.mirror_gaps:
                skipped = "; ".join(source.mirror_gaps)
                source.contents.clear()
                if source_mirror == "always" or source.materialized_links:
                    raise mirror_refusal(skipped)
            _require_captured_manifest(repo_root, build_context, source)
            # Reject bad selectors, drift or oversized captures before queueing
            # for a lane. Capture again from the actual build root after admission.
            if capture_source_files:
                _capture_build_source(repo_root, source.entries, capture_source_files)
            if freeze_bundle_dir is not None:
                assert source_summary is not None
                expected_source_sha256 = source_summary["sha256"]
                pin, binding = _pin_verification_source(freeze_bundle_dir, repo_root, expected_source_sha256)
                record["sourcePin"] = {**binding, "receipt": str(pin)}
                print(f"Verification source pin: {pin}", file=sys.stderr)
                # A named destination is the retry identity. Distinct destinations
                # still own independent builds, even for identical compile inputs.
                check_operation()
                destination_owner = _try_acquire_binary_file_lock(pin.with_suffix(".lock"))
                if destination_owner is None:
                    raise ValueError(f"--freeze-bundle destination is already owned: {freeze_bundle_dir}; "
                                     "recover the original operation through its process owner; Cargo was not started")
                if os.path.lexists(freeze_bundle_dir):
                    raise ValueError(f"--freeze-bundle must name a new directory: {freeze_bundle_dir}")
                superseded = binding.get("supersededSourceSha256")
                if superseded is not None:
                    # An earlier attempt at this destination ended without a
                    # bundle and the checkout has moved since. Build the current source.
                    write_json_atomic(pin, {key: value for key, value in binding.items()
                                            if key != "supersededSourceSha256"})
                    print(f"Verification source pin rebound from {superseded} to the current source "
                          f"{expected_source_sha256}", file=sys.stderr)
            build_context["compileTimeEnvironment"] = {
                key: hashlib.sha256(child_env[key].encode()).hexdigest() if key in child_env else None
                for key in sorted(source.environment_dependencies)
            }
        compilation_only = subcommand == "build"  # A configurable alias must execute Cargo.
        execution, execution_gaps = (_bundle_execution_identity(child_env, command, build_context, source)
                                     if source is not None else (None, []))
        reuse_gaps = ([*source.reuse_gaps, *build_context.get("reuseGaps", []), *execution_gaps]
                      if source is not None else [])
        capture_started = time.perf_counter()
        original_cwd = repo_root / build_context["workingDirectory"]
        toolchain = None
        rustc = None
        if freeze or timing_path is not None:
            if direct_cargo:
                toolchain = _rustup_active_toolchain(child_env, original_cwd, command)
                build_context["rustupToolchain"] = toolchain
            rustc = _rustc_identity(child_env, original_cwd, command)
        if timing_path is not None:
            timing_evidence = {
                "schemaVersion": 1,
                "sourceManifest": source_summary if source_summary is not None else source_tree_manifest(repo_root),
                "buildContext": dict(build_context),
                "profileInputs": _timing_profile_inputs(repo_root, build_context, child_env),
                "rustc": rustc,
                "runnerSources": {
                    name: _file_sha256(implementation_path(REPO_ROOT, name)) for name in (
                        *RUNNER_SOURCE_PATHS,
                        "scripts/build/cargo_resources.py",
                        "scripts/build/lane_seed.py",
                        "scripts/build/rust_tool_env.py",
                        "scripts/build/cargo_lane_patterns.json",
                        "scripts/common/__init__.py",
                        "scripts/common/process_owner.py",
                        "scripts/common/tool_versions.py",
                    )
                },
                "machine": {
                    "platform": platform.platform(),
                    "architecture": platform.machine(),
                    "processor": platform.processor(),
                    "logicalProcessors": os.cpu_count(),
                    "physicalMemoryGiB": _physical_memory_gib(),
                },
                "sourceUnchanged": None,
                "captureMs": (time.perf_counter() - capture_started) * 1000,
            }
            if lane_seed.NATIVE_RECOVERY_SOURCE.is_file():
                timing_evidence["runnerSources"]["scripts/build/lane_seed_recovery.rs"] = _file_sha256(
                    lane_seed.NATIVE_RECOVERY_SOURCE,
                )
            record["timingEvidence"] = timing_evidence
        needs_fresh_receipt = rebuild or observe_units or capture_source_files or record_link_crates
        if source is not None and needs_fresh_receipt:
            cache_reuse["frozenBinary"].update(status="disabled",
                gate="explicit_rebuild" if rebuild else "fresh_build_evidence_requested")
        if source is not None and not needs_fresh_receipt and (reuse_gaps or not compilation_only or not rustc):
            gate = ("unqualified_source_closure" if reuse_gaps else
                    "command_requires_execution" if not compilation_only else "compiler_identity_unavailable")
            cache_reuse["frozenBinary"].update(status="disabled", gate=gate,
                                               reasons=list(dict.fromkeys(reuse_gaps)))
        if source is not None and not needs_fresh_receipt and not reuse_gaps and compilation_only and rustc:
            frozen_evidence = cache_reuse["frozenBinary"]
            frozen_evidence["status"] = "miss"
            identity = {"command": list(command), "sourceManifest": source_summary,
                        "buildContext": build_context, "rustc": rustc, "executionIdentity": execution}
            key = _reuse_key(identity)
            legacy = _reuse_key(identity, exact_command=True)

            def lookup():
                return _lookup_indexed_bundles(key, legacy, reuse_decisions)

            def reuse_completed_bundle(reuse):
                if freeze_bundle_dir is not None:
                    receipt = reuse[1]
                    members = (*receipt["binaries"], *receipt.get("linkArtifacts", ()))
                    payload_bytes = sum((reuse[0] / row["name"]).stat().st_size for row in members)
                    _preflight_build_storage(freeze_bundle_dir.parent, bytes_needed=1 + payload_bytes)
                def verify_handoff_source() -> dict[str, str]:
                    nonlocal reuse_source_checked
                    reuse_source_checked = True
                    capture_started = time.perf_counter()
                    try:
                        unchanged = source_tree_manifest(
                            repo_root, materialize_internal_file_links=materialize_internal_file_links,
                        ) == source_summary
                        if unchanged and skipped is not None:
                            unchanged = _source_generation_matches(repo_root, source)
                        _require_removed_source_files(repo_root, expected_removed)
                    except (OSError, ValueError) as error:
                        if timing_evidence is not None:
                            timing_evidence.update(sourceObservationPhase="reuse_completion",
                                                   sourceObservationError=str(error))
                        raise
                    else:
                        if timing_evidence is not None:
                            timing_evidence.update(sourceUnchanged=unchanged,
                                                   sourceObservationPhase="reuse_completion")
                    finally:
                        if timing_evidence is not None:
                            timing_evidence["captureMs"] += (time.perf_counter() - capture_started) * 1000
                    require_prelaunch_configuration(
                        repo_root, child_env, config_snapshot, phase="during frozen-bundle handoff; reuse refused",
                    )
                    if not unchanged:
                        raise RuntimeError("source changed during frozen-bundle handoff; reuse refused")
                    return {"root": source_root_identity(repo_root.resolve()), "manifestSha256": source_summary["sha256"]}

                bundle_dir, binaries = _reuse_bundle(
                    reuse[0], reuse[1], freeze_bundle_dir, before_publish=verify_handoff_source,
                )
                cache_reuse["frozenBinary"]["status"] = "hit"
                record.update(
                    exitCode=0, status="complete", reusedFrom=str(reuse[0]),
                    bundle={"dir": str(bundle_dir), "binaries": binaries},
                )
                try:
                    print(
                        f"Reused frozen bundle {bundle_dir}: exact source/settings match, "
                        "no build (--rebuild builds anyway)",
                        file=sys.stderr,
                    )
                    _report_bundle_receipt(bundle_dir)
                except OSError as error:
                    record["bundleDiagnosticError"] = str(error)

            late_bundle_lookup = lookup
            bundle_handoff = reuse_completed_bundle
            reuse = lookup()
            if reuse is None:
                producer = _observe_bundle_producer(key, frozen_evidence)
                # Only completed work is shareable. A cancellation can remove
                # an in-flight producer regardless of any other callers.
                reuse = lookup()
            if reuse is None:
                reuse, scanned = _recover_managed_bundle(key, legacy, reuse_decisions)
                frozen_evidence["managedStoreScannedReceipts"] = scanned
            if reuse is not None:
                reuse_completed_bundle(reuse)
                return 0
            if frozen_evidence.get("activeProducer") == "independently_owned":
                print(
                    "Build advisory: another request holds the producer slot for the same "
                    "qualified inputs, but no matching frozen bundle was found. Continuing "
                    "independently; coordinate a published-bundle handoff for future requests.",
                    file=sys.stderr,
                )
        if direct_cargo and subcommand in capture_commands:
            _check_cargo_toolchain(command, executable, child_env)
        # Validate admission inputs without acquiring capacity. Actual job
        # counts still come from the leased budget and are applied at launch.
        budget_command(command, 1, child_env)
        inherited_lease = _inherited_lease(child_env)
        if freeze and freeze_bundle_dir is None and subcommand in capture_commands:
            store = bundle_store_root()
            _require_source_output_separation(repo_root, store)
            _preflight_build_storage(store)
        source_identity = source_root_identity(repo_root)
        rank = None
        if skipped is None:
            _require_source_output_separation(repo_root, mirrors_root)
            _preflight_build_storage(mirrors_root)
            source_identity = f"mirror:{source_root_identity(mirrors_root)}"
            build_context["sourceRoot"] = source_identity
            assert source is not None
            rank = _mirror_slot_distance(mirrors_root, source.entries)
            max_active_lanes = max_active_lanes or max_active_lanes_per_base()
        else:
            record["sourceMirrorSkipped"] = skipped
            if not forbid_cold_overflow:
                max_active_lanes = max_active_lanes or max_active_lanes_per_base(
                    default=IN_PLACE_MAX_ACTIVE_LANES_PER_BASE)
        affinity = requested_lane
        preferred = _auto_lane_base(command) if affinity == "auto" else affinity
        primary = lane_root or cargo_lanes_root(owner_root)
        managed_default = (direct_cargo and subcommand in capture_commands
                           and REPO_ROOT.name.casefold() == "kdr"
                           and primary == default_cargo_lanes_root(owner_root))
        retention_root = (direct_cargo and subcommand in capture_commands
                          and STORAGE_CHECKOUT.name.casefold() == "kdr"
                          and primary == default_cargo_lanes_root(owner_root))
        if retention_root:
            release_expired_managed_lane_caches(owner_root)
        fallback = child_env.get("KDR_CARGO_FALLBACK_LANES_ROOT", "").strip()
        choices = [primary]
        if managed_default and not explicit_lane_root and fallback:
            alternate = Path(fallback).expanduser()
            if not alternate.is_absolute():
                raise ValueError("KDR_CARGO_FALLBACK_LANES_ROOT must be absolute")
            if alternate != primary:
                choices.append(alternate)
        floor = int(os.environ.get("KDR_CARGO_MIN_FREE_BYTES", str(96 << 30))) if managed_default else 0
        if floor < 0:
            raise ValueError("KDR_CARGO_MIN_FREE_BYTES must be nonnegative")
        eligible = []
        for index, choice in enumerate(choices):
            choice = _checked_cargo_lanes_path(choice)
            if source is not None or timing_path is not None:
                _require_source_output_separation(repo_root, choice)
                _require_source_output_separation(repo_root, lane_seed.seeds_root(choice))
            volume = _build_storage_volume(choice)
            free = shutil.disk_usage(volume).free
            if not free and not floor:
                raise ValueError(f"no free space for Cargo targets on the volume holding {volume}")
            if free < floor:
                continue
            warm = (_prefer_warm_auto_family(choice, preferred, source_identity, build_context, rank, command)
                    if affinity == "auto" and skipped is None else None)
            base = warm[-1] if warm else preferred
            try:
                cargo_lane_root_for_build(owner_root, choice, source_lane_name(base, source_identity),
                                          command, build_context)
            except CargoLanesRootValidationError:
                if len(choices) == 1:
                    raise
                continue
            eligible.append((warm is None, warm[:-1] if warm else (), index, choice, base))
        if eligible:
            _, _, _, selected_root, selected = min(eligible)
            if selected_root != primary:
                lane_root = selected_root
            if affinity == "auto" and selected != preferred:
                affinity = selected
        elif managed_default:
            # Retain the original managed-root reclamation only when no
            # configured destination can already satisfy capacity and path limits.
            root = _checked_cargo_lanes_path(primary)
            pressure = enforce_kdr_cargo_headroom(root, floor)
            if pressure is not None:
                record["diskPressure"] = pressure
                if pressure["freeAfter"] < floor:
                    raise ValueError(
                        f"KDR Cargo needs {floor} bytes of volume headroom; only "
                        f"{pressure['freeAfter']} available after reclaiming idle incremental state"
                    )
        record["laneAffinity"] = {"preferred": preferred, "selected": preferred if affinity == "auto" else affinity,
                                  "root": str(lane_root or primary)}
        seed_family = preferred if affinity == "auto" else affinity
        seed_base = source_lane_name(seed_family, source_identity)
        estimate_overflow = warm_wait_seconds is None
        if estimate_overflow:
            warm_wait_seconds = 0.0
        if skipped is not None:
            # An in-place warm wait never selected a sibling, so callers pass
            # long ones out of habit; the contention threshold decides here.
            warm_wait_seconds = IN_PLACE_SIBLING_WAIT_SECONDS
        seed_enabled = skipped is None and not source.seed_gaps and lane_seeding_enabled()
        if skipped is None and source.seed_gaps:
            record["laneSeedingSkipped"] = list(dict.fromkeys(source.seed_gaps))
        if inherited_lease is None:
            record["resources"] = {"schemaVersion": 1, "command": list(command), "status": "pending"}
            resource_lease = BuildLease(child_env, True, record["resources"])

        def admission(path):
            # The reservation holds the lane's active lock but has not yet
            # admitted resources. Recover even when new seeding is disabled
            # or the invoking process already owns a resource grant.
            if lane_seed_pending(path):
                if skipped is not None:
                    raise OSError(f"cannot recover a mirrored Cargo seed without its mirror: {path}")
                state = _mirror_state_path(mirrors_root, path)
                with lane_seed.seed_recovery(child_env, repo_root, path) as gate:
                    gate("recover", path, state)
                record["laneSeedRecovery"] = {"status": "cleared", "targetDir": str(path)}
            if resource_lease is None:
                return True
            cold = not _is_warm_lane_dir(path) or _lane_cache_affinity(_read_lane_build_context(path), build_context) == 2
            # An empty lane that will be seeded from a same-context template
            # compiles like a warm one; reserve accordingly.
            if cold and seed_enabled and not _is_warm_lane_dir(path):
                cold = lane_seed.latest_template(path.parent, seed_base, build_context) is None
            resource_lease.cold = cold
            return resource_lease.acquire(wait=False)
        lane_wait_started = time.perf_counter()
        # Kept in the receipt even when the wait ends without a lane.
        record["laneReservation"] = {}
        # Only qualified checks use disposable-cache retention. Ordinary test
        # and benchmark invocations keep the same warm artifacts as builds.
        output_options = {"--no-run", "--message-format", "--target-dir", "--out-dir", "--artifact-dir",
                          "--config", "--build-plan", "--unit-graph"}
        keeps_cargo_outputs = (
            any(option.partition("=")[0] in output_options for option in cargo_options)
            or any(child_env.get(name) for name in (
                "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_BUILD_ARTIFACT_DIR",
            ))
        )

        def final_lane_consumer(target: Path) -> bool:
            # A disposable check must settle successfully and leave no timing output in the lane.
            return record["status"] == "complete" and (
                timing_path is None or not timing_path.resolve().is_relative_to(target)
            )

        disposable_check = (retention_root and subcommand in {"check", "c"}
                            and (lane_root or primary) == primary and not freeze and not keeps_cargo_outputs)
        with reserve_cargo_lane(
            repo_root=owner_root, requested_lane=affinity, command=command,
            lane_root=lane_root, lock_timeout_seconds=lock_timeout_seconds,
            warm_wait_seconds=warm_wait_seconds, allow_cold_overflow=not forbid_cold_overflow,
            build_context=build_context, max_active_lanes=max_active_lanes,
            source_identity=source_identity, rank=rank, admit=admission,
            estimate_overflow=estimate_overflow,
            seeded_overflow=estimate_overflow and seed_enabled and lane_seed.latest_template(
                lane_root or cargo_lanes_root(owner_root), seed_base, build_context,
            ) is not None,
            progress=record["laneReservation"],
            final_consumer=final_lane_consumer if disposable_check else None,
            retain_disposable_cache=disposable_check,
        ) as (resolved_lane, target_dir):
            record["laneAdmissionMs"] = (time.perf_counter() - lane_wait_started) * 1000
            if manages_cargo:
                require_prelaunch_configuration(
                    repo_root, child_env, config_snapshot, phase="during lane admission; Cargo was not started",
                )
            phases = record["laneReservation"]["phaseMs"]
            retry_wait = record["laneReservation"]["retryWaitMsByOutcome"]
            # A lease's resourceWaitMs spans retries across both owners.
            # Count measured lane phases and the retry delay after lane refusals.
            record["laneWaitMs"] = (
                phases.get("coordination-lock", 0) + phases.get("lane-selection", 0)
                + retry_wait.get("lanes-busy", 0) + retry_wait.get("at-capacity", 0)
                # Arrival-order holds behind earlier waiters are lane waits too.
                + retry_wait.get("queued", 0)
            )
            cold_build = not _is_warm_lane_dir(target_dir) or _lane_cache_affinity(_read_lane_build_context(target_dir), build_context) == 2
            # Only new or cold lanes refresh an existing seed template, so
            # warm rebuilds never pay for a snapshot.
            lane_started_cold = cold_build
            record.update(resolvedLane=resolved_lane, targetDir=str(target_dir))
            reservation = record["laneReservation"]
            if late_bundle_lookup is not None and (
                reservation["passes"] or reservation["coordinationGraceExpiries"]
                or frozen_evidence.get("activeProducer") == "independently_owned"
            ):
                # A completed producer can publish while this request owns no
                # capacity. Recheck the same identity before touching the lane's
                # artifacts or launching Cargo; do not join a live producer.
                reuse = late_bundle_lookup()
                if reuse is None:
                    # Preserve lookup coverage if a completed producer could not
                    # register its receipt in the advisory SQLite index.
                    reuse, scanned = _recover_managed_bundle(key, legacy, reuse_decisions)
                    frozen_evidence["managedStoreScannedReceiptsAfterAdmission"] = scanned
                if reuse is not None:
                    if resource_lease is not None:
                        # No child will use the grant. Release it before the
                        # readback and artifact copy, without a failure receipt.
                        resource_lease.finish()
                        record["resources"].update(status="complete", outcome="reused_without_launch")
                    bundle_handoff(reuse)
                    frozen_evidence["hitAfterLaneAdmission"] = True
                    return 0
            record["nativeOutputPathPreflight"] = (
                {
                    "representativeOutput": str(cargo_lane_native_output_path(target_dir, command, build_context)),
                    "maxUtf16Units": 259,
                }
                if cargo_needs_native_output_preflight(command) else {"status": "not_applicable"}
            )
            record["sourceRoot"] = source_root_identity(repo_root)
            # A queued build may have lost its destination while it waited.
            if freeze_bundle_dir is not None:
                if os.path.lexists(freeze_bundle_dir):
                    raise ValueError(f"--freeze-bundle must name a new directory: {freeze_bundle_dir}")
                _preflight_build_storage(freeze_bundle_dir.parent)
            print(f"Cargo lane {resolved_lane}: {target_dir}", file=sys.stderr)
            build_root, child_cwd, state_path = repo_root, None, None
            if skipped is None:
                state_path = _mirror_state_path(mirrors_root, target_dir)
                build_root = state_path.with_suffix("")
                if seed_enabled and not _is_warm_lane_dir(target_dir):
                    try:
                        with lane_seed.template_lease(target_dir.parent, seed_base, build_context) as template:
                            if template is not None:
                                with lane_seed.seed_recovery(child_env, repo_root, target_dir) as gate:
                                    try:
                                        record["laneSeed"] = lane_seed.seed_lane(
                                            template=template, lane=target_dir, mirror=build_root,
                                            mirror_state_path=state_path, gate=gate,
                                        )
                                    except BaseException as seed_error:
                                        if lane_seed_pending(target_dir):
                                            try:
                                                gate("recover", target_dir, state_path)
                                            except OSError as cleanup_error:
                                                seed_error.add_note(f"Could not clear partial lane seed: {cleanup_error}")
                                                raise seed_error from cleanup_error
                                        raise
                                print(
                                    f"Seeded lane {resolved_lane} from {template}: linked "
                                    f"{record['laneSeed']['linked']} / copied {record['laneSeed']['copied']} files, "
                                    f"{len(record['laneSeed']['invalidatedUnits'])} units invalidated "
                                    f"({record['laneSeed']['seedMs']} ms)",
                                    file=sys.stderr,
                                )
                    except BaseException as seed_error:
                        record["laneSeed"] = {"error": repr(seed_error)}
                        if (lane_seed_pending(target_dir)
                                or isinstance(seed_error, OperationDeadlineExceeded)
                                or not isinstance(seed_error, (OSError, ValueError))):
                            raise
                    cold_build = not _is_warm_lane_dir(target_dir) or _lane_cache_affinity(
                        _read_lane_build_context(target_dir), build_context) == 2
                if resource_lease is not None and cold_build and not resource_lease.cold:
                    # The optimistic template disappeared or could not be used.
                    # Release the warm slot before re-entering coordinated cold admission.
                    resource_lease.release()
                    resource_lease.cold = True
                    record["resources"]["reclassifiedColdAfterSeeding"] = True
                    resource_lease.acquire()
                try:
                    state = json.loads(state_path.read_text(encoding="utf-8"))
                except (OSError, ValueError):
                    state = {}
                not_before_ns = state.get("lastBuildEndedNs", 0) if isinstance(state, dict) else 0
                try:
                    mirror = sync_source_mirror(
                        repo_root, build_root,
                        not_before_ns=not_before_ns if isinstance(not_before_ns, int) else 0,
                        materialize_internal_file_links=materialize_internal_file_links,
                        source_manifest=source, seal_capture=True,
                    )
                except AdmittedSourceUnavailable as error:
                    if requires_source_provenance or len(source_rebuilds) >= FROZEN_SOURCE_REBUILDS:
                        raise
                    # Retry only after this attempt unwinds all owners. The
                    # next run captures a fresh plan and reallocates admission.
                    if pin is not None:
                        pin.unlink(missing_ok=True)
                    raise CompiledInputsChanged(
                        [error.relative], "admitted bytes no longer available before Cargo", None) from error
                source.contents.clear()
                mirror_entries = mirror.pop("entries")
                record["sourceMirror"] = mirror
                # Reuse and freeze eligibility were computed from the original
                # input inventory. Do not compile a different mirror under it.
                if mirror["sha256"] != source_summary["sha256"]:
                    raise ValueError("source changed during mirror synchronization; Cargo was not started")
                child_cwd = build_root / os.path.relpath(Path.cwd().resolve(), repo_root.resolve())
                print(
                    f"Source mirror {build_root}: rewrote {mirror['written']} of "
                    f"{mirror['files']} files, removed {mirror['removed']} "
                    f"({mirror['syncMs']} ms)",
                    file=sys.stderr,
                )
            elif source_mirror != "never" and external:
                print(f"Source mirror skipped: {skipped}", file=sys.stderr)
            # An in-place checkout that moved while this build waited is observed
            # immediately before Cargo, by file generation, and settled after it.
            _require_removed_source_files(build_root, expected_removed)
            captured_source = {}
            if capture_source_files:
                assert source is not None  # Explicit source capture requires a freeze.
                captured_source = _capture_build_source(build_root, source.entries, capture_source_files)
            # An exported target directory fragments compiler-cache keys.
            child_env.pop("CARGO_TARGET_DIR", None)
            # Do not leak the reserved intermediate directory into nested Cargo.
            child_env.pop("CARGO_BUILD_BUILD_DIR", None)
            record["buildDir"] = str(target_dir)
            child_env.pop("CODEX_CARGO_LANE_TARGET_DIR", None)
            child_env.pop("CODEX_CARGO_LANE_OWNER_PID", None)
            child_env["CODEX_CARGO_LANE_OWNER_PID"] = str(os.getpid())
            child_env["CODEX_CARGO_LANE_TARGET_DIR"] = str(target_dir)
            child_command = _cargo_command_with_target_dir(command, target_dir, cwd=child_cwd)
            if not Path(child_command[0]).parent.name or Path(child_command[0]).is_absolute():
                child_command[0] = executable
            launch_env = child_env
            if child_cwd is not None:
                launch_env = _relocated_cargo_env(child_env, original_cwd, toolchain)
                actual_rustc = _rustc_identity(launch_env, child_cwd, command)
                if actual_rustc != rustc:
                    raise ValueError("Cargo compiler identity changed after relocation; Cargo was not started")
                if toolchain is None and _rustup_active_toolchain(launch_env, child_cwd, command) is not None:
                    raise ValueError("rustup selected a toolchain only after relocation; Cargo was not started")
            launch_config_snapshot = config_snapshot
            if child_cwd is not None:
                launch_config_snapshot = {}
                cargo_build_context(build_root, command, launch_env, cwd=child_cwd,
                                    config_observation=launch_config_snapshot)
                mirror_root = build_root.resolve()
                source_root = repo_root.resolve()
                expected = {path: observation[0] for path, observation in config_snapshot.items()}
                observed = {(source_root / path.relative_to(mirror_root) if path.is_relative_to(mirror_root) else path):
                            observation[0] for path, observation in launch_config_snapshot.items()}
                if expected != observed:
                    # A stable relocation mismatch is not a retry trigger.
                    # Re-admit only if the original configuration also moved.
                    require_prelaunch_configuration(
                        repo_root, child_env, config_snapshot, phase="during relocation; Cargo was not started",
                    )
                    raise RuntimeError("effective Cargo configuration differs after relocation; Cargo was not started")
            messages_path = None
            structured_diagnostics = timing_path is not None
            caller_format = any(token == "--message-format" or token.startswith("--message-format=")
                                for token in cargo_options)
            if (freeze or observe_units or (structured_diagnostics and not caller_format)) and subcommand in capture_commands:
                child_command = _cargo_command_with_message_format(child_command, structured_diagnostics=structured_diagnostics)
                messages_path = target_dir / f".cargo-messages-{uuid.uuid4().hex}.jsonl"
            cargo_attempt_error = None
            try:
                with (
                    messages_path.open("x", encoding="utf-8")
                    if messages_path is not None
                    else open(os.devnull, "w", encoding="utf-8")
                ) as messages, ExitStack() as output_stack:
                    if messages_path is not None and structured_diagnostics:
                        output_stack.enter_context(_follow_cargo_messages(messages_path))
                    cache_reuse["cargoFreshness"].update(
                        status="not_observed", cause="Cargo freshness reasons were not captured",
                    )
                    cache_reuse["compilerCache"].update(
                        status="not_observed",
                        cause="no invocation-scoped compiler-cache receipt; shared cache counters cannot attribute this build",
                    )
                    if source is not None and skipped is not None and not _source_generation_matches(repo_root, source):
                        if timing_evidence is not None:
                            timing_evidence.update(sourceUnchanged=False, sourceObservationPhase="pre_cargo")
                        if messages_path is None:
                            raise RuntimeError("source changed before Cargo; no bundle was frozen")
                        # Which paths Cargo compiles is unknown until it reports them. The
                        # post-build check compares against this same capture and then keeps
                        # the proof, builds again, or refuses.
                        record["sourceChangedBeforeCargo"] = True
                    if manages_cargo:
                        require_prelaunch_configuration(
                            build_root, launch_env, launch_config_snapshot, cwd=child_cwd,
                            phase="before launch; Cargo was not started",
                        )
                    cargo_started = time.perf_counter()
                    record.setdefault("resources", {})
                    try:
                        code = run_build(
                            child_command, env=launch_env, cwd=child_cwd,
                            check=False,
                            stdout=messages if messages_path is not None else sys.stdout,
                            stderr=sys.stderr,
                            cold=cold_build, resource_record=record["resources"],
                            lane_wait_ms=record["laneWaitMs"], lease=resource_lease,
                            observe_output=(_sample_build_phases(resource_lease, record["resources"])
                                            if observe_units and resource_lease is not None else None),
                            after_output=lambda child: record.update(cargoExitCode=child.returncode),
                        ).returncode
                        record["exitCode"] = code
                    finally:
                        record["cargoMs"] = (time.perf_counter() - cargo_started) * 1000
                if code == 0 and manages_cargo:
                    # Do not publish lane settings, a seed, or a reusable
                    # receipt if Cargo could have read a different generation.
                    _require_same_cargo_configuration(
                        build_root, command, launch_env, launch_config_snapshot, cwd=child_cwd,
                        phase="during compilation; build provenance refused",
                    )
                link_artifacts: list[dict[str, object]] = []
                compiler_errors = [] if code != 0 else None
                executables = (
                    _cargo_executables(messages_path, cache_reuse["cargoFreshness"],
                        link_crates=record_link_crates if code == 0 else (), link_artifacts=link_artifacts,
                        require_completed_build=code == 0 and (freeze_bundle_dir is not None or observe_units),
                        detailed_units=observe_units, errors=compiler_errors,
                        render_diagnostics=False)
                    if messages_path is not None else []
                )
                if code != 0:
                    packages = build_context.get("packages") or []
                    record["failureAttribution"] = {
                        "kind": "compiler_diagnostic" if compiler_errors else "cargo_failed_without_compiler_diagnostic",
                        "requestedPackages": packages, "diagnostics": (compiler_errors or [])[:32],
                        "omitted": max(0, len(compiler_errors or []) - 32),
                        "causeScope": "diagnostic package and primary spans, not proof that an edit caused the failure",
                    }
                if code == 0 and set(record_link_crates) != {row["crate"] for row in link_artifacts}:
                    raise ValueError("requested link crates missing from actual Cargo artifacts")
                if code == 0:
                    if _lane_compile_kind(command) is not None:
                        _observe_lane_duration(
                            target_dir, command, ("cold" if cold_build else "seeded" if lane_started_cold else "warm"),
                            (time.perf_counter() - lane_wait_started) - record["laneAdmissionMs"] / 1000,
                            reuse_samples=not lane_started_cold or _read_lane_build_context(target_dir) == build_context,
                        )
                    try:
                        write_json_atomic(target_dir / '.lane-build-context.json', build_context)
                    except OSError as error:
                        print(f"warning: could not record lane build context: {error}", file=sys.stderr)
                if code == 0 and freeze and messages_path is not None:
                    assert source is not None
                    capture_started = time.perf_counter()
                    manifest = source_tree_manifest(build_root)
                    source_advisory = None
                    source_drift = None
                    _require_removed_source_files(build_root, expected_removed)
                    if skipped is None:
                        unchanged = manifest == source_summary
                        if timing_evidence is not None:
                            timing_evidence["buildSourceUnchanged"] = unchanged
                        if not unchanged:
                            raise RuntimeError("source mirror changed during the build; no bundle was frozen")
                    else:
                        unchanged = manifest == source_summary and _source_generation_matches(repo_root, source)
                        compiled_inputs: list[str] = []
                        basis = "the post-build source observation did not settle"
                        if not unchanged:
                            # Ask Cargo's own records whether anything this build compiled
                            # moved. If nothing did, the binary is still exactly the
                            # pre-build capture's, so the receipt keeps that capture.
                            changed = _source_generation_drift(repo_root, source)
                            compiled_inputs, basis = _compiled_input_drift(
                                repo_root, changed, messages_path, executables)
                            if source.reuse_gaps:
                                # The static scan could not authenticate every input, which
                                # blocks reuse. Cargo's records still say what this build read.
                                basis += "; the static source closure has unauthenticated inputs"
                            if changed and not compiled_inputs:
                                source_drift = {
                                    "ignoredPaths": changed[:SOURCE_DRIFT_PATH_LIMIT],
                                    "ignoredPathCount": len(changed),
                                    "postBuildSourceManifest": manifest,
                                    "basis": basis,
                                }
                                manifest = source_summary
                        if timing_evidence is not None:
                            timing_evidence["sourceUnchanged"] = unchanged
                            if not unchanged:
                                timing_evidence["compiledInputsUnchanged"] = source_drift is not None
                            timing_evidence["sourceObservationPhase"] = "post_cargo"
                            timing_evidence["captureMs"] += (time.perf_counter() - capture_started) * 1000
                        if source_drift is not None:
                            record["sourceDrift"] = source_drift
                            print(
                                f"Build advisory: {source_drift['ignoredPathCount']} source path(s) changed during "
                                f"the build ({_path_preview(source_drift['ignoredPaths'])}); none is a compiled "
                                "input of this build, so the bundle keeps the pre-build source proof.",
                                file=sys.stderr,
                            )
                        elif not unchanged:
                            if not caller_pinned_source and len(source_rebuilds) < FROZEN_SOURCE_REBUILDS:
                                # The destination was bound to the capture that no longer
                                # exists. This call still owns it, so the rebuild binds anew.
                                if pin is not None:
                                    pin.unlink(missing_ok=True)
                                raise CompiledInputsChanged(
                                    compiled_inputs or ["<unidentified source path>"], basis, record.get("cargoMs"))
                            detail = (f" Changed compiled inputs: {_path_preview(compiled_inputs)} ({basis})."
                                      if compiled_inputs else "")
                            if requires_source_provenance:
                                raise RuntimeError(
                                    "source changed during the build; the requested source proof is unavailable."
                                    + detail
                                    + " Coordinate source writes, or use an eligible --source-mirror always build."
                                )
                            message = ("source changed during the build; freezing the compiled files without "
                                       "source provenance. They cannot be used for source verification or exact reuse."
                                       + detail)
                            source_advisory = {"code": "checkout_changed_during_compilation", "message": message}
                            record["advisories"] = [source_advisory]
                            print(f"Build advisory: {message}", file=sys.stderr)
                    bundle_runtime = None
                    placement_env = sorted(
                        name for name in source.environment_dependencies
                        if name == "CARGO_TARGET_TMPDIR" or name.startswith("CARGO_BIN_EXE_")
                    )
                    if placement_env and any(
                        {"test", "bench"}.intersection((item.get("target") or {}).get("kind") or ())
                        for item in cache_reuse["cargoFreshness"].get("artifacts", ())
                    ):
                        bundle_runtime = {
                            "selfContained": False,
                            "reason": "integration tests or benchmarks can refer to the original Cargo lane",
                            "compileTimeVariables": placement_env,
                        }
                    bundle_dir = freeze_bundle_dir
                    if bundle_dir is None and executables:
                        store = bundle_store_root()
                        prefix = "unverified" if source_advisory is not None else manifest["sha256"][:16]
                        bundle_dir = store / f"{prefix}-{uuid.uuid4().hex[:8]}"
                    if bundle_dir is not None:
                        capture_started = time.perf_counter()
                        receipt = None
                        with freeze_bundle_publication(
                            bundle_dir, [*executables, *(Path(row["cargoPath"]) for row in link_artifacts)],
                            compress_owned=(freeze_bundle_dir is None and bundle_dir.parent == BUILD_ROOT / "bundles"),
                        ) as frozen:
                            binaries = frozen[:len(executables)]
                            links = [{**row, **identity} for row, identity in
                                     zip(link_artifacts, frozen[len(executables):])]
                            record["linkArtifactCaptureMs"] = (time.perf_counter() - capture_started) * 1000
                            bundle_record = {"dir": str(bundle_dir), "binaries": binaries}
                            if bundle_runtime is not None:
                                bundle_record["runtimePlacement"] = bundle_runtime
                            if source_advisory is not None:
                                artifact_receipt = _write_artifact_receipt(bundle_dir, command, binaries, source_advisory)
                                bundle_record.update(sourceProvenance="unverified", receipt=str(artifact_receipt))
                            else:
                                receipt = {
                                    "version": BUNDLE_RECEIPT_VERSION,
                                    "createdUtc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                                    "command": list(command),
                                    "exitCode": code,
                                    "sourceRoot": str(repo_root),
                                    "buildRoot": str(build_root),
                                    "sourceManifest": manifest,
                                    **({"sourceDrift": source_drift} if source_drift is not None else {}),
                                    "sourceFiles": mirror_entries if skipped is None else source.entries,
                                    "sourceFileModes": source.modes,
                                    "sourceInventoryScope": source_inventory_scope(),
                                    "sourceCheckout": source_checkout,
                                    **({"capturedSourceBase64": captured_source} if captured_source else {}),
                                    "buildContext": build_context,
                                    "rustc": rustc,
                                    "executionIdentity": execution,
                                    "sourceClosure": {"reusable": not reuse_gaps, "gaps": list(dict.fromkeys(reuse_gaps))},
                                    **({"runtimePlacement": bundle_runtime} if bundle_runtime is not None else {}),
                                    "resolvedLane": resolved_lane,
                                    "targetDir": str(target_dir),
                                    "binaries": binaries,
                                    **({"linkArtifacts": links}
                                       if record_link_crates else {}),
                                }
                                _write_receipt(bundle_dir, receipt)
                        record["bundle"] = bundle_record
                        try:
                            if receipt is not None:
                                _index_published_bundle(bundle_dir, receipt)
                                print(
                                    f"Frozen bundle {bundle_dir}: {len(binaries)} executables"
                                    + ("; not self-contained for test/benchmark execution" if bundle_runtime is not None
                                       else f"; use it, not the shared {target_dir}" if skipped is None else ""),
                                    file=sys.stderr,
                                )
                                _report_bundle_receipt(bundle_dir)
                            else:
                                print(f"Frozen artifacts {bundle_dir}: {len(binaries)} executables (unverified source)",
                                      file=sys.stderr)
                                print(f"Artifact receipt: {artifact_receipt}", file=sys.stderr)
                        except OperationDeadlineExceeded:
                            raise
                        except OSError as error:
                            record["bundleDiagnosticError"] = str(error)
            except CleanupFailed as error:
                cargo_attempt_error = error
                with _retain_cleanup_failure("Cargo lane quarantine marker could not be written"):
                    (target_dir / ".lane-cleanup-unconfirmed").write_text(
                        "Process cleanup was not confirmed; inspect descendants before removing this quarantine.\n"
                    )
                raise
            except BaseException as error:
                cargo_attempt_error = error
                raise
            finally:
                cleanup_error = None
                if messages_path is not None:
                    if cargo_attempt_error is not None and not isinstance(
                        cargo_attempt_error, _PrelaunchCargoConfigurationRetry,
                    ):
                        record["retainedCargoMessages"] = str(messages_path)
                        cargo_attempt_error.add_note(f"Cargo message log retained: {messages_path}")
                    elif record["cargoExitCode"] not in (None, 0):
                        record["retainedCargoMessages"] = str(messages_path)
                        try:
                            print(f"Cargo message log retained: {messages_path}", file=sys.stderr)
                        except (OSError, ValueError):
                            pass  # The owned log outlives a closed diagnostic stream.
                    else:
                        try:
                            messages_path.unlink(missing_ok=True)
                        except OSError as error:
                            record["retainedCargoMessages"] = str(messages_path)
                            if cargo_attempt_error is not None:
                                cargo_attempt_error.add_note(f"Could not remove unused Cargo message log: {error!r}")
                            print(f"warning: Cargo message log retained: {messages_path}: {error}", file=sys.stderr)
                        except BaseException as error:
                            cleanup_error = error
                if state_path is not None:
                    # Later rewrites must postdate this build's compilations.
                    # Entries let the next snapshot pick its nearest slot.
                    try:
                        write_json_atomic(state_path, {
                            "targetDir": str(target_dir),
                            "lastBuildEndedNs": time.time_ns(),
                            "manifestSha256": mirror["sha256"],
                            "sourceRoot": str(repo_root),
                            "entries": mirror_entries,
                        })
                    except BaseException as error:
                        prior = cargo_attempt_error if cargo_attempt_error is not None else cleanup_error
                        if prior is None:
                            cleanup_error = error
                        else:
                            prior.add_note(f"Cargo lane state could not be saved: {error!r}")
                if cleanup_error is not None:
                    raise cleanup_error
            if code == 0 and seed_enabled and state_path is not None:
                # Still reserved: no Cargo process can change the lane mid-snapshot.
                try:
                    refresh_after = lane_seed_refresh_seconds() if lane_started_cold else None
                    snapshot = lane_seed.snapshot_template(
                        lane=target_dir, mirror=build_root,
                        mirror_state=json.loads(state_path.read_text(encoding="utf-8")),
                        build_context=build_context, lane_root=target_dir.parent, base_lane=seed_base,
                        refresh_after_seconds=refresh_after,
                    )
                    if snapshot is not None:
                        record["laneSeedTemplate"] = snapshot
                except OperationDeadlineExceeded:
                    raise
                except (OSError, ValueError, KeyError) as template_error:
                    record["laneSeedTemplate"] = {"error": repr(template_error)}
                    print(f"warning: lane seed template not refreshed: {template_error}", file=sys.stderr)
                    check_operation()
            record["status"] = "complete" if code == 0 else "failed"
            return code
    except KeyboardInterrupt as error:
        operation_error = error
        record.update(exitCode=130, status="cancelled", error="build interrupted")
        raise
    except BaseException as error:
        operation_error = error
        # Match main's runner-failure status, retaining the child result separately.
        # Cargo success alone does not prove freezing/provenance/cleanup succeeded.
        record.update(exitCode=2, status="failed", error=str(error))
        raise
    finally:
        primary = operation_error
        settlement_error = None
        primary_settlement_failed = False

        def retain_settlement_error(phase: str, error: BaseException) -> None:
            nonlocal settlement_error, primary_settlement_failed
            if primary is not None:
                primary_settlement_failed = True
                primary.add_note(f"{phase}: {error!r}")
            elif settlement_error is not None:
                settlement_error.add_note(f"{phase}: {error!r}")
            else:
                settlement_error = error
                interrupted = isinstance(error, KeyboardInterrupt)
                record.update(exitCode=130 if interrupted else 2, status="cancelled" if interrupted else "failed",
                              error=f"{phase}: {error}")

        # A failure settling one owner must not strand other owners or leave a
        # reserved timing file in the running state. Preserve CleanupFailed
        # (and any ordinary primary error) rather than replacing it.
        try:
            with ExitStack() as owners:
                if destination_owner is not None:
                    owners.callback(destination_owner.close)
                if producer is not None:
                    owners.callback(producer.close)
        except BaseException as error:
            retain_settlement_error("Cargo bundle destination/producer close", error)
        try:
            if resource_lease is not None and not resource_lease.finished:
                record["resources"].update(status="failed", error="build setup interrupted before compilation")
                resource_lease.finish(quarantined=isinstance(primary, CleanupFailed))
        except BaseException as error:
            retain_settlement_error("Cargo resource finalization failed", error)
        try:
            print("Build reuse: " + json.dumps({
                key: _cache_evidence_summary(value) for key, value in cache_reuse.items()
            }), file=sys.stderr)
        except OSError as error:
            # A closed diagnostic stream is not a build failure.
            if primary is not None:
                primary.add_note(f"Build reuse diagnostic: {error!r}")
            record["reuseDiagnosticError"] = str(error)
        except BaseException as error:
            retain_settlement_error("Build reuse diagnostic", error)
        try:
            if timing_path is not None:
                if (timing_evidence is not None and timing_evidence["sourceUnchanged"] is None
                        and not reuse_source_checked):
                    capture_started = time.perf_counter()
                    try:
                        timing_evidence["sourceUnchanged"] = (
                            source_tree_manifest(repo_root, materialize_internal_file_links=materialize_internal_file_links)
                            == timing_evidence["sourceManifest"]
                        )
                        timing_evidence["sourceObservationPhase"] = "completion"
                    except (OSError, RuntimeError, ValueError) as error:
                        timing_evidence["sourceObservationError"] = str(error)
                    timing_evidence["captureMs"] += (time.perf_counter() - capture_started) * 1000
                if timing_evidence is not None:
                    profile_inputs = timing_evidence["profileInputs"]
                    timing_evidence["profileInputsUnchanged"] = (
                        profile_inputs is not None and profile_inputs ==
                        _timing_profile_inputs(repo_root, build_context, child_env)
                    )
                record["totalMs"] = (time.perf_counter() - started) * 1000
                reservation = record.get("laneReservation", {})
                phases = reservation.get("phaseMs", {})
                refused = reservation.get("retryWaitMsByOutcome", {})
                record["wallAttribution"] = {
                    "resourceAdmissionMs": phases.get("resource-admission", 0) + refused.get("admission-refused", 0),
                    "laneWaitMs": record.get("laneWaitMs"),
                    "duplicateWaitMs": cache_reuse["frozenBinary"].get("duplicateWaitMs"),
                    "cargoExecutionMs": record.get("cargoMs"),
                    "failedBuildMs": record.get("cargoMs") if record.get("cargoExitCode") not in (None, 0) else None,
                    "canceledCargoMs": record.get("cargoMs") if record.get("status") == "cancelled" else None,
                    "compileAndLink": (record.get("resources") or {}).get("compileAndLink",
                                      {"status": "unobserved", "reason": "requires --observe-units and Windows ownership"}),
                    "scope": "failed builds overlap Cargo execution; resource admission excludes lane selection and duplicate waits",
                }
                write_json_atomic(timing_path, record)
        except Exception as error:
            phase = "Cargo lane timing could not be saved"
            cargo_exit = record["cargoExitCode"]
            if (primary is not None or settlement_error is not None
                    or (record["status"] == "failed" and cargo_exit not in (None, 0))):
                # Keep an existing exception or ordinary nonzero Cargo return,
                # but still expose the mandatory-delivery failure to the caller.
                if primary is not None or settlement_error is not None:
                    retain_settlement_error(phase, error)
                try:
                    print(f"warning: {phase} (Cargo exit {cargo_exit}): {error}", file=sys.stderr)
                except (OSError, ValueError):
                    pass  # The diagnostic pipe is not required for cleanup.
            else:
                failure = RuntimeError(f"{phase} (Cargo exit {cargo_exit}): {error}")
                failure.__cause__ = error
                retain_settlement_error(phase, failure)
        except BaseException as error:
            retain_settlement_error("Cargo lane timing could not be saved", error)
        if settlement_error is not None:
            raise settlement_error
        if isinstance(primary, CompiledInputsChanged) and (
            primary_settlement_failed
            or (isinstance(primary, _PrelaunchCargoConfigurationRetry) and getattr(primary, "__notes__", ()))
        ):
            # A retry must not conceal failed settlement. A retained-message-log
            # note alone is expected on a post-Cargo source-drift retry.
            raise RuntimeError(f"{primary.basis}; previous attempt could not settle cleanly") from primary
