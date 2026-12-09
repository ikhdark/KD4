"""Capture Cargo working-directory, toolchain, configuration, and compiler identity."""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tomllib
from typing import Mapping
from typing import Sequence

from scripts.common.process_owner import check_operation, run_owned
from scripts.build.rust_tool_env import cargo_package_specs

from .cargo_command import (
    _cargo_invocation_index,
    _cargo_profile_options,
    _cargo_subcommand_index,
    _cargo_working_directory,
)
from .paths import (
    _checked_cargo_lanes_path,
    cargo_lanes_root,
    CargoLanesRootValidationError,
    REPO_ROOT,
)
from .source_tree import SOURCE_TREE_FILES


RUST_MIN_STACK_BYTES = "8388608"


def cargo_lane_native_output_path(
    target_dir: Path, command: Sequence[str], build_context: Mapping[str, object] | None = None,
) -> Path:
    """Representative longest MSVC assembler output, including cross-target layout."""
    context = build_context or cargo_build_context(REPO_ROOT, command, os.environ)
    options = list(context.get("options", []))
    profile = "debug"
    for index, option in enumerate(options[:-1]):
        if option == "--profile":
            selected = options[index + 1]
            profile = {"dev": "debug", "test": "debug", "bench": "release"}.get(selected, selected)
    targets = context.get("effectiveTargets")
    if "effectiveTargets" not in context:  # Older caller-provided contexts.
        targets = [options[i + 1] for i, option in enumerate(options[:-1]) if option == "--target"]
        if not targets and (target := context.get("environment", {}).get("CARGO_BUILD_TARGET")):
            targets = [target]
        if not targets and context.get("configs"):
            targets = None
    if targets is None:
        raise CargoLanesRootValidationError("cannot resolve the effective Cargo build.target for native output path budgeting")
    prefixes = [target_dir / profile]  # Build scripts and other host tools.
    for target in targets:
        if target == "host-tuple":
            target = context.get("hostTarget")
        if not target:
            raise CargoLanesRootValidationError("cannot resolve Cargo's host target for native output path budgeting")
        name = Path(target).stem if target.endswith(".json") else target
        if name in {"", ".", ".."} or any(ch in name for ch in "/\\:"):
            raise CargoLanesRootValidationError(f"cannot budget native output path for Cargo target {target!r}")
        prefixes.append(target_dir / name / profile)
    suffix = Path("build") / ("blake3-" + "f" * 16) / "out" / (
        "f" * 16 + "-blake3_sse41_x86-64_windows_msvc.o"
    )
    return max((prefix / suffix for prefix in prefixes), key=lambda path: len(str(path).encode("utf-16-le")))


def cargo_needs_native_output_preflight(command: Sequence[str]) -> bool:
    """Skip assembler budgeting only when Cargo is known not to compile."""
    cargo = _cargo_invocation_index(command)
    if cargo is None:
        return True
    relative = _cargo_subcommand_index(command[cargo:])
    index = None if relative is None else cargo + relative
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
    if not cargo_needs_native_output_preflight(command):
        return root
    output = cargo_lane_native_output_path(root / (base_lane + "-65"), command, build_context)
    if len(str(output).encode("utf-16-le")) // 2 >= 260:
        raise CargoLanesRootValidationError(
            f"native assembler output path exceeds the Windows 259 UTF-16-unit budget: {output}; "
            "use a shorter --lanes-root/-LanesRoot and lane name; the lane owner initializes its ownership marker"
        )
    return root


def _guard_cargo_checkout_cwd(command: Sequence[str], repo_root: Path) -> None:
    """Reject the common wrong-root invocation before waiting for a build lane.

    Do not relocate the command: relative arguments and Cargo configuration must
    keep their caller-selected meaning. Plugins and explicit path overrides stay
    under Cargo's control rather than emulating their argument parsers here.
    """
    if (command and Path(command[0]).stem.lower() == "rustup"
            and list(command[1:3]) == ["run", "--install"]):
        raise ValueError("rustup run requires an installed toolchain; --install is forbidden")
    if not command or Path(command[0]).stem.lower() != "cargo":
        return
    index = _cargo_subcommand_index(command)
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


def _config_stamp(info: os.stat_result) -> tuple[int, ...]:
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _windows_config_change_time(fd: int) -> int:
    # Python's Windows st_ctime_ns is creation time, not the NTFS change
    # timestamp. Read the latter from the descriptor to detect rewrites even
    # when an editor restores the original contents and modification time.
    import ctypes
    from ctypes import wintypes
    import msvcrt

    class FileBasicInfo(ctypes.Structure):
        _fields_ = [(name, ctypes.c_longlong) for name in ("created", "accessed", "written", "changed")]
        _fields_.append(("attributes", wintypes.DWORD))

    query = ctypes.WinDLL("kernel32", use_last_error=True).GetFileInformationByHandleEx
    query.argtypes = (wintypes.HANDLE, ctypes.c_int, wintypes.LPVOID, wintypes.DWORD)
    query.restype = wintypes.BOOL
    info = FileBasicInfo()
    if not query(msvcrt.get_osfhandle(fd), 0, ctypes.byref(info), ctypes.sizeof(info)):
        raise ctypes.WinError(ctypes.get_last_error())
    return info.changed


def _read_cargo_config(path: Path) -> tuple[bytes, tuple[int, ...]]:
    path_info = path.stat()
    before = _config_stamp(path_info)
    if not stat.S_ISREG(path_info.st_mode):
        raise ValueError(f"Cargo configuration is not a regular file: {path}")
    with path.open("rb") as stream:
        fd = stream.fileno()
        opened = os.fstat(fd)
        opened_stamp = _config_stamp(opened)
        change_time = _windows_config_change_time(fd)
        data = stream.read()
        if (opened.st_ino and path_info.st_ino and not os.path.samestat(opened, path_info)
                or opened_stamp != _config_stamp(os.fstat(fd))
                or before != _config_stamp(path.stat())
                or change_time != _windows_config_change_time(fd)):
            raise RuntimeError(f"Cargo configuration changed during capture: {path}")
    return data, (*before, change_time)


def _merge_config_target(lower, upper):
    # Cargo merges arrays in ascending precedence and replaces scalars.
    # Different types (and unresolved include/parse results) do not give a
    # provable directory layout.
    if upper is _MISSING_TARGET:
        return lower
    if lower is _MISSING_TARGET:
        return upper
    if isinstance(lower, list) and isinstance(upper, list):
        return lower + upper
    if isinstance(lower, str) and isinstance(upper, str):
        return upper
    return None


_MISSING_TARGET = object()


def cargo_build_context(
    repo_root: Path, command: Sequence[str], env: Mapping[str, str], *,
    cwd: Path | None = None,
    config_observation: dict[Path, tuple[str, tuple[int, ...]]] | None = None,
) -> dict[str, object]:
    """Rank recorded build settings, never replace Cargo's freshness checks."""
    settings = {
        key: value
        for key, value in env.items()
        if key
        in {
            "RUSTC",
            "RUSTC_BOOTSTRAP",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
            "RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_BUILD_RUSTC",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_INCREMENTAL",
            "CARGO_BUILD_TARGET",
            "CARGO_HOME",
            "RUSTUP_HOME",
        }
        or key.startswith("CARGO_PROFILE_")
        or (key.startswith("CARGO_TARGET_") and key.endswith(("_LINKER", "_RUSTFLAGS")))
    }
    tools = {}
    for name in ("cargo", "rustc"):
        selected = (
            command[0]
            if name == "cargo" and command and Path(command[0]).stem.lower() == "cargo"
            else env.get(name.upper(), name)
        )
        path = shutil.which(selected, path=env.get("PATH"))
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
    configuration_gaps = []
    wrapper_keys = {"rustc-wrapper": "RUSTC_WRAPPER",
                    "rustc-workspace-wrapper": "RUSTC_WORKSPACE_WRAPPER"}
    for key in wrapper_keys.values():
        # Presence matters: an empty dedicated variable disables the wrapper
        # even when Cargo configuration (including --config) selects one.
        effective = key if key in env else f"CARGO_BUILD_{key}"
        if env.get(effective):
            configuration_gaps.append(f'{effective}: wrapper executable closure is not authenticated; Cargo must run')

    def inspect_config(data, label, *, path=None, observe=False):
        try:
            document = tomllib.loads(data.decode("utf-8"))
        except (ValueError, UnicodeError) as error:
            configuration_gaps.append(f"{label}: cannot authenticate Cargo configuration: {error}")
            return None
        included_target = _MISSING_TARGET
        if "include" in document:
            # Read the repository-owned includes Cargo reads, in the same order.
            # Unrecognized include graphs still have no proven output layout.
            known = {
                "../../scripts/build/cargo-config.toml": ("scripts/build/cargo-config.toml", False),
                "../rust-settings/cargo-config.toml": ("codex-rs/rust-settings/cargo-config.toml", False),
                "cargo-vendor.local.toml": ("codex-rs/.cargo/cargo-vendor.local.toml", True),
            }
            entries = document["include"]
            if (path != repo_root / "codex-rs/.cargo/config.toml"
                    or not isinstance(entries, list)):
                entries = None
            for entry in entries or ():
                if (not isinstance(entry, dict) or not isinstance(entry.get("path"), str)
                        or entry.keys() - {"path", "optional"}
                        or type(entry.get("optional", False)) is not bool
                        or (spec := known.get(entry["path"])) is None
                        or entry.get("optional", False) != spec[1]):
                    entries = None
                    break
                relative, optional = spec
                include = repo_root / relative
                if optional and include.exists():
                    # The included mirror can select another source tree. Do not
                    # use the configuration digest alone as reuse authority.
                    configuration_gaps.append(f"{relative}: local vendor source is not closure authenticated")
                if (include.resolve() != include.absolute()
                        or any(parent.is_symlink() or parent.is_junction()
                               for parent in (include, *include.parents))):
                    entries = None
                    break
                try:
                    value = capture_config(include, relative, cargo_config=True, observe=observe)
                except FileNotFoundError:
                    if not optional:
                        entries = None
                        break
                    # Observe absence so a later appearance invalidates the
                    # configuration observed at launch and settlement.
                    if observe and config_observation is not None:
                        config_observation[include.absolute()] = ("", ())
                    configs[relative] = None
                    value = _MISSING_TARGET
                included_target = _merge_config_target(included_target, value)
            if entries is None:
                configuration_gaps.append(f"{label}: included Cargo configuration is not closure authenticated")
                included_target = None
        # Config patches can select local crates not named by any captured
        # manifest. A local-looking Cargo.lock does not authenticate their bytes.
        if any(key in document for key in ("patch", "replace", "paths")):
            configuration_gaps.append(f"{label}: Cargo dependency overrides are not closure authenticated")
        configured_env = document.get("env", {})
        # These literal process counts cannot select a tool or an input path.
        # Their configured values are covered by the Cargo config digest and
        # inherited overrides by the execution environment digest. Leave all
        # other env forms (including force/relative tables) and unstable
        # configuration on the existing unauthenticated path.
        authenticated_counts = {"RUST_TEST_THREADS", "PYTHON_CPU_COUNT"}
        if ("unstable" in document or not isinstance(configured_env, dict)
                or any(key not in authenticated_counts or not isinstance(value, str)
                       or re.fullmatch(r"[1-9][0-9]*", value) is None
                       for key, value in configured_env.items())):
            configuration_gaps.append(f"{label}: Cargo env/unstable inputs are not closure authenticated")
        targets = document.get("target", {})
        if isinstance(targets, dict) and any(
            isinstance(config, dict) and (config.get("linker") or config.get("rustflags"))
            for config in targets.values()
        ):
            configuration_gaps.append(f"{label}: target linker/flags may refer to external inputs")
        build = document.get("build")
        if isinstance(build, dict) and (build.get("rustflags") or _external_target(build.get("target"))):
            configuration_gaps.append(f"{label}: flags or custom target may refer to external inputs")
        if isinstance(build, dict) and any(
            env_key not in env and build.get(config_key)
            for config_key, env_key in wrapper_keys.items()
        ):
            configuration_gaps.append(f'{label}: configured wrapper executable closure is not authenticated')
        if (isinstance(build, dict) and "rustc" in build
                and not (env.get("RUSTC") or env.get("CARGO_BUILD_RUSTC"))):
            configuration_gaps.append(f"{label}: Cargo-configured compiler identity is not authenticated")
        target = build.get("target", _MISSING_TARGET) if isinstance(build, dict) else _MISSING_TARGET
        if (target is _MISSING_TARGET or isinstance(target, str)
                or isinstance(target, list) and all(isinstance(item, str) for item in target)):
            return _merge_config_target(included_target, target)
        return None

    def capture_config(path, label, *, cargo_config=False, observe=False):
        data, stamp = _read_cargo_config(path)
        digest = configs[label] = hashlib.sha256(data).hexdigest()
        if observe and config_observation is not None:
            config_observation[Path(os.path.abspath(path))] = (digest, stamp)
        if cargo_config or path.name in ("config", "config.toml"):
            return inspect_config(data, label, path=path, observe=observe)
        return _MISSING_TARGET
    for name in (
        "rust-toolchain",
        "rust-toolchain.toml",
        "codex-rs/rust-toolchain.toml",
        ".cargo/config.toml",
        "codex-rs/.cargo/config.toml",
        "codex-rs/rust-settings/cargo-config.toml",  # Historical snapshots.
        "scripts/build/cargo-config.toml",  # Included by current KD4.
    ):
        path = repo_root / name
        if path.is_file():
            capture_config(path, name)
    options = []
    config_overrides = []
    working_dir = _cargo_working_directory(command, cwd)
    selected_manifest = None
    start = _cargo_invocation_index(command)
    cargo = command[start:] if start is not None else ()
    cargo_index = _cargo_subcommand_index(cargo) if cargo else None
    nextest = cargo_index is not None and cargo[cargo_index] == "nextest"
    options.extend(_cargo_profile_options(command))
    explicit_targets = []
    tokens = iter(cargo[1:])
    for token in tokens:
        if token == "--":
            break
        if token in ("--color", "-C", "-Z", "--target-dir", "--package", "-p",
                     "--bin", "--example", "--test", "--bench", "--jobs", "-j", "--exclude"):
            next(tokens, "")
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
            value = next(tokens, "")
            options.extend(["--features" if token == "-F" else token, value])
            if token == "--target":
                explicit_targets.append(value)
        elif token.startswith(("--target=", "--features=")):
            option, value = token.split("=", 1)
            options.extend([option, value])
            if option == "--target":
                explicit_targets.append(value)
        elif token in (
            "--all-features",
            "--no-default-features",
        ) or token.startswith("+"):
            options.append(token)
    root = repo_root.resolve()

    def context_path(path: Path) -> str:
        resolved = path.resolve()
        return resolved.relative_to(root).as_posix() if resolved.is_relative_to(root) else str(resolved)

    if selected_manifest is not None:
        manifest = (working_dir / selected_manifest).resolve()
    else:
        manifest = next((directory / "Cargo.toml" for directory in (working_dir, *working_dir.parents)
                         if (directory / "Cargo.toml").is_file()), None)
    # Cargo discovers configuration from its invocation directory, not the
    # selected manifest's directory. Preserve that distinction for relocation.
    def discover_directory(directory):
        selected = _MISSING_TARGET
        found = False
        for name in ("config", "config.toml"):
            path = directory / name
            try:
                if not stat.S_ISREG(path.stat().st_mode):
                    continue
            except (FileNotFoundError, NotADirectoryError):
                continue
            value = capture_config(path, context_path(path), observe=True)
            if not found:  # Cargo prefers the extensionless file when both exist.
                selected = value
                found = True
        return selected

    local_targets = []
    for directory in (working_dir, *working_dir.parents):
        local_targets.append(discover_directory(directory / ".cargo"))
        for name in SOURCE_TREE_FILES:
            path = directory / name
            if path.is_file():
                capture_config(path, context_path(path), observe=True)
    home = Path(env.get("CARGO_HOME") or str(Path(env.get("HOME") or env.get("USERPROFILE") or Path.home()) / ".cargo"))
    configured = discover_directory(working_dir / home)
    for value in reversed(local_targets):
        configured = _merge_config_target(configured, value)

    cli_configured = _MISSING_TARGET
    for value in config_overrides:
        options.extend(["--config", value])
        if "=" not in value:
            path = working_dir / value
            # A missing/unreadable file still fails in Cargo; never claim it
            # matches a previously recorded readable configuration.
            try:
                target = capture_config(path, context_path(path), cargo_config=True, observe=True)
            except OSError:
                configs[context_path(path)] = None
                configuration_gaps.append(f"{path}: Cargo config override unavailable")
                target = None
        else:
            target = inspect_config(value.encode("utf-8"), "Cargo --config override")
        cli_configured = _merge_config_target(cli_configured, target)

    # Explicit --target entries replace Cargo's entire configured selection.
    # A CLI configuration target has higher precedence than its env equivalent.
    env_target = env.get("CARGO_BUILD_TARGET")
    if explicit_targets:
        effective = explicit_targets
    elif cli_configured is _MISSING_TARGET:
        effective = env_target if env_target is not None else configured
    elif isinstance(cli_configured, str) or env_target is not None:
        effective = cli_configured
    else:
        effective = _merge_config_target(configured, cli_configured)
    return {
        "version": 6,
        "sourceRoot": os.path.normcase(os.path.abspath(repo_root)),
        "workingDirectory": context_path(working_dir),
        "selectedManifest": context_path(manifest) if manifest is not None else None,
        "environment": settings,
        "tools": tools,
        "configs": configs,
        "reuseGaps": list(dict.fromkeys(configuration_gaps)),
        "packages": sorted(cargo_package_specs(command)),
        "options": options,
        "effectiveTargets": ([] if effective is _MISSING_TARGET else
                             [effective] if isinstance(effective, str) else effective),
    }


class CargoConfigurationChanged(RuntimeError):
    """Effective Cargo configuration no longer matches the admitted read."""

    def __init__(self, paths: Sequence[str], phase: str):
        self.paths = tuple(paths)
        super().__init__(f"Cargo configuration changed {phase}: {', '.join(paths)}")


def _require_same_cargo_configuration(
    repo_root: Path, command: Sequence[str], env: Mapping[str, str],
    snapshot: Mapping[Path, tuple[str, tuple[int, ...]]], *,
    phase: str, cwd: Path | None = None,
) -> None:
    current = {}
    cargo_build_context(repo_root, command, env, cwd=cwd, config_observation=current)
    changed = sorted(str(path) for path in snapshot.keys() | current.keys()
                     if snapshot.get(path) != current.get(path))
    if changed:
        raise CargoConfigurationChanged(changed, phase)


def _rustup_active_toolchain(env: Mapping[str, str], cwd: Path, command: Sequence[str]) -> str | None:
    if len(command) > 1 and command[1].startswith("+"):
        return command[1][1:]
    if env.get("RUSTUP_TOOLCHAIN"):
        return env["RUSTUP_TOOLCHAIN"]
    try:
        result = run_owned(["rustup", "show", "active-toolchain"], cwd=cwd,
                           env=dict(env), capture_output=True, text=True, timeout=15, check=False)
    except (OSError, subprocess.SubprocessError):
        check_operation()
        return None
    selected = result.stdout.split()
    return selected[0] if result.returncode == 0 and selected else None


def _relocated_cargo_env(env: Mapping[str, str], original_cwd: Path,
                         toolchain: str | None) -> dict[str, str]:
    relocated = dict(env)
    for key in ("CARGO_HOME", "RUSTUP_HOME", "HOME", "USERPROFILE"):
        if relocated.get(key) and not Path(relocated[key]).is_absolute():
            relocated[key] = str((original_cwd / relocated[key]).resolve())
    if toolchain:
        relocated["RUSTUP_TOOLCHAIN"] = toolchain
    return relocated


def _rustc_identity(env: Mapping[str, str], cwd: Path, command: Sequence[str] = ()) -> str | None:
    """`rustc -vV` as rustup resolves it from the build cwd (toolchain files)."""
    compiler = env.get("RUSTC") or env.get("CARGO_BUILD_RUSTC")
    selector = command[1] if len(command) > 1 and command[1].startswith("+") else None
    if (len(command) > 3 and Path(command[0]).stem.lower() == "rustup"
            and command[1] == "run"):
        selector = "+" + command[3 if command[2] == "--install" else 2]
    query = [compiler or "rustc", "-vV"]
    if selector and not compiler:
        query = ["rustup", "run", selector[1:], "rustc", "-vV"]
    try:
        completed = run_owned(
            query, cwd=cwd, env=dict(env),
            capture_output=True, text=True, timeout=60, check=False,
        )
    except (OSError, subprocess.SubprocessError):
        check_operation()
        return None
    return completed.stdout.strip() if completed.returncode == 0 else None


def _external_target(value):
    if isinstance(value, list):
        return any(_external_target(item) for item in value)
    return isinstance(value, str) and any(ch in value for ch in (".", "/", "\\", ":"))


def _check_cargo_toolchain(command: Sequence[str], executable: str, env: Mapping[str, str]) -> None:
    """Fail before admission if the selected Cargo toolchain cannot start."""
    selector = list(command[1:2]) if len(command) > 1 and command[1].startswith("+") else []
    # local_rust_env disables rustup auto-installation. This probe only runs
    # on build misses; published bundles do not need a lane or another probe.
    try:
        result = run_owned([executable, *selector, "--version"], env=env, timeout=15,
                           capture_output=True, text=True, errors="replace")
    except subprocess.TimeoutExpired as error:
        raise ValueError(f"Cargo toolchain preflight timed out: {executable}") from error
    if result.returncode:
        detail = (result.stderr or result.stdout).strip()
        raise ValueError(f"Cargo toolchain unavailable (exit {result.returncode}): {detail}")
