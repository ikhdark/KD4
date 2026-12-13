"""Cargo builds for source-built Codex package artifacts."""

import hashlib
from contextlib import contextmanager
from contextvars import ContextVar
from functools import wraps
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import dataclass
from pathlib import Path

from scripts.build import rust_tool_env as shared_rust_tool_env
from scripts.build.cargo_resources import cargo_home_path, run_build
from scripts.common.atomic_json import write_json_atomic
from scripts.common.file_digest import sha256_file
from scripts.common.generated_output_lock import repository_lock

from scripts.build.rust_tool_env import batch_creation_flags
from scripts.common.process_owner import CleanupFailed, run_owned
from scripts.codex_package.layout import pe_machine
from scripts.codex_package.targets import REPO_ROOT
from scripts.codex_package.targets import PackageVariant
from scripts.codex_package.targets import TargetSpec


CODEX_RS_ROOT = REPO_ROOT / "codex-rs"
DEFAULT_RUST_MIN_STACK = "8388608"
PACKAGE_TARGET_DIR_ENV = "CODEX_PACKAGE_TARGET_DIR"
RIPGREP_PROFILE = "release-lto"
SOURCE_BUILD_STAMP = "codex-package-source-builds.json"
DISCOVERY_TIMEOUT_SECONDS = 15
SOURCE_GIT_STDERR_BYTES = 4096
WINDOWS_LLVM_LLD_LINK_DEFAULT = shared_rust_tool_env.WINDOWS_LLVM_LLD_LINK_DEFAULT


@dataclass(frozen=True)
class SourceBuildOutputs:
    entrypoint_bin: Path
    code_mode_host_bin: Path


@dataclass(frozen=True)
class _PackageTargetSelection:
    path: Path
    tools: dict
    external_inputs: dict


_build_leases = ContextVar("package_build_leases", default=frozenset())
_leased_targets = ContextVar("package_lease_targets", default=None)


@contextmanager
def package_build_lease(spec, profile, *, inputs=None):
    if inputs is not None and all(
        path is not None
        and not (path.is_file() and path.stat().st_nlink > 1)
        and not path.resolve().is_relative_to(
            package_target_base(spec, profile)
        )
        for path in inputs
    ):
        yield None
        return
    base = package_target_base(spec, profile)
    selection = _package_target_selection(spec, profile, base)
    target = selection.path
    held = _build_leases.get()
    if target in held:
        yield target
        return
    with repository_lock(
        target.with_name(target.name + ".build.lock"),
        "package builder",
        "package build target",
    ):
        marker = package_target_custody_marker(target)
        try:
            marker.lstat()
        except FileNotFoundError:
            pass
        else:
            raise CleanupFailed(
                f"Package target {target} has unconfirmed process custody; "
                f"confirm settlement before clearing {marker}"
            )
        token = _build_leases.set(held | {target})
        targets_token = _leased_targets.set(
            {
                **(_leased_targets.get() or {}),
                (spec.target, profile, str(base)): selection,
            }
        )
        try:
            yield target
        finally:
            _leased_targets.reset(targets_token)
            _build_leases.reset(token)


def _leased_build(function):
    @wraps(function)
    def wrapped(spec, variant, **kwargs):
        with package_build_lease(
            spec,
            kwargs["profile"],
            inputs=tuple(
                kwargs.get(name) for name in SourceBuildOutputs.__dataclass_fields__
            ),
        ):
            return function(spec, variant, **kwargs)

    return wrapped


@_leased_build
def build_source_binaries(
    spec: TargetSpec,
    variant: PackageVariant,
    *,
    cargo: str,
    profile: str,
    entrypoint_bin: Path | None,
    code_mode_host_bin: Path | None,
    reuse_existing: bool = False,
    force_rebuild: bool = False,
    release_version: str | None = None,
) -> SourceBuildOutputs:
    validate_prebuilt_executable_targets(
        spec,
        entrypoint_bin=entrypoint_bin,
        code_mode_host_bin=code_mode_host_bin,
    )
    validate_explicit_output_paths(
        entrypoint_bin=entrypoint_bin,
        code_mode_host_bin=code_mode_host_bin,
    )

    requested_binaries = source_binaries_for_target(
        variant,
        build_entrypoint=entrypoint_bin is None,
        build_code_mode_host=code_mode_host_bin is None,
    )
    target_dir = (
        cargo_package_target_dir(spec, profile)
        if requested_binaries
        else package_target_base(spec, profile)
    )
    output_dir = cargo_profile_output_dir(spec, profile, target_dir=target_dir)
    outputs = SourceBuildOutputs(
        entrypoint_bin=resolve_output_path(
            entrypoint_bin,
            output_dir / variant.entrypoint_name(spec),
        ),
        code_mode_host_bin=resolve_output_path(
            code_mode_host_bin,
            output_dir / spec.code_mode_host_name,
        ),
    )
    validate_distinct_output_paths(outputs)

    build_env = (
        cargo_build_env(
            spec, profile, target_dir=target_dir, release_version=release_version
        )
        if requested_binaries
        else None
    )
    if build_env is not None:
        reject_rustflags_overrides(build_env)
    # Evidence belongs to this invocation only. Reuse discovers it lazily;
    # a build fills any missing observations before invoking Cargo.
    observation: dict[str, dict] = {}
    reused_outputs: dict[str, dict] = {}
    binaries = binaries_missing_for_reuse(
        requested_binaries,
        build_env=build_env,
        outputs=outputs,
        variant=variant,
        target_dir=target_dir,
        spec=spec,
        profile=profile,
        reuse_existing=reuse_existing,
        force_rebuild=force_rebuild,
        cargo=cargo,
        release_version=release_version,
        observation=observation,
        reused_outputs=reused_outputs,
    )
    if requested_binaries and not binaries:
        print(
            "package cargo reuse: "
            f"bins={','.join(requested_binaries)} target_dir={target_dir}"
        )

    if binaries:
        previous_stamp = observation.get("stamp") or read_source_build_stamp(target_dir)
        if "source" not in observation:
            observation["source"] = source_tree_fingerprint()
        if "recipe" not in observation:
            observation["recipe"] = build_recipe_fingerprint(
                spec=spec,
                profile=profile,
                cargo=cargo,
                release_version=release_version,
                build_env=build_env,
            )
        recipe = observation["recipe"]
        base = package_target_base(spec, profile)
        expected_target = _target_for_tools(
            base, recipe["tools"], recipe["external_inputs"], spec=spec, profile=profile
        )
        if target_dir != expected_target.resolve():
            selection = _held_package_target_selection(spec, profile, base)
            changes = (
                package_recipe_changes(
                    {"tools": selection.tools, "external_inputs": selection.external_inputs},
                    {key: recipe[key] for key in ("tools", "external_inputs")},
                )
                if selection is not None
                else []
            )
            detail = ", ".join(changes) or "target identity"
            raise RuntimeError(
                "package build inputs changed while acquiring the build lease; "
                f"retry packaging: {detail}"
            )
        inputs_match = (
            previous_stamp is not None
            and source_build_stamp_metadata_matches(
                previous_stamp,
                spec=spec,
                profile=profile,
                variant=variant,
                recipe=observation["recipe"],
            )
            and source_build_stamp_source_matches(
                previous_stamp, source=observation["source"]
            )
        )
        native_target_proven = (
            inputs_match
            and previous_stamp.get("native_target_proven") is True
            and native_outputs_match(previous_stamp, requested_binaries, outputs, variant)
        )
        if not native_target_proven:
            # A Cargo success does not repair timestamp freshness when content
            # changed, the old receipt was lost, or a proven output changed.
            # Do not carry an output selected for reuse across invalidation.
            binaries = requested_binaries
            reused_outputs.clear()
        explicit_in_target = any(
            path is not None and path.resolve().is_relative_to(target_dir)
            for path in (entrypoint_bin, code_mode_host_bin)
        )
        recipe_qualified = recipe_inputs_qualified(recipe)
        if native_target_proven:
            reason = "previous native target verified"
        elif previous_stamp is None:
            reason = "no previous stamp"
        else:
            changes = package_source_changes(
                previous_stamp.get("source"), observation["source"]
            )
            changes += package_recipe_changes(previous_stamp.get("build_recipe"), recipe)
            reason = (
                f"changed: {', '.join(changes)}"
                if changes
                else "native target proof unavailable or an existing output changed"
            )

        if not native_target_proven and (
            not recipe_qualified
            or explicit_in_target
            or inputs_match
            or target_dir != expected_target
        ):
            # Do not clean around explicit user inputs, still-valid sibling
            # outputs, or Cargo configuration whose cache paths are unknown.
            if explicit_in_target:
                isolation = "explicit binary inside target"
            elif not recipe_qualified:
                isolation = "unqualified build recipe"
            else:
                isolation = "preserve existing target contents"
            print(
                f"package cargo build decision: isolated ({isolation}; {reason})",
                file=sys.stderr,
            )
            build_in_fresh_target(
                cargo, spec, profile, binaries, outputs, variant, target_dir, build_env
            )
        else:
            with package_target_custody(target_dir):
                clean_command = None
                if not native_target_proven and target_dir.exists():
                    clean_command = [
                        resolve_command(cargo, env=build_env) or cargo,
                        "clean",
                        "--target-dir",
                        str(target_dir),
                    ]
                if clean_command is not None:
                    strategy = "clean"
                else:
                    strategy = "incremental" if native_target_proven else "fresh native"
                print(
                    f"package cargo build decision: {strategy} ({reason})",
                    file=sys.stderr,
                )
                stamp_path = source_build_stamp_path(target_dir)

                def invalidate_stamp():
                    stamp_path.unlink(missing_ok=True)

                # Admission and spawn may fail without changing the target.
                # Invalidate once the first native job is ready to resume.
                if clean_command is not None:
                    run_owned(
                        clean_command,
                        cwd=CODEX_RS_ROOT,
                        check=True,
                        env=build_env,
                        on_job_ready=lambda _job: invalidate_stamp(),
                    )
                run_cargo_build(
                    cargo,
                    spec,
                    profile,
                    binaries,
                    build_env=build_env,
                    target_dir=target_dir,
                    release_version=release_version,
                    before_resume=invalidate_stamp if clean_command is None else None,
                )
            native_target_proven = True

    validate_source_outputs(outputs)
    if binaries:
        write_source_build_stamp(
            target_dir,
            spec=spec,
            profile=profile,
            variant=variant,
            outputs=outputs,
            proven_binaries=requested_binaries,
            source_before=observation["source"],
            recipe_before=observation["recipe"],
            reused_outputs=reused_outputs,
            previous_stamp=previous_stamp,
            native_target_proven=native_target_proven,
            build_env=build_env,
            cargo=cargo,
            release_version=release_version,
        )
    return outputs


def native_outputs_match(stamp, binaries, outputs, variant):
    for binary in binaries:
        key = source_output_key_for_binary(binary, variant=variant)
        path = expected_output_for_binary(binary, outputs=outputs, variant=variant)
        if not path.exists():
            # Cargo must materialize missing outputs, including a new variant.
            continue
        fingerprint = (
            stamp.get("entrypoints", {}).get(variant.name)
            if key == "entrypoint_bin" and "entrypoints" in stamp
            else stamp["outputs"].get(key)
        )
        if not source_output_matches_fingerprint(path, fingerprint):
            return False
    return True


def package_target_custody_marker(target_dir: Path) -> Path:
    # Cargo clean owns the contents of target_dir, but not this sibling.
    return target_dir.with_name(target_dir.name + ".build-custody")


@contextmanager
def package_target_custody(target_dir: Path):
    # The package lease serializes writers. The marker also fences the next
    # writer if this process exits without confirming the Cargo job settled.
    marker = package_target_custody_marker(target_dir)
    with marker.open("x", encoding="utf-8") as handle:
        handle.write(f"pid={os.getpid()}\ntarget={target_dir}\n")
        handle.flush()
        os.fsync(handle.fileno())
    try:
        yield
    except CleanupFailed as error:
        error.add_note(
            f"Package target reserved at {target_dir}; "
            f"confirm process settlement before clearing {marker}."
        )
        raise
    except BaseException as error:
        try:
            marker.unlink()
        except OSError as cleanup_error:
            error.add_note(f"Could not clear package target custody {marker}: {cleanup_error}")
        raise
    else:
        marker.unlink()


@contextmanager
def fresh_package_target(parent: Path):
    # No automatic finalizer: after an uncertain process-tree shutdown this
    # path must stay private and intact until its consumers are known settled.
    work = Path(tempfile.mkdtemp(prefix=".package-build-", dir=parent))
    try:
        yield work
    except CleanupFailed as error:
        error.add_note(
            f"Private package target retained at {work}; "
            "confirm process settlement before disposal."
        )
        raise
    except BaseException as error:
        try:
            shutil.rmtree(work)
        except OSError as cleanup_error:
            error.add_note(f"Could not remove private package target {work}: {cleanup_error}")
        raise
    else:
        shutil.rmtree(work)


def build_in_fresh_target(cargo, spec, profile, binaries, outputs, variant, target_dir, env):
    with fresh_package_target(target_dir.parent) as work:
        run_cargo_build(
            cargo,
            spec,
            profile,
            binaries,
            build_env=env,
            target_dir=work,
            build_dir=work / "build",
        )
        output_dir = cargo_profile_output_dir(spec, profile, target_dir=work)
        copies = []
        for binary in binaries:
            destination = expected_output_for_binary(
                binary, outputs=outputs, variant=variant
            )
            source = output_dir / destination.name
            if not source.is_file():
                raise RuntimeError(f"Cargo did not produce {source}")
            copies.append((source, destination))
        staged_outputs = []
        for source, destination in copies:
            staged = work / destination.name
            shutil.copy2(source, staged)
            destination.parent.mkdir(parents=True, exist_ok=True)
            staged_outputs.append((staged, destination))
        # No output has been replaced yet. Once publication can modify output
        # bytes, interruption must not leave the old proof reusable.
        source_build_stamp_path(target_dir).unlink(missing_ok=True)
        for staged, destination in staged_outputs:
            # Replace the directory entry, not an old Cargo hardlink's bytes.
            os.replace(staged, destination)


@contextmanager
def ripgrep_package_target(spec: TargetSpec):
    # This is a private target, not part of the Codex target that may be cleaned
    # or incrementally reused. Keep it alive through package assembly.
    parent = package_target_base(spec, RIPGREP_PROFILE)
    parent.mkdir(parents=True, exist_ok=True)
    with fresh_package_target(parent) as target_dir:
        yield target_dir


def build_ripgrep(
    spec: TargetSpec, *, cargo: str, manifest: Path, target_dir: Path,
) -> Path:
    env = cargo_build_env(spec, RIPGREP_PROFILE, target_dir=target_dir)
    reject_rustflags_overrides(env)
    env.pop("CARGO_BUILD_BUILD_DIR", None)
    # Match the upstream Windows release profile and bundled static PCRE2.
    env["PCRE2_SYS_STATIC"] = "1"
    run_cargo_build(
        cargo,
        spec,
        RIPGREP_PROFILE,
        ["rg"],
        build_env=env,
        target_dir=target_dir,
        build_dir=target_dir / "build",
        extra_args=("--manifest-path", str(manifest), "--locked", "--features", "pcre2"),
    )
    output_dir = cargo_profile_output_dir(spec, RIPGREP_PROFILE, target_dir=target_dir)
    binary = output_dir / spec.rg_name
    if not binary.is_file():
        raise RuntimeError(f"Cargo did not produce {binary}")
    if pe_machine(binary) != spec.pe_machine:
        raise RuntimeError(f"Invalid ripgrep PE for {spec.target}: {binary}")
    return binary


def portable_target_config(spec: TargetSpec) -> str:
    # Match the MSVC table in scripts/build/cargo-config.toml. Cargo appends
    # command-line arrays to that table, so rustc takes the last target-cpu
    # while retaining the static CRT, stack size and per-target flags.
    cpu = {
        "x86_64-pc-windows-msvc": "x86-64",
        "aarch64-pc-windows-msvc": "generic",
    }[spec.target]
    return (
        """target.'cfg(all(windows, target_env = "msvc"))'.rustflags = """
        f'["-C", "target-cpu={cpu}"]'
    )


def run_cargo_build(
    cargo: str,
    spec: TargetSpec,
    profile: str,
    binaries: list[str],
    *,
    target_dir: Path,
    release_version: str | None = None,
    build_env: dict[str, str] | None = None,
    build_dir: Path | None = None,
    extra_args: tuple[str, ...] = (),
    before_resume=None,
) -> None:
    cargo_env = (
        build_env
        if build_env is not None
        else cargo_build_env(
            spec, profile, target_dir=target_dir, release_version=release_version
        )
    )
    cmd = [
        resolve_command(cargo, env=cargo_env) or cargo,
        "build",
        "--target-dir",
        str(target_dir),
        "--target",
        spec.target,
        "--profile",
        profile,
        "--config",
        portable_target_config(spec),
    ]
    if build_dir is not None:
        # --target-dir alone does not isolate a configured Cargo build-dir.
        # Older Cargo uses the fresh target dir for both outputs and intermediates.
        build_dir_value = json.dumps(str(build_dir), ensure_ascii=False)
        cmd.extend(["--config", f"build.build-dir={build_dir_value}"])
    for binary in binaries:
        cmd.extend(["--bin", binary])
    cmd.extend(extra_args)

    print("+", " ".join(cmd))
    start = time.perf_counter()
    try:
        run_build(
            cmd,
            direct_cargo=Path(cmd[0]).stem.casefold() == "cargo",
            cwd=CODEX_RS_ROOT,
            check=True,
            env=cargo_env,
            creationflags=batch_creation_flags(),
            capture_output=bool(extra_args),
            before_resume=before_resume,
        )
    except subprocess.CalledProcessError as exc:
        for detail in (exc.stdout, exc.stderr):
            if detail:
                print(detail.decode("utf-8", errors="replace"), end="", file=sys.stderr)
        raise RuntimeError(
            "package cargo build failed: "
            f"bins={','.join(binaries)} "
            f"target={spec.target} "
            f"profile={profile} "
            f"target_dir={target_dir} "
            f"exit_code={exc.returncode}"
        ) from exc
    elapsed = time.perf_counter() - start
    print(
        "package cargo build: "
        f"bins={','.join(binaries)} "
        f"target_dir={target_dir} "
        f"profile={profile} "
        f"elapsed={elapsed:.2f}s"
    )


def source_binaries_for_target(
    variant: PackageVariant,
    *,
    build_entrypoint: bool,
    build_code_mode_host: bool,
) -> list[str]:
    binaries = []
    if build_entrypoint:
        binaries.append(variant.cargo_bin)
    if build_code_mode_host:
        binaries.append("codex-code-mode-host")
    return binaries


def validate_prebuilt_executable_targets(
    spec: TargetSpec,
    *,
    entrypoint_bin: Path | None,
    code_mode_host_bin: Path | None,
) -> None:
    expected_machine = spec.pe_machine
    for role, path in (
        ("entrypoint", entrypoint_bin),
        ("code-mode-host", code_mode_host_bin),
    ):
        if path is None or not path.is_file():
            continue
        machine = pe_machine(path)
        if machine is None:
            raise RuntimeError(f"Invalid PE executable for prebuilt {role}: {path}")
        if machine != expected_machine:
            raise RuntimeError(
                f"prebuilt {role} target mismatch: {path} has PE machine "
                f"0x{machine:04x}, expected 0x{expected_machine:04x}"
            )


def validate_explicit_output_paths(
    *,
    entrypoint_bin: Path | None,
    code_mode_host_bin: Path | None,
) -> None:
    explicit_paths = [
        ("--entrypoint-bin", "prebuilt entrypoint executable", entrypoint_bin),
        (
            "--code-mode-host-bin",
            "prebuilt code-mode host executable",
            code_mode_host_bin,
        ),
    ]
    resolved: list[tuple[str, Path]] = []
    for flag, description, path in explicit_paths:
        if path is not None and not path.is_file():
            raise RuntimeError(f"{description} does not exist: {path}")
        if path is None:
            continue
        canonical = path.resolve(strict=True)
        for prior_flag, prior_path in resolved:
            if canonical == prior_path or canonical.samefile(prior_path):
                raise RuntimeError(
                    f"{flag} and {prior_flag} must refer to distinct executables; "
                    f"both resolve to {canonical}"
                )
        resolved.append((flag, canonical))


def resolve_output_path(
    explicit_path: Path | None, default_path: Path | None
) -> Path | None:
    if explicit_path is not None:
        return explicit_path.resolve()

    return default_path


def validate_distinct_output_paths(outputs: SourceBuildOutputs) -> None:
    resolved: list[tuple[str, Path]] = []
    for role, path in vars(outputs).items():
        if path is None:
            continue
        canonical = path.resolve()
        for prior_role, prior_path in resolved:
            if canonical == prior_path or (
                canonical.exists()
                and prior_path.exists()
                and canonical.samefile(prior_path)
            ):
                raise RuntimeError(
                    f"{role} and {prior_role} must refer to distinct executables; "
                    f"both resolve to {canonical}"
                )
        resolved.append((role, canonical))


def cargo_profile_output_dir(
    spec: TargetSpec,
    profile: str,
    *,
    target_dir: Path | None = None,
) -> Path:
    target_dir = cargo_target_dir() if target_dir is None else target_dir
    return target_dir / spec.target / cargo_profile_dirname(profile)


def package_target_base(spec: TargetSpec, profile: str) -> Path:
    explicit = os.environ.get(PACKAGE_TARGET_DIR_ENV)
    if explicit is not None:
        return resolve_cargo_target_dir(explicit).resolve()
    # Test and bench share Cargo output directory names with dev and release,
    # respectively, but must retain separate package cache/stamp lanes.
    lane = "debug" if profile == "dev" else profile
    return (CODEX_RS_ROOT / "target" / "package" / f"{spec.target}-{lane}").resolve()


def cargo_package_target_dir(spec: TargetSpec, profile: str) -> Path:
    return _package_target_selection(spec, profile, package_target_base(spec, profile)).path


def _held_package_target_selection(spec, profile, base):
    return (_leased_targets.get() or {}).get((spec.target, profile, str(base)))


def _package_target_selection(spec, profile, base):
    held = _held_package_target_selection(spec, profile, base)
    if held is not None:
        return held
    env = cargo_build_env(spec, profile, target_dir=base)
    config_graph = read_cargo_config_graph(env)
    identity = effective_tool_contents(spec, env, config_graph=config_graph)
    external = external_input_fingerprint(spec, env, config_graph=config_graph)
    path = _target_for_tools(base, identity, external, spec=spec, profile=profile).resolve()
    # Retain the lane's selection evidence for diagnosis only. The build
    # recipe and its post-build comparison still observe these inputs afresh.
    return _PackageTargetSelection(path, identity, external)


def _target_for_tools(base, identity, external_inputs, *, spec, profile):
    if external_inputs["inputs"] or external_inputs["status"] != "ok":
        identity = {"tools": identity, "external_inputs": external_inputs}
    if PACKAGE_TARGET_DIR_ENV in os.environ:
        # The default base already includes the target/profile. An override is
        # a common parent, not authority to share custody across lanes.
        identity = {"target": spec.target, "profile": profile, "inputs": identity}
    key = hashlib.sha256(json.dumps(identity, sort_keys=True).encode()).hexdigest()[:20]
    return base / f"toolchain-{key}"


def effective_tool_contents(spec, env, *, config_graph=None):
    build_tools = {}
    linkers = {}
    unavailable = {}
    configs, fingerprint = config_graph or read_cargo_config_graph(env)
    if fingerprint["status"] != "ok":
        unavailable["cargo_config"] = {"status": "unavailable"}
    for path, config in configs:
        build = config.get("build", {})
        targets = config.get("target", {})
        if not isinstance(build, dict) or not isinstance(targets, dict):
            unavailable[str(path)] = {"status": "unavailable"}
            continue

        def config_command(value, base=path.parent.parent):
            if "/" in value or "\\" in value:
                return str((base / value).resolve())
            return value

        for name in ("rustc", "rustc-wrapper", "rustc-workspace-wrapper"):
            value = build.get(name)
            if isinstance(value, str):
                build_tools.setdefault(name, config_command(value))
            elif name in build:
                unavailable[str(path)] = {"status": "unavailable"}
        for target, values in targets.items():
            if not isinstance(values, dict):
                unavailable[str(path)] = {"status": "unavailable"}
            elif "linker" in values:
                if isinstance(values["linker"], str):
                    linkers.setdefault(target, config_command(values["linker"]))
                else:
                    unavailable[str(path)] = {"status": "unavailable"}

    commands = {}
    for name, env_name, default in (
        ("rustc", "RUSTC", "rustc"),
        ("rustc-wrapper", "RUSTC_WRAPPER", ""),
        ("rustc-workspace-wrapper", "RUSTC_WORKSPACE_WRAPPER", ""),
    ):
        value = env.get(
            env_name, env.get(f"CARGO_BUILD_{env_name}", build_tools.get(name, default))
        )
        if value:
            commands[env_name if name != "rustc" else name] = value

    linker_name = cargo_target_linker_env_name(spec.target)
    linker = env.get(linker_name, linkers.get(spec.target))
    if linker is None:
        matches = []
        for target, command in linkers.items():
            if not target.startswith("cfg("):
                continue
            matched = cfg_matches_target(target, spec)
            if matched is None:
                unavailable[target] = {"status": "unavailable"}
            elif matched:
                matches.append(command)
        if len(matches) == 1:
            linker = matches[0]
        elif matches:
            unavailable["linker"] = {"status": "unavailable"}
    if linker:
        commands[linker_name] = linker
    for name in ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
        if name in commands:
            # Even a native wrapper can dispatch to a different compiler or
            # transform its arguments without changing the wrapper's bytes.
            unavailable[name] = {
                **executable_content_identity(commands.pop(name), env),
                "status": "unavailable",
                "error": "compiler wrapper dispatch cannot be qualified",
            }
    flags = [
        value for name, value in env.items()
        if name.endswith("RUSTFLAGS") or name in {"RUSTDOCFLAGS", "CARGO_ENCODED_RUSTFLAGS"}
    ]
    if any(
        "codegen-backend" in value or "--sysroot" in value
        for value in [*flags, *(json.dumps(config, default=str) for _, config in configs)]
    ) or any(name.endswith("_CODEGEN_BACKEND") for name in env):
        unavailable["compiler_flags"] = {
            "status": "unavailable",
            "error": "compiler backend or sysroot override cannot be qualified",
        }
    return unavailable | {
        name: executable_content_identity(
            command, env, rust_tool="rustc" if name == "rustc" else None
        )
        for name, command in commands.items()
    }


def cfg_matches_target(expression: str, spec: TargetSpec) -> bool | None:
    """Match built-in Windows cfg selectors; unknown predicates cannot prove reuse."""
    facts = {
        "target_arch": "aarch64" if spec.target.startswith("aarch64-") else "x86_64",
        "target_os": "windows",
        "target_family": "windows",
        "target_env": "msvc",
        "target_vendor": "pc",
        "target_pointer_width": "64",
        "target_endian": "little",
    }
    tokens = iter(
        re.findall(r'"(?:[^"\\]|\\.)*"|[A-Za-z_][A-Za-z_0-9]*|\S', expression)
    )
    token = next(tokens, None)

    def parse():
        nonlocal token
        name = token
        token = next(tokens, None)
        if token == "=":
            value = json.loads(next(tokens))
            token = next(tokens, None)
            return facts[name] == value if name in facts else None
        if token != "(":
            return {"windows": True, "unix": False}.get(name)
        token = next(tokens, None)
        values = []
        while token != ")":
            values.append(parse())
            if token != ",":
                break
            token = next(tokens, None)
        if token != ")":
            raise ValueError("invalid cfg selector")
        token = next(tokens, None)
        if name == "all":
            return False if False in values else None if None in values else True
        if name == "any":
            return True if True in values else None if None in values else False
        if name in {"cfg", "not"} and len(values) == 1:
            return values[0] if name == "cfg" or values[0] is None else not values[0]
        return None

    try:
        matched = parse()
        return matched if token is None else None
    except (ValueError, StopIteration, TypeError, RecursionError):
        return None


def cargo_target_dir() -> Path:
    target_dir = os.environ.get("CARGO_TARGET_DIR")
    if target_dir is None:
        return CODEX_RS_ROOT / "target"

    return resolve_cargo_target_dir(target_dir)


def resolve_cargo_target_dir(target_dir: str) -> Path:
    # Cargo resolves relative CARGO_TARGET_DIR values from its working directory.
    # run_cargo_build uses cwd=CODEX_RS_ROOT, so keep this helper tied to that cwd.
    path = Path(target_dir)
    if path.is_absolute():
        return path

    return CODEX_RS_ROOT / path


def cargo_build_env(
    spec: TargetSpec,
    profile: str,
    *,
    target_dir: Path,
    release_version: str | None = None,
) -> dict[str, str]:
    env = dict(os.environ)
    env.pop("CARGO_TARGET_DIR", None)
    # This is injected into tool processes per chat, not a compiler input.
    # Remove it from execution as well as evidence, leaving arbitrary build
    # script inputs covered by the full environment fingerprint.
    env.pop("CODEX_THREAD_ID", None)
    archive = env.get("RUSTY_V8_ARCHIVE")
    if archive and "://" not in archive:
        archive_path = CODEX_RS_ROOT / archive
        if archive_path.is_dir():
            archive_path = next(
                (
                    path
                    for suffix in (".lib.gz", ".lib")
                    if (
                        path := archive_path / f"rusty_v8_release_{spec.target}{suffix}"
                    ).is_file()
                ),
                archive_path,
            )
        if archive_path.is_file():
            digest = source_output_fingerprint(archive_path)["sha256"]
            pin = env.get("RUSTY_V8_ARCHIVE_SHA256")
            if pin and pin.lower() != digest:
                raise RuntimeError(
                    "RUSTY_V8_ARCHIVE_SHA256 does not match the selected local archive"
                )
            # V8's build script runs in its crate directory, not CODEX_RS_ROOT.
            # Pass the same local file we hashed, including for relative overrides.
            env["RUSTY_V8_ARCHIVE"] = str(archive_path)
            # Upstream enforces this pin and treats it as a rerun input.
            env["RUSTY_V8_ARCHIVE_SHA256"] = digest
    env.setdefault("RUST_MIN_STACK", DEFAULT_RUST_MIN_STACK)
    if release_version is not None:
        env["CODEX_RELEASE_VERSION"] = release_version
    # Leave the shared target tables in effect; run_cargo_build appends the
    # portable CPU to the MSVC table without replacing its other flags.
    if spec.target.endswith("-msvc"):
        linker_env_name = cargo_target_linker_env_name(spec.target)
        if not env.get(linker_env_name):
            lld_link = find_windows_lld_link()
            if lld_link:
                env[linker_env_name] = lld_link
    env.update(shared_rust_tool_env.direct_compiler_env(env))
    return env


def reject_rustflags_overrides(env: dict[str, str]) -> None:
    # Cargo lets either variable, even when empty, replace every target
    # rustflags table, which would package binaries without the 8 MiB stack and
    # static CRT that codex-rs/.cargo/config.toml supplies. The per-target form
    # joins those tables instead.
    for name in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"):
        if name in env:
            raise RuntimeError(
                f"{name} is set and would replace the target rustflags in "
                "codex-rs/.cargo/config.toml (8 MiB stack, static CRT). Unset it; "
                "add flags with CARGO_TARGET_<TRIPLE>_RUSTFLAGS, which Cargo joins "
                "with them."
            )


def cargo_target_linker_env_name(target: str) -> str:
    return f"CARGO_TARGET_{target.upper().replace('-', '_')}_LINKER"


def find_windows_lld_link() -> str | None:
    return shared_rust_tool_env.find_windows_lld_link(
        os.environ,
        which=shutil.which,
        default_path=WINDOWS_LLVM_LLD_LINK_DEFAULT,
    )


def cargo_profile_dirname(profile: str) -> str:
    if profile in {"dev", "test"}:
        return "debug"
    if profile in {"release", "bench"}:
        return "release"
    return profile


def binaries_missing_for_reuse(
    binaries: list[str],
    *,
    outputs: SourceBuildOutputs,
    variant: PackageVariant,
    target_dir: Path,
    spec: TargetSpec,
    profile: str,
    reuse_existing: bool,
    force_rebuild: bool,
    cargo: str = "cargo",
    release_version: str | None = None,
    build_env: dict[str, str] | None = None,
    observation: dict[str, dict] | None = None,
    reused_outputs: dict[str, dict] | None = None,
) -> list[str]:
    if force_rebuild or not reuse_existing:
        return binaries

    stamp = read_source_build_stamp(target_dir, variant=variant)
    if stamp is None:
        return binaries
    if observation is not None:
        observation["stamp"] = stamp

    stamp_outputs = stamp.get("outputs")
    if not isinstance(stamp_outputs, dict):
        return binaries

    missing = []
    for binary in binaries:
        output_key = source_output_key_for_binary(binary, variant=variant)
        output = expected_output_for_binary(
            binary,
            outputs=outputs,
            variant=variant,
        )
        if not source_output_matches_fingerprint(output, stamp_outputs.get(output_key)):
            missing.append(binary)

    if missing == binaries:
        return binaries
    if observation is None:
        observation = {}
    observation["recipe"] = build_recipe_fingerprint(
        spec=spec,
        profile=profile,
        cargo=cargo,
        release_version=release_version,
        build_env=build_env,
    )
    if not source_build_stamp_metadata_matches(
        stamp,
        spec=spec,
        profile=profile,
        variant=variant,
        recipe=observation["recipe"],
    ):
        return binaries
    observation["source"] = source_tree_fingerprint()
    if not source_build_stamp_source_matches(stamp, source=observation["source"]):
        return binaries
    if reused_outputs is not None:
        for binary in binaries:
            if binary not in missing:
                key = source_output_key_for_binary(binary, variant=variant)
                reused_outputs[key] = stamp_outputs[key]
    return missing


def expected_output_for_binary(
    binary: str,
    *,
    outputs: SourceBuildOutputs,
    variant: PackageVariant,
) -> Path:
    if binary == variant.cargo_bin:
        return outputs.entrypoint_bin
    if binary == "codex-code-mode-host":
        return outputs.code_mode_host_bin
    raise RuntimeError(f"unknown source binary output: {binary}")


def source_output_key_for_binary(
    binary: str,
    *,
    variant: PackageVariant,
) -> str:
    if binary == variant.cargo_bin:
        return "entrypoint_bin"
    if binary == "codex-code-mode-host":
        return "code_mode_host_bin"
    raise RuntimeError(f"unknown source binary output: {binary}")


def validate_source_outputs(outputs: SourceBuildOutputs) -> None:
    for path in [
        outputs.entrypoint_bin,
        outputs.code_mode_host_bin,
    ]:
        if path is not None and not path.is_file():
            raise RuntimeError(f"cargo build did not produce expected binary: {path}")


def source_build_stamp_path(target_dir: Path) -> Path:
    return target_dir / SOURCE_BUILD_STAMP


def read_source_build_stamp(
    target_dir: Path, *, variant: PackageVariant | None = None
) -> dict | None:
    path = source_build_stamp_path(target_dir)
    if not path.is_file():
        return None
    try:
        stamp = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError):
        return None
    if (
        not isinstance(stamp, dict)
        or not isinstance(stamp.get("outputs"), dict)
        or not isinstance(stamp.get("entrypoints", {}), dict)
    ):
        return None
    if variant is not None and "entrypoints" in stamp:
        stamp["outputs"] = {
            **stamp.get("outputs", {}),
            "entrypoint_bin": stamp["entrypoints"].get(variant.name),
        }
    return stamp


def write_source_build_stamp(
    target_dir: Path,
    *,
    spec: TargetSpec,
    profile: str,
    variant: PackageVariant,
    outputs: SourceBuildOutputs,
    cargo: str = "cargo",
    release_version: str | None = None,
    build_env: dict[str, str] | None = None,
    proven_binaries: list[str] | None = None,
    source_before: dict | None = None,
    recipe_before: dict | None = None,
    reused_outputs: dict[str, dict] | None = None,
    previous_stamp: dict | None = None,
    native_target_proven: bool = False,
) -> None:
    stamp = {
        "native_target_proven": native_target_proven,
        "target": spec.target,
        "profile": profile,
        "variant": variant.name,
        "build_recipe": build_recipe_fingerprint(
            spec=spec,
            profile=profile,
            cargo=cargo,
            release_version=release_version,
            build_env=build_env,
        ),
        "source": source_tree_fingerprint(),
        "outputs": (
            source_output_fingerprints(outputs)
            if proven_binaries is None
            else {
                source_output_key_for_binary(
                    binary, variant=variant
                ): source_output_fingerprint(
                    expected_output_for_binary(binary, outputs=outputs, variant=variant)
                )
                for binary in proven_binaries
            }
        ),
    }
    path = source_build_stamp_path(target_dir)
    for key, fingerprint in (reused_outputs or {}).items():
        if stamp["outputs"].get(key) != fingerprint:
            path.unlink(missing_ok=True)
            raise RuntimeError(f"package reused output changed during build: {key}")
    if source_before is not None and (
        (source_before.get("status") == "ok" and stamp["source"] != source_before)
        or stamp["build_recipe"] != recipe_before
    ):
        path.unlink(missing_ok=True)
        changes = (
            package_source_changes(source_before, stamp["source"])
            if source_before.get("status") == "ok"
            else []
        )
        changes += package_recipe_changes(recipe_before, stamp["build_recipe"])
        raise RuntimeError(
            "package build inputs changed during build; "
            f"retry packaging: {', '.join(changes)}"
        )
    if source_before is not None and (
        source_before.get("status") != "ok"
        or not recipe_inputs_qualified(stamp["build_recipe"])
    ):
        path.unlink(missing_ok=True)
        detail = package_input_diagnostic(source_before, stamp["build_recipe"])
        print(
            "package cargo reuse disabled: build inputs changed or could not be verified"
            + (f": {detail!a}" if detail else "")
        )
        return
    entrypoints = {}
    if (
        previous_stamp is not None
        and source_build_stamp_metadata_matches(
            previous_stamp,
            spec=spec,
            profile=profile,
            variant=variant,
            recipe=stamp["build_recipe"],
        )
        and source_build_stamp_source_matches(previous_stamp, source=stamp["source"])
    ):
        for name, fingerprint in previous_stamp.get("entrypoints", {}).items():
            if (
                name == variant.name
                and stamp["outputs"].get("entrypoint_bin") is not None
            ):
                continue
            if (
                isinstance(fingerprint, dict)
                and isinstance(fingerprint.get("path"), str)
                and source_output_matches_fingerprint(
                    Path(fingerprint["path"]), fingerprint
                )
            ):
                entrypoints[name] = fingerprint
        for name, fingerprint in previous_stamp.get("outputs", {}).items():
            if (
                name != "entrypoint_bin"
                and name not in stamp["outputs"]
                and isinstance(fingerprint, dict)
                and isinstance(fingerprint.get("path"), str)
                and source_output_matches_fingerprint(
                    Path(fingerprint["path"]), fingerprint
                )
            ):
                stamp["outputs"][name] = fingerprint
    if stamp["outputs"].get("entrypoint_bin") is not None:
        entrypoints[variant.name] = stamp["outputs"]["entrypoint_bin"]
    stamp["entrypoints"] = entrypoints
    write_json_atomic(path, stamp)


def source_build_stamp_matches(
    target_dir: Path,
    *,
    spec: TargetSpec,
    profile: str,
    variant: PackageVariant,
    outputs: SourceBuildOutputs,
    cargo: str = "cargo",
    release_version: str | None = None,
) -> bool:
    stamp = read_source_build_stamp(target_dir, variant=variant)
    if stamp is None or stamp.get("target") != spec.target or stamp.get("profile") != profile:
        return False

    recipe = build_recipe_fingerprint(
        spec=spec, profile=profile, cargo=cargo, release_version=release_version
    )
    if not source_build_stamp_metadata_matches(
        stamp,
        spec=spec,
        profile=profile,
        variant=variant,
        recipe=recipe,
    ):
        detail = package_input_diagnostic({"status": "ok"}, recipe)
        if detail:
            print(f"package Cargo recipe unavailable: {detail!a}", file=sys.stderr)
        else:
            changes = package_recipe_changes(stamp.get("build_recipe"), recipe)
            if changes:
                print(f"package Cargo recipe changed: {', '.join(changes)}", file=sys.stderr)
        return False

    if not source_outputs_match_fingerprints(outputs, stamp.get("outputs")):
        return False

    source = source_tree_fingerprint()
    if source.get("status") != "ok":
        detail = package_input_diagnostic(source, recipe)
        if detail:
            print(f"package Cargo source unavailable: {detail!a}", file=sys.stderr)
    matches = source_build_stamp_source_matches(stamp, source=source)
    if not matches and source.get("status") == "ok":
        changes = package_source_changes(stamp.get("source"), source)
        print(f"package Cargo source changed: {', '.join(changes)}", file=sys.stderr)
    return matches


def source_build_stamp_metadata_matches(
    stamp: dict,
    *,
    spec: TargetSpec,
    profile: str,
    variant: PackageVariant,
    cargo: str = "cargo",
    release_version: str | None = None,
    build_env: dict[str, str] | None = None,
    recipe: dict | None = None,
) -> bool:
    if stamp.get("target") != spec.target or stamp.get("profile") != profile:
        return False
    recipe = (
        recipe
        if recipe is not None
        else build_recipe_fingerprint(
            spec=spec,
            profile=profile,
            cargo=cargo,
            release_version=release_version,
            build_env=build_env,
        )
    )
    return recipe_inputs_qualified(recipe) and stamp.get("build_recipe") == recipe


def package_source_changes(before, after) -> list[str]:
    if before == after:
        return []
    if (
        not isinstance(before, dict)
        or before.get("status") != "ok"
        or after.get("status") != "ok"
    ):
        return ["source evidence"]
    return [
        label
        for key, label in (("git_head", "HEAD"), ("working_tree_sha256", "worktree"))
        if before.get(key) != after.get(key)
    ] or ["source evidence"]


def package_recipe_changes(before, after) -> list[str]:
    # Report category names only; observations can contain sensitive paths,
    # tool output and environment names or digests.
    if before == after:
        return []
    if not isinstance(before, dict):
        return ["build recipe evidence"]
    labels = {
        "cargo": "tool payload",
        "rustc": "tool payload",
        "tools": "tool payload",
        "cargo_config": "Cargo config",
        "profile_config": "Cargo config",
        "external_inputs": "external inputs",
        "environment": "build environment",
    }
    return sorted({
        labels.get(key, "build recipe")
        for key in before.keys() | after.keys()
        if key not in before or key not in after or before[key] != after[key]
    })


def package_input_diagnostic(source: dict, recipe: dict) -> str | None:
    if source.get("status") != "ok":
        return source.get("detail", source.get("reason"))
    for name, evidence in (
        ("external inputs", recipe["external_inputs"]),
        ("Cargo config", recipe["cargo_config"]),
        ("Cargo", recipe["cargo"]),
        ("rustc", recipe["rustc"]),
        *recipe["tools"].items(),
    ):
        if evidence.get("status") == "unavailable":
            detail = evidence.get("reason") or evidence.get("error") or "not observed"
            return f"{name}: {detail}"
    return None


def recipe_inputs_qualified(recipe: dict) -> bool:
    return (
        all(recipe[tool].get("status") != "unavailable" for tool in ("cargo", "rustc"))
        and all(
            tool.get("status") != "unavailable"
            for tool in recipe.get("tools", {}).values()
        )
        and recipe.get("external_inputs", {}).get("status") == "ok"
        and recipe.get("cargo_config", {}).get("status") == "ok"
    )


def build_recipe_fingerprint(
    *,
    spec: TargetSpec,
    profile: str,
    cargo: str = "cargo",
    release_version: str | None = None,
    build_env: dict[str, str] | None = None,
) -> dict[str, object]:
    """Capture toolchain and environment inputs that can change Cargo output."""
    base = package_target_base(spec, profile)
    selection = _held_package_target_selection(spec, profile, base)
    held = selection.path if selection is not None else None
    effective_env = (
        build_env
        if build_env is not None
        else cargo_build_env(
            spec, profile, target_dir=held or base, release_version=release_version
        )
    )
    # Each proof boundary still observes executable contents freshly. Target
    # derivation reuses this observation rather than hashing the tools again.
    config_graph = read_cargo_config_graph(effective_env)
    tools = effective_tool_contents(spec, effective_env, config_graph=config_graph)
    external_inputs = external_input_fingerprint(
        spec, effective_env, config_graph=config_graph
    )
    target_dir = held or _target_for_tools(
        base, tools, external_inputs, spec=spec, profile=profile
    ).resolve()
    if build_env is None:
        effective_env = cargo_build_env(
            spec, profile, target_dir=target_dir, release_version=release_version
        )
    rustc = tools.get("rustc", {}).get("path", effective_env.get("RUSTC", "rustc"))
    # Build scripts and env!/option_env! can consume arbitrary variables.
    # Conservatively hash the full supplied environment, including absent vs
    # empty values, rather than treating an allowlist as Cargo freshness proof.
    environment: dict[str, object] = {}
    for name in sorted(effective_env):
        value = effective_env.get(name)
        if value is None:
            continue
        environment[name] = {
            "sha256": hashlib.sha256(value.encode("utf-8")).hexdigest()
        }
    effective_command = [
        cargo,
        "build",
        "--target-dir",
        str(target_dir),
        "--target",
        spec.target,
        "--profile",
        profile,
        "--config",
        portable_target_config(spec),
    ]

    cargo_identity = command_identity(
        cargo, "--version", "--verbose", env=effective_env, rust_tool="cargo"
    )
    cargo_payload = selected_tool_payload(cargo_identity)
    rustc_payload = selected_tool_payload(tools.get("rustc", {}))
    sysroot = rustc_payload.get("sysroot")
    if cargo_identity.get("status") != "unavailable" and (
        sysroot is None
        or (
            Path(cargo_payload["dispatch_rustc"]) != Path(rustc_payload["path"])
            if "dispatch_rustc" in cargo_payload
            else Path(cargo_payload["path"]).parent != Path(sysroot) / "bin"
        )
    ):
        # The compiler probed from this environment must be the physical
        # toolchain associated with Cargo. A launcher that supplies a different
        # effective toolchain cannot authorize skipping Cargo.
        cargo_identity.update(
            status="unavailable", error="Cargo compiler dispatch cannot be qualified"
        )
    configs, config_fingerprint = config_graph
    if config_fingerprint["status"] == "ok" and any("include" in data for _, data in configs):
        version = re.match(r"cargo (\d+)\.(\d+)\.", cargo_identity.get("version", ""))
        # Older Cargo may ignore includes rather than consuming the qualified
        # graph. Do not attest to those tools or reuse those Cargo artifacts.
        if version is None or tuple(map(int, version.groups())) < (1, 93):
            config_fingerprint = {
                **config_fingerprint,
                "status": "unavailable",
                "reason": "Cargo config includes require Cargo 1.93 or newer for package reuse",
            }

    return {
        "schema_version": 10,
        "target": spec.target,
        "profile": profile,
        "cargo": cargo_identity,
        "rustc": command_identity(
            rustc, "-Vv", env=effective_env, content_identity=tools.get("rustc")
        ),
        "tools": tools,
        "external_inputs": external_inputs,
        "environment": environment,
        "effective_command_sha256": hashlib.sha256(
            "\0".join(effective_command).encode("utf-8")
        ).hexdigest(),
        "recipe_source": files_fingerprint(
            (
                REPO_ROOT / "scripts" / "build" / "package_cargo.py",
                REPO_ROOT / "scripts" / "build" / "cargo_resources.py",
                REPO_ROOT / "scripts" / "codex_package" / "targets.py",
                REPO_ROOT / "scripts" / "build" / "rust_tool_env.py",
                REPO_ROOT / "scripts" / "build" / "common-rust-env.ps1",
                REPO_ROOT / "scripts" / "common" / "file_digest.py",
            )
        ),
        "profile_config": files_fingerprint(
            (
                REPO_ROOT / "Cargo.toml",
                REPO_ROOT / "codex-rs" / "Cargo.toml",
            )
        ),
        "cargo_config": config_fingerprint,
    }


def cargo_config_paths(env: dict[str, str]) -> tuple[Path, ...]:
    # Cargo searches from its invocation directory to the filesystem root,
    # then CARGO_HOME (including the default home when the variable is unset).
    cwd = CODEX_RS_ROOT.resolve()
    home = cargo_home_path(env, cwd)
    directories = [path / ".cargo" for path in (cwd, *cwd.parents)]
    directories.append(home)
    return tuple(
        directory / name
        for directory in directories
        for name in ("config", "config.toml")
    )


def active_cargo_config_paths(env):
    paths = cargo_config_paths(env)
    for legacy, modern in zip(paths[::2], paths[1::2]):
        # Cargo prefers the legacy file at the same location. The search
        # order is nearest first; CARGO_HOME has lowest priority.
        path = legacy if legacy.is_file() else modern
        if path.is_file():
            yield path


def read_cargo_config_graph(env):
    """Read participating layers in descending Cargo precedence and bind their bytes."""
    configs = []
    fingerprint = {"status": "ok", "files": []}

    def read_layer(path: Path, ancestors: frozenset[Path], *, optional=False):
        identity = path.resolve()
        if identity in ancestors:
            raise ValueError(f"Cargo configuration include cycle at {path}")
        try:
            raw = path.read_bytes()
        except (FileNotFoundError, NotADirectoryError):
            if optional:
                return
            raise
        fingerprint["files"].append(
            {"path": str(path), "sha256": hashlib.sha256(raw).hexdigest()}
        )
        document = tomllib.loads(raw.decode("utf-8-sig"))
        configs.append((path, document))
        includes = document.get("include", [])
        if not isinstance(includes, list):
            raise ValueError(f"Cargo configuration includes must be an array: {path}")
        # The including file wins, then later includes before earlier ones.
        for include in reversed(includes):
            optional_child = False
            if isinstance(include, dict) and not set(include) - {"path", "optional"}:
                optional_child = include.get("optional", False)
                include = include.get("path")
            if (
                not isinstance(include, str)
                or not include.endswith(".toml")
                or not isinstance(optional_child, bool)
            ):
                raise ValueError(f"Invalid Cargo configuration include in {path}")
            read_layer(
                Path(os.path.abspath(path.parent / include)),
                ancestors | {identity},
                optional=optional_child,
            )

    try:
        for path in active_cargo_config_paths(env):
            read_layer(path, frozenset())
    except (OSError, ValueError, RuntimeError) as error:
        fingerprint.update(status="unavailable", reason=str(error))
    return configs, fingerprint


def observable_cargo_configs(env, *, config_graph=None):
    if "CARGO_BUILD_BUILD_DIR" in env:
        raise ValueError("Cargo build-dir is configured outside the package target")
    configs, fingerprint = config_graph or read_cargo_config_graph(env)
    if fingerprint["status"] != "ok":
        raise ValueError(fingerprint["reason"])
    for path, document in configs:
        variables = document.get("env", {})
        if not isinstance(variables, dict) or not all(
            cargo_env_entry_is_shadowed(name, value, env)
            for name, value in variables.items()
        ):
            # Unshadowed configuration can supply forced or config-relative
            # paths to build processes that the parent environment cannot see.
            raise ValueError(f"Cargo config [env] is not qualified for reuse: {path}")
        build = document.get("build", {})
        if not isinstance(build, dict) or "build-dir" in build:
            raise ValueError(f"Cargo build-dir is not qualified for reuse: {path}")
    return configs


def cargo_env_entry_is_shadowed(name, setting, env):
    # Cargo only injects a non-forced value when the process environment does
    # not already contain the key. Accept no-ops without resolving a partial
    # set of active Cargo [env] entries or their inter-file merge.
    if name not in env:
        return False
    if isinstance(setting, str):
        return True
    return (
        isinstance(setting, dict)
        and not set(setting) - {"value", "force", "relative"}
        and isinstance(setting.get("value"), str)
        and setting.get("force", False) is False
        and isinstance(setting.get("relative", False), bool)
    )


def external_input_fingerprint(
    spec: TargetSpec, env: dict[str, str], *, config_graph=None
) -> dict:
    """Hash selected native files and local Cargo dependency/source roots.

    Follow declared local edges, including transitive path dependencies, rather
    than guessing paths from arbitrary environment variables or hashing caches.
    Unknown closure disables receipts and requires a fresh private Cargo build.
    """
    inputs: dict[str, object] = {}
    seen: set[Path] = set()
    checkout_packages: set[Path] = set()
    root = CODEX_RS_ROOT.resolve()

    def digest_tree(path: Path) -> None:
        path = path.resolve(strict=True)
        if not path.is_dir():
            raise ValueError(f"not a local source directory: {path}")
        digest = hashlib.sha256()

        def unreadable(error):
            raise error

        for directory, directories, files in os.walk(
            path, onerror=unreadable, followlinks=False
        ):
            directories[:] = sorted(name for name in directories if name != ".git")
            for name in sorted(directories + files):
                entry = Path(directory) / name
                relative = entry.relative_to(path)
                if name == ".git":
                    continue
                if entry.is_symlink() or (
                    hasattr(entry, "is_junction") and entry.is_junction()
                ):
                    raise ValueError(f"opaque local link: {entry}")
                if entry.is_file():
                    fingerprint = source_output_fingerprint(entry)
                    record = [
                        relative.as_posix(),
                        fingerprint["size"],
                        fingerprint["sha256"],
                    ]
                elif entry.is_dir():
                    record = [relative.as_posix(), "directory"]
                else:
                    raise ValueError(f"unsupported local input: {entry}")
                digest.update(json.dumps(record, separators=(",", ":")).encode())
                digest.update(b"\n")
        inputs[str(path)] = {"kind": "directory", "sha256": digest.hexdigest()}

    def local_package(path: Path) -> None:
        path = path.resolve(strict=True)
        if path in seen:
            return
        seen.add(path)
        if not path.is_relative_to(root):
            digest_tree(path)
        manifest = path / "Cargo.toml"
        if not manifest.is_file():
            raise ValueError(f"missing local dependency manifest: {manifest}")
        document = tomllib.loads(manifest.read_text(encoding="utf-8"))
        if path == root and '"codegen-backend":' in json.dumps(
            document.get("profile", {}), default=str
        ):
            raise ValueError("Cargo profile codegen backend cannot be qualified")
        if path.is_relative_to(root) and (path != root or "package" in document):
            checkout_packages.add(path)
        local_edges(document, path)
        for pattern in document.get("workspace", {}).get("members", []):
            for member in sorted(path.glob(pattern)):
                local_package(member)

    def local_edges(value, base: Path) -> None:
        if not isinstance(value, dict):
            return
        for key, child in value.items():
            if key in {
                "dependencies",
                "dev-dependencies",
                "build-dependencies",
                "patch",
                "replace",
            }:
                dependency_edges(child, base)
            elif isinstance(child, dict):
                local_edges(child, base)

    def dependency_edges(value, base: Path) -> None:
        if not isinstance(value, dict):
            return
        if isinstance(value.get("path"), str):
            local_package(base / value["path"])
        for child in value.values():
            if isinstance(child, dict):
                dependency_edges(child, base)

    try:
        configs = observable_cargo_configs(env, config_graph=config_graph)
        if (
            any(name in env for name in ("RUSTY_V8_MIRROR", "RUSTY_V8_MIRROR_TAG"))
            and not (env.get("RUSTY_V8_ARCHIVE") and env.get("RUSTY_V8_SRC_BINDING_PATH"))
        ):
            raise ValueError("V8 mirror inputs have no qualified content closure")
        for name in ("RUSTY_V8_ARCHIVE", "RUSTY_V8_SRC_BINDING_PATH"):
            selected = env.get(name)
            if not selected:
                continue
            if "://" in selected:
                pin = (
                    env.get("RUSTY_V8_ARCHIVE_SHA256", "")
                    if name == "RUSTY_V8_ARCHIVE"
                    else ""
                )
                if not re.fullmatch("[0-9a-fA-F]{64}", pin):
                    raise ValueError(f"unbound remote native input: {name}")
                inputs[name] = {"url": selected, "sha256": pin.lower()}
                continue
            path = Path(selected)
            if not path.is_absolute():
                # V8 reads the archive from its own build-script directory,
                # and passes the binding path through to Rust's include!.
                # Neither resolves relative inputs from the packaging cwd.
                raise ValueError(f"unqualified relative native input: {name}")
            path = path.resolve(strict=True)
            if path.is_dir():
                digest_tree(path)
            else:
                inputs[name] = source_output_fingerprint(path)
                if inputs[name] is None:
                    raise ValueError(f"missing native input: {path}")
        if env.get("V8_FROM_SOURCE", "").lower() in {"1", "true", "yes"}:
            raise ValueError("V8 source-build tool/input closure is not available")
        if env.get("RUSTY_V8_SKIP_DOWNLOAD", "").lower() in {"1", "true", "yes"}:
            raise ValueError("V8 skip-download mode cannot prove a linked native input")
        if env.get("RUSTY_V8_SRC_BINDING_URL"):
            raise ValueError("remote binding input has no content-bound local snapshot")
        if (root / "Cargo.toml").is_file():
            local_package(root)
        for config, document in configs:
            base = config.parent.parent
            local_edges(document, base)
            for path in document.get("paths", []):
                local_package(base / path)
            for source in document.get("source", {}).values():
                for key in ("directory", "local-registry"):
                    if key in source:
                        digest_tree(base / source[key])
        if checkout_packages:
            # The ordinary checkout fingerprint omits ignored, untracked files.
            # Bind those files under each selected package, not the whole workspace.
            package_roots = [
                path for path in sorted(checkout_packages)
                if not any(parent in checkout_packages for parent in path.parents)
            ]
            git = shutil.which("git")
            if git is None:
                raise ValueError("git-not-found while listing ignored Cargo inputs")
            batch: list[str] = []
            for path in package_roots:
                batch.append(path.relative_to(root).as_posix())
                if sum(len(item) + 3 for item in batch) >= 8_000 or path == package_roots[-1]:
                    ignored = run_git_bytes(
                        git, "ignored Cargo inputs", "--literal-pathspecs", "ls-files",
                        "--others", "--ignored", "--exclude-standard", "-z", "--", *batch,
                    )
                    for entry in ignored.split(b"\0"):
                        if not entry:
                            continue
                        child = root / os.fsdecode(entry)
                        if child.resolve(strict=True) != child or not child.is_file():
                            raise ValueError(f"opaque ignored Cargo input: {child}")
                        inputs[str(child)] = source_output_fingerprint(child)
                        if inputs[str(child)] is None:
                            raise ValueError(f"missing ignored Cargo input: {child}")
                    batch.clear()
        return {"status": "ok", "inputs": inputs}
    except (OSError, ValueError, TypeError, RecursionError, subprocess.SubprocessError) as error:
        return {"status": "unavailable", "inputs": inputs, "reason": str(error)}


def resolve_command(command: str, *, env: dict[str, str] | None = None) -> str | None:
    """Use the build environment for both discovery and execution on Windows."""
    effective_env = os.environ if env is None else env
    cwd = CODEX_RS_ROOT.resolve()
    command_path = Path(command)
    if command_path.is_absolute() or "/" in command or "\\" in command:
        executable = str((cwd / command_path).resolve())
    else:
        search_directories = [
            (cwd / entry).resolve()
            for entry in effective_env.get("PATH", os.defpath).split(os.pathsep)
        ]
        if os.name == "nt":
            search_directories.insert(0, cwd)
        # Absolute candidates prevent shutil.which on Windows from inserting
        # the parent process's working directory ahead of the supplied PATH.
        executable = next(
            (
                found
                for directory in search_directories
                if (found := shutil.which(str(directory / command)))
            ),
            None,
        )
    return executable


def command_identity(
    command: str,
    *args: str,
    env: dict[str, str] | None = None,
    content_identity: dict | None = None,
    rust_tool: str | None = None,
) -> dict[str, object]:
    executable = resolve_command(command, env=env)
    if executable is None:
        return {"path": command, "status": "unavailable", "error": "tool not found"}
    probe_env = dict(os.environ if env is None else env)
    probe_env["RUSTUP_AUTO_INSTALL"] = "0"
    try:
        completed = run_owned(
            [executable, *args],
            check=True,
            cwd=CODEX_RS_ROOT,
            env=probe_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=DISCOVERY_TIMEOUT_SECONDS,
        )
    except (CleanupFailed, OSError, subprocess.SubprocessError) as error:
        return {"path": executable, "status": "unavailable", "error": str(error)}
    return {
        "path": str(Path(executable).resolve()),
        "version": completed.stdout.strip(),
        **(
            content_identity
            if content_identity is not None
            else executable_content_identity(
                executable, probe_env, resolved=True, rust_tool=rust_tool
            )
        ),
    }


def executable_content_identity(
    command, env, *, resolved=False, rust_tool=None, _seen=frozenset()
):
    executable = command if resolved else resolve_command(command, env=env)
    if executable is None or not Path(executable).is_file():
        return {"status": "unavailable", "path": command}
    path = Path(executable)
    canonical = path.resolve()
    if canonical in _seen or len(_seen) >= 16:
        return {"status": "unavailable", "path": str(canonical)}
    try:
        with path.open("rb") as handle:
            content = hashlib.file_digest(handle, "sha256").hexdigest()
        identity = {"path": str(canonical), "sha256": content}
        shim = path.with_suffix(".shim")
        if path.suffix.lower() == ".exe" and shim.is_file():
            dispatch = shim.read_bytes()
            identity["shim_sha256"] = hashlib.sha256(dispatch).hexdigest()
            fields = dict(
                re.findall(
                    r'^\s*(\w+)\s*=\s*"(.*)"\s*$',
                    dispatch.decode("utf-8-sig"),
                    re.MULTILINE,
                )
            )
            target = Path(fields.get("path", ""))
            if not target.is_absolute():
                identity["status"] = "unavailable"
                return identity
            target_identity = executable_content_identity(
                str(target), env, resolved=True,
                rust_tool=None if fields.get("args") else rust_tool,
                _seen=_seen | {canonical},
            )
            identity["shim_target"] = target_identity
            # Argument-bearing launchers can load arbitrary scripts/configs.
            # Their dispatch changes partition Cargo outputs, but opaque inputs
            # must not authorize the fingerprint-only skip path.
            if fields.get("args") or target_identity.get("status") == "unavailable":
                identity["status"] = "unavailable"
        elif rust_tool is not None:
            identify_rust_tool_payload(canonical, identity, env, rust_tool)
        elif canonical.suffix.lower() in {".bat", ".cmd", ".ps1"}:
            identity["status"] = "unavailable"
        return identity
    except (OSError, UnicodeError):
        return {"status": "unavailable", "path": str(canonical)}


def selected_tool_payload(identity: dict) -> dict:
    while True:
        target = identity.get("shim_target") or identity.get("rustup_target")
        if target is None:
            return identity
        identity = target


def identify_rust_tool_payload(path: Path, identity: dict, env: dict, tool: str) -> None:
    """Bind known Rustup proxies to their selected native toolchain on Windows."""
    probe_env = {**env, "RUSTUP_AUTO_INSTALL": "0"}
    probe_env.pop("RUSTUP_COMPLETE", None)

    def probe(executable, *args):
        completed = run_owned(
            [str(executable), *args],
            cwd=CODEX_RS_ROOT,
            env=probe_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=True,
            timeout=DISCOVERY_TIMEOUT_SECONDS,
        )
        reported = Path(completed.stdout.decode("utf-8").strip())
        if not reported.is_absolute():
            raise ValueError("probe did not report an absolute toolchain path")
        return reported.resolve(strict=True)

    try:
        name = f"{tool}.exe"
        if path.name.lower() != name:
            raise ValueError(f"opaque {tool} launcher")
        rustup = path.with_name("rustup.exe")
        if rustup.is_file() and (
            rustup.samefile(path) or sha256_file(rustup) == identity["sha256"]
        ):
            selected = probe(rustup, "which", tool)
            if selected.samefile(path) or selected.name.lower() != name:
                raise ValueError(f"Rustup did not resolve a native {tool}")
            payload = executable_content_identity(str(selected), env, resolved=True)
            identity["rustup_target"] = payload
            if payload.get("status") == "unavailable" or "shim_target" in payload:
                raise ValueError(f"Rustup {tool} payload is unavailable")
            path = selected
        else:
            payload = identity

        if tool == "cargo":
            locator = path.with_name("rustup-path.txt")
            real_cargo = path.with_name("cargo-real.exe")
            if locator.exists() or real_cargo.exists():
                if "rustup_target" in identity:
                    raise ValueError("Rustup Cargo payload has opaque dispatch")
                if locator.resolve(strict=True) != locator or (
                    real_cargo.resolve(strict=True) != real_cargo
                    or real_cargo.samefile(path)
                ):
                    raise ValueError("Cargo dispatcher siblings are not independently bound")
                with locator.open("rb") as handle:
                    locator_bytes = handle.read(131_073)
                if len(locator_bytes) > 131_072:
                    raise ValueError("Cargo dispatcher Rustup locator exceeds its limit")
                rustup = cargo_dispatch_rustup(path, real_cargo, locator_bytes, env)
                identity["dispatch_locator_sha256"] = hashlib.sha256(locator_bytes).hexdigest()
                identity["dispatch_rustup"] = source_output_fingerprint(rustup)
                identity["dispatch_cargo"] = source_output_fingerprint(real_cargo)
                if identity["dispatch_rustup"] is None or identity["dispatch_cargo"] is None:
                    raise ValueError("Cargo dispatcher payload is missing")
                identity["dispatch_rustc"] = str(probe(rustup, "which", "rustc"))
            return

        sysroot = probe(path, "--print", "sysroot")
        if (sysroot / "bin" / name).resolve(strict=True) != path:
            raise ValueError("rustc launcher is not the reported native compiler")
        # Windows installs the compiler driver and LLVM DLLs alongside rustc.
        # A toolchain can also ship DLLs and dynamically loaded backends in its
        # rustlib subtree without changing the rustc launcher or its version.
        rustlib = sysroot / "lib" / "rustlib"
        def optional_children(directory):
            try:
                return list(directory.iterdir())
            except FileNotFoundError:
                return []

        runtime = {
            item for item in (sysroot / "bin").iterdir()
            if item.suffix.lower() == ".dll"
        }
        for platform in rustlib.iterdir():
            if platform.is_dir():
                runtime.update(
                    item for item in optional_children(platform / "lib")
                    if item.suffix.lower() == ".dll"
                )
                runtime.update(optional_children(platform / "codegen-backends"))
        payload["runtime"] = [
            [item.relative_to(sysroot).as_posix(), sha256_file(item)]
            for item in sorted(runtime)
        ]
        payload["sysroot"] = str(sysroot)
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        identity.update(status="unavailable", error=str(error))


def cargo_dispatch_rustup(path: Path, real_cargo: Path, locator: bytes, env: dict) -> Path:
    """Use the locator contract in cargo_dispatch.rs, without starting Cargo."""
    line = locator.decode("utf-8-sig")
    line = line[:-2] if line.endswith("\r\n") else line.removesuffix("\n")
    if not line or any(ord(char) < 32 or 127 <= ord(char) < 160 for char in line):
        raise ValueError("invalid Cargo dispatcher Rustup locator")

    def local_absolute(candidate):
        drive = candidate.drive.removeprefix("\\\\?\\")
        return (
            candidate.is_absolute()
            and re.fullmatch("[a-zA-Z]:", drive) is not None
            and all(part != ".." and ":" not in part for part in candidate.parts[1:])
        )

    def caller_path_entries(search):
        # Match Rust's Windows env::split_paths: semicolons inside double
        # quotes are literal, and quote characters are not part of entries.
        quoted = False
        entry = []
        for char in search:
            if char == '"':
                quoted = not quoted
            elif char == ";" and not quoted:
                yield Path("".join(entry))
                entry.clear()
            else:
                entry.append(char)
        yield Path("".join(entry))

    if line == "caller-path":
        for entry in caller_path_entries(env.get("PATH", "")):
            if not local_absolute(entry):
                continue
            candidate = entry / "rustup.exe"
            try:
                candidate.lstat()
            except FileNotFoundError:
                continue
            if entry.resolve(strict=True) != path.parent:
                break
        else:
            raise ValueError("Cargo dispatcher Rustup is absent on the caller's PATH")
    else:
        candidate = Path(line)
        if not local_absolute(candidate) or candidate.name.lower() != "rustup.exe":
            raise ValueError("Cargo dispatcher Rustup locator must name a local rustup.exe")
    rustup = candidate.resolve(strict=True)
    if (
        not local_absolute(rustup)
        or rustup.parent == path.parent
        or rustup.name.lower() != "rustup.exe"
        or rustup.samefile(path)
        or rustup.samefile(real_cargo)
    ):
        raise ValueError("Cargo dispatcher Rustup path is recursive or opaque")
    return rustup


def files_fingerprint(paths: tuple[Path, ...]) -> dict[str, object]:
    return {
        (
            str(path.relative_to(REPO_ROOT))
            if path.is_relative_to(REPO_ROOT)
            else str(path)
        ): source_output_fingerprint(path)
        for path in paths
        if path.is_file()
    }


def source_build_stamp_source_matches(
    stamp: dict, *, source: dict | None = None
) -> bool:
    source = source if source is not None else source_tree_fingerprint()
    return source.get("status") == "ok" and stamp.get("source") == source


def source_tree_fingerprint() -> dict[str, str]:
    git = shutil.which("git")
    if git is None:
        return {"status": "unavailable", "reason": "git-not-found"}

    try:
        head = (
            run_git_bytes(git, "rev-parse HEAD", "rev-parse", "HEAD")
            .decode("utf-8", "surrogateescape")
            .strip()
        )
        tracked_names = run_git_bytes(
            git, "list tracked Cargo sources", "ls-files", "--cached", "-z", "--", "."
        )
        untracked_names = run_git_bytes(
            git, "list untracked Cargo sources", "ls-files", "--others",
            "--exclude-standard", "-z", "--", "."
        )
        # Git display diffs do not bind raw worktree bytes: for example,
        # filters or checkout links can hide their changes. Hash ordinary
        # files and decline reuse on links, including linked ancestors.
        names = sorted(
            set(tracked_names.split(b"\0")) | set(untracked_names.split(b"\0"))
        )
        root = CODEX_RS_ROOT.resolve(strict=True)
        worktree = hashlib.sha256()
        observed_dirs = {root}
        for name in names:
            if not name:
                continue
            path = root / name.decode("utf-8", "surrogateescape")
            for parent in reversed(path.parents):
                if parent.is_relative_to(root) and parent not in observed_dirs:
                    try:
                        info = parent.lstat()
                    except (FileNotFoundError, NotADirectoryError):
                        break
                    if getattr(info, "st_reparse_tag", 0) or not stat.S_ISDIR(info.st_mode):
                        raise ValueError(f"opaque Cargo source directory: {parent}")
                    observed_dirs.add(parent)
            worktree.update(len(name).to_bytes(8, "big"))
            worktree.update(name)
            try:
                info = path.lstat()
            except (FileNotFoundError, NotADirectoryError):
                # A missing tracked file can represent a worktree deletion.
                worktree.update(b"missing\0")
                continue
            if getattr(info, "st_reparse_tag", 0) or not stat.S_ISREG(info.st_mode):
                raise ValueError(f"opaque Cargo source path: {path}")
            worktree.update(b"file\0" + (info.st_mode & 0o111).to_bytes(1, "big"))
            with path.open("rb") as source:
                worktree.update(hashlib.file_digest(source, "sha256").digest())
    except (ValueError, SourceGitError) as error:
        return {"status": "unavailable", "reason": str(error)}
    except (OSError, subprocess.SubprocessError) as error:
        return {"status": "unavailable", "reason": "unreadable-source", "detail": str(error)}

    return {
        "status": "ok",
        "git_head": head,
        "working_tree_sha256": worktree.hexdigest(),
    }


def source_git_environment() -> dict[str, str]:
    """Use the selected package checkout for every source identity read."""
    env = os.environ.copy()
    for key in (
        "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR",
        "GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS",
    ):
        env.pop(key, None)
    return env


class SourceGitError(OSError):
    """A Git source probe failed without producing usable evidence."""


def run_git_bytes(git: str, phase: str, *args: str) -> bytes:
    # Successful stdout can contain a full NUL-delimited file list. Keep it
    # separate from stderr and retain only the diagnostic tail on failure.
    with tempfile.TemporaryFile() as stderr:
        try:
            completed = run_owned(
                [git, *args],
                cwd=CODEX_RS_ROOT,
                env=source_git_environment(),
                stdout=subprocess.PIPE,
                stderr=stderr,
                check=True,
                timeout=DISCOVERY_TIMEOUT_SECONDS,
            )
        except (OSError, subprocess.SubprocessError) as error:
            if isinstance(error, subprocess.CalledProcessError):
                cause = f"exit code {error.returncode}"
            elif isinstance(error, subprocess.TimeoutExpired):
                cause = f"timed out after {error.timeout}s"
            else:
                cause = str(error)
            size = stderr.seek(0, os.SEEK_END)
            stderr.seek(max(0, size - SOURCE_GIT_STDERR_BYTES))
            tail = stderr.read(SOURCE_GIT_STDERR_BYTES).decode("utf-8", "replace").strip()
            if tail:
                prefix = "…" if size > SOURCE_GIT_STDERR_BYTES else ""
                cause += f": {prefix}{tail}"
            raise SourceGitError(f"Git {phase}: {cause}") from error
        return completed.stdout


def source_output_fingerprints(outputs: SourceBuildOutputs) -> dict[str, dict | None]:
    return {
        "entrypoint_bin": source_output_fingerprint(outputs.entrypoint_bin),
        "code_mode_host_bin": source_output_fingerprint(outputs.code_mode_host_bin),
    }


def source_output_fingerprint(path: Path | None) -> dict | None:
    if path is None or not path.is_file():
        return None
    stat = path.stat()
    return {
        "path": str(path),
        "size": stat.st_size,
        "sha256": sha256_file(path),
    }


def source_outputs_match_fingerprints(
    outputs: SourceBuildOutputs, fingerprints: object
) -> bool:
    if not isinstance(fingerprints, dict):
        return False
    return all(
        source_output_matches_fingerprint(path, fingerprints.get(key))
        for key, path in {
            "entrypoint_bin": outputs.entrypoint_bin,
            "code_mode_host_bin": outputs.code_mode_host_bin,
        }.items()
    )


def source_output_matches_fingerprint(path: Path | None, fingerprint: object) -> bool:
    if path is None:
        return fingerprint is None
    if not isinstance(fingerprint, dict) or not path.is_file():
        return False
    stat = path.stat()
    if any(
        fingerprint.get(key) != value
        for key, value in {
            "path": str(path),
            "size": stat.st_size,
        }.items()
    ):
        return False
    return fingerprint == source_output_fingerprint(path)
