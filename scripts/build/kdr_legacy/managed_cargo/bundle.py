"""Freeze compiler outputs, verify provenance, and look up reusable bundles."""

from __future__ import annotations

from contextlib import contextmanager
from contextlib import ExitStack
import functools
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import sys
import threading
import time
from typing import Callable
from typing import Iterator
from typing import Mapping
from typing import Sequence

from scripts.common.process_owner import check_operation, OperationDeadlineExceeded
from scripts.common.atomic_json import write_json_atomic
from scripts.build.rust_tool_env import local_rust_env

from .build_context import (
    _external_target,
    _require_same_cargo_configuration,
    _rustc_identity,
    _rustup_active_toolchain,
    cargo_build_context,
    RUST_MIN_STACK_BYTES,
)
from .cargo_command import _cargo_subcommand_index
from .locking import (
    _release_binary_file_lock,
    _try_acquire_binary_file_lock,
)
from .paths import (
    _observation_is_indirect,
    remove_tree_allow_readonly,
    source_root_identity,
)
from .source_tree import (
    _require_captured_manifest,
    _source_manifest,
    source_mirrors_root,
    SOURCE_TREE_DIRS,
    source_tree_manifest,
    SOURCE_TREE_SKIP_DIRS,
)


BUNDLE_RECEIPT_NAME = "build-receipt.json"
ARTIFACT_RECEIPT_NAME = "artifact-receipt.json"
BUNDLE_RECEIPT_VERSION = 1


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


@contextmanager
def _follow_cargo_messages(path: Path) -> Iterator[None]:
    """Observe the owned child spool while preserving it for receipt parsing."""
    done = threading.Event()
    errors: list[Exception] = []

    def follow() -> None:
        frame = bytearray()
        terminal = False
        try:
            with path.open("rb") as stream:
                while True:
                    # Read after observing settlement so we drain any bytes
                    # written between the previous EOF and the exit event.
                    settled = done.is_set()
                    if terminal:
                        return
                    else:
                        data = stream.readline(64 * 1024)
                        if data:
                            frame.extend(data)
                            if data.endswith(b"\n"):
                                try:
                                    message = json.loads(frame) if frame.startswith(b"{") else None
                                except (ValueError, UnicodeError):
                                    message = None
                                frame.clear()
                                if isinstance(message, dict):
                                    terminal = message.get("reason") == "build-finished"
                                    if message.get("reason") == "compiler-message":
                                        rendered = (message.get("message") or {}).get("rendered")
                                        if rendered:
                                            sys.stderr.write(rendered)
                                            sys.stderr.flush()
                            continue
                    if settled:
                        return
                    done.wait(0.025)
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
            if sys.exception() is None:
                raise RuntimeError(f"could not relay Cargo output: {errors[0]}") from errors[0]
            print(f"warning: could not relay Cargo output: {errors[0]}", file=sys.stderr)


def _cargo_executables(
    messages: Path, freshness: dict[str, object] | None = None,
    *, link_crates: Sequence[str] = (), link_artifacts: list[dict[str, object]] | None = None,
    require_completed_build: bool = False, detailed_units: bool = False,
    errors: list[dict[str, object]] | None = None, render_diagnostics: bool = False,
) -> list[Path]:
    executables: dict[str, Path] = {}
    completed_build = False
    with messages.open(encoding="utf-8", errors="replace") as stream:
        for line in stream:
            if not line.startswith("{"):
                continue
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("reason") == "build-finished":
                completed_build = message.get("success") is True
            if message.get("reason") == "compiler-message":
                diagnostic = message.get("message") or {}
                if render_diagnostics and diagnostic.get("rendered"):
                    sys.stderr.write(diagnostic["rendered"])
                if errors is not None and diagnostic.get("level") == "error":
                    target = message.get("target") or {}
                    errors.append({
                        "packageId": message.get("package_id"), "manifestPath": message.get("manifest_path"),
                        "target": target.get("name"), "targetKind": target.get("kind"),
                        "code": (diagnostic.get("code") or {}).get("code"),
                        "message": diagnostic.get("message"),
                        "primarySpans": [
                            {"file": span.get("file_name"), "line": span.get("line_start")}
                            for span in diagnostic.get("spans", []) if span.get("is_primary")
                        ],
                    })
            if message.get("reason") == "compiler-artifact":
                if freshness is not None:
                    freshness["status"] = "observed"
                    freshness.setdefault("artifacts", []).append({
                        "packageId": message.get("package_id"),
                        "target": message.get("target"),
                        "profile": message.get("profile"),
                        "features": message.get("features"),
                        "fresh": message.get("fresh"),
                        "cause": "not reported by Cargo compiler-artifact messages",
                    })
                    if detailed_units:
                        freshness["artifacts"][-1].update(
                            manifestPath=message.get("manifest_path"),
                            filenames=message.get("filenames"),
                        )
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
    if require_completed_build and not completed_build:
        raise ValueError("Cargo did not report a completed build; no bundle was frozen")
    return list(executables.values())


FROZEN_SOURCE_REBUILDS = 2
SOURCE_DRIFT_PATH_LIMIT = 32
# Cargo and rustup read these wherever they sit; a change can alter resolution
# or the toolchain without appearing in any unit's dep-info.
CARGO_CONTROL_FILES = frozenset({
    "cargo.toml", "cargo.lock", "rust-toolchain", "rust-toolchain.toml", "clippy.toml", ".clippy.toml",
})


class CompiledInputsChanged(RuntimeError):
    """A finished in-place build whose own inputs moved under it; build again."""

    def __init__(self, paths: Sequence[str], basis: str, cargo_ms: object) -> None:
        self.paths, self.basis, self.cargo_ms = list(paths), basis, cargo_ms
        super().__init__(f"compiled inputs changed during the build: {_path_preview(paths)}")


def _path_preview(paths: Sequence[str], limit: int = 6) -> str:
    more = len(paths) - limit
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
    root: Path, changed: Sequence[str], messages: Path, executables: Sequence[Path],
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
        prerequisites = (None if executable.parent.name == "deps"
                         else _dep_info_prerequisites(executable.with_suffix(".d"), executable))
        if prerequisites is None:
            return list(changed), f"no transitive Cargo dep-info for {executable.name}"
        inputs |= prerequisites
    finished = False
    try:
        with messages.open(encoding="utf-8", errors="replace") as stream:
            for line in stream:
                if not line.startswith("{"):
                    continue
                try:
                    message = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(message, dict):
                    continue
                if message.get("reason") == "build-finished":
                    finished = message.get("success") is True
                    break
                manifest_path = message.get("manifest_path")
                if message.get("reason") == "compiler-artifact" and isinstance(manifest_path, str) and manifest_path:
                    inputs.add(os.path.normcase(os.path.abspath(os.path.dirname(manifest_path))))
    except OSError:
        return list(changed), "Cargo's artifact messages are unreadable"
    if not finished:
        return list(changed), "Cargo did not report a finished build"
    base = os.path.normcase(os.path.abspath(root))
    compiled = []
    for relative in changed:
        parts = relative.split("/")
        if parts[-1].casefold() in CARGO_CONTROL_FILES or ".cargo" in parts[:-1]:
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


def rebuild_for_changed_inputs(run: Callable[..., int]) -> Callable[..., int]:
    """Build again, from a fresh capture, when a finished build's inputs moved."""
    @functools.wraps(run)
    def wrapper(**options: object) -> int:
        rebuilds: list[dict[str, object]] = []
        while True:
            try:
                return run(**options, source_rebuilds=tuple(rebuilds))
            except CompiledInputsChanged as drift:
                rebuilds.append({
                    "changedInputs": drift.paths[:SOURCE_DRIFT_PATH_LIMIT],
                    "changedInputCount": len(drift.paths),
                    "basis": drift.basis,
                    "discardedCargoMs": drift.cargo_ms,
                })
                print(
                    f"Build advisory: {len(drift.paths)} compiled input(s) changed during the build "
                    f"({_path_preview(drift.paths)}); no bundle was frozen from it. Building again from "
                    f"the current source (rebuild {len(rebuilds)} of {FROZEN_SOURCE_REBUILDS}).",
                    file=sys.stderr,
                )
    return wrapper


def _checked_chunks(stream) -> Iterator[bytes]:
    while True:
        check_operation()
        chunk = stream.read(1 << 20)
        if not chunk:
            return
        yield chunk


def _file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in _checked_chunks(stream):
            digest.update(chunk)
    return digest.hexdigest()


def freeze_bundle(
    bundle_dir: Path, executables: Sequence[Path], *, compress_owned: bool = False
) -> list[dict[str, object]]:
    """Copy built executables into a new read-only bundle while the lane is held."""
    with freeze_bundle_publication(bundle_dir, executables, compress_owned=compress_owned) as frozen:
        return frozen


@contextmanager
def freeze_bundle_publication(
    bundle_dir: Path, executables: Sequence[Path], *, compress_owned: bool = False
) -> Iterator[list[dict[str, object]]]:
    """Own a new destination through copying and the caller's required receipt write."""
    if compress_owned:
        from rolloutdetect.benchmark_retention import (
            FILE_ATTRIBUTE_COMPRESSED, MIN_COMPRESS_FILE_BYTES, _compress_file, _file_identity,
        )
    check_operation()
    bundle_dir.mkdir(parents=True, exist_ok=False)
    frozen = []
    try:
        for source in executables:
            destination = bundle_dir / source.name
            if destination.exists():
                raise ValueError(f"bundle artifact name collision: {source.name}")
            with source.open("rb") as src, destination.open("wb") as dst:
                for chunk in _checked_chunks(src):
                    dst.write(chunk)
            info = destination.stat()
            digest = _file_sha256(destination)
            if (compress_owned and info.st_size >= MIN_COMPRESS_FILE_BYTES
                    and not info.st_file_attributes & FILE_ATTRIBUTE_COMPRESSED):
                try:
                    _compress_file(destination, _file_identity(info), expected_sha=digest)
                except OSError as error:
                    if _file_sha256(destination) != digest:
                        raise RuntimeError(f"frozen bundle bytes changed: {destination}") from error
                    print(f"warning: frozen bundle compression skipped for {destination}: {error}", file=sys.stderr)
            frozen.append({
                "name": source.name,
                "sha256": digest,
                "bytes": info.st_size,
                "cargoPath": str(source),
            })
            os.chmod(destination, stat.S_IREAD)
        check_operation()
        yield frozen
    except BaseException as error:
        # mkdir above reserved a new destination; never clean up a pre-existing bundle.
        try:
            remove_tree_allow_readonly(bundle_dir)
        except OSError as cleanup_error:
            error.add_note(f"Could not remove partial frozen bundle {bundle_dir}: {cleanup_error}")
        raise


def bundle_store_root(env: Mapping[str, str] = os.environ) -> Path:
    """Default home of frozen bundles for builds without --freeze-bundle."""
    return source_mirrors_root(env).parent / "bundles"


def _prune_bundle_store(root: Path, *, max_age_days: float) -> None:
    """Drop store bundles older than the lane age limit (never explicit bundles)."""
    cutoff = time.time() - max_age_days * 86400
    try:
        entries = list(os.scandir(root))
    except OSError:
        return
    for entry in entries:
        try:
            if not entry.is_dir(follow_symlinks=False) or entry.stat().st_mtime >= cutoff:
                continue
            for child in Path(entry.path).iterdir():
                os.chmod(child, stat.S_IWRITE | stat.S_IREAD)
            shutil.rmtree(entry.path)
        except OSError:
            continue


def _write_receipt(bundle_dir: Path, receipt: Mapping[str, object]) -> None:
    receipt_path = bundle_dir / BUNDLE_RECEIPT_NAME
    write_json_atomic(receipt_path, receipt, exclusive=True)
    os.chmod(receipt_path, stat.S_IREAD)


def _index_published_bundle(bundle_dir: Path, receipt: Mapping[str, object]) -> None:
    """Register a completed receipt; a failed advisory write cannot unpublish it."""
    try:
        index_bundle(bundle_dir, _reuse_key(receipt), created_utc=str(receipt.get("createdUtc", "")))
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        print(f"warning: could not index frozen bundle: {error}", file=sys.stderr)


def _write_artifact_receipt(bundle_dir: Path, command, binaries, advisory) -> Path:
    # Do not publish a build receipt or index these bytes as a source match.
    path = bundle_dir / ARTIFACT_RECEIPT_NAME
    write_json_atomic(path, {
        "version": 1,
        "kind": "managed-cargo-artifact-only",
        "createdUtc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "command": list(command),
        "cargoExitCode": 0,
        "sourceProvenance": "unverified",
        "advisory": advisory,
        "binaries": binaries,
    }, exclusive=True)
    os.chmod(path, stat.S_IREAD)
    return path


def _report_bundle_receipt(bundle_dir: Path, *, emit_json: bool = False) -> None:
    receipt_path = bundle_dir / BUNDLE_RECEIPT_NAME
    print(f"Build receipt: {receipt_path}", file=sys.stderr)
    if emit_json:
        sys.stdout.write(receipt_path.read_text(encoding="utf-8"))


def _reuse_bundle(
    source: Path, receipt: Mapping[str, object], destination: Path | None,
    *, before_publish: Callable[[], dict[str, str]] | None = None,
) -> tuple[Path, list[dict[str, object]]]:
    """Hand out a verified bundle; copy it when the caller named a new directory."""
    if destination is None:
        if before_publish is not None:
            before_publish()
        return source, list(receipt["binaries"])
    entries = [*receipt["binaries"], *receipt.get("linkArtifacts", [])]
    with freeze_bundle_publication(destination, [source / entry["name"] for entry in entries]) as all_copies:
        copies = all_copies[:len(receipt["binaries"])]
        if [(entry["name"], entry["sha256"]) for entry in all_copies] != [
            (entry["name"], entry["sha256"]) for entry in entries
        ]:
            raise RuntimeError(f"copied bundle hashes differ from {source}")
        handoff = before_publish() if before_publish is not None else None
        copied_receipt = dict(receipt)
        # An earlier copy's handoff does not vouch for this destination.
        copied_receipt.pop("sourceHandoff", None)
        if handoff is not None:
            copied_receipt["sourceHandoff"] = handoff
        copied_receipt.update(
            createdUtc=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            binaries=copies,
            reusedFrom=str(source),
        )
        _write_receipt(destination, copied_receipt)
    _index_published_bundle(destination, copied_receipt)
    return destination, copies


def bundle_index_path(env: Mapping[str, str] = os.environ) -> Path:
    return source_mirrors_root(env).parent / "bundle-index.sqlite3"


def _bundle_execution_identity(env, command, context, source):
    """Authenticate pre-Cargo reuse more narrowly than Cargo lane affinity."""
    gaps = []
    manifest = context["selectedManifest"]
    lock_names = {p.joinpath("Cargo.lock").as_posix() for p in Path(manifest).parents} if manifest else set()
    locks = source.dependency_locks
    if not locks.keys() & lock_names or not all(locks.values()):
        gaps.append("uncaptured lock or registry/git dependency inputs require Cargo")
    index = _cargo_subcommand_index(command)
    options = command[index + 1:] if index is not None else ()
    if not any(flag in options for flag in ("--locked", "--frozen")):
        gaps.append("pre-Cargo reuse requires locked dependency resolution")
    if (any(k.startswith("-Z") for k in options)
            or any(env.get(key) for key in ("RUSTC", "CARGO_BUILD_RUSTC", "RUST_TARGET_PATH",
                                          "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS"))
            or any(value and key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS")
                   for key, value in env.items())):
        gaps.append("custom tools or compiler flags may consume external inputs")
    linkers = {}
    for key, value in env.items():
        if key.startswith("CARGO_TARGET_") and key.endswith("_LINKER") and value:
            path = Path(value)
            # The managed Windows environment supplies a direct LLVM executable.
            # Shell wrappers and arbitrary linkers can consume untracked tools.
            if not path.is_absolute() or path.name.casefold() != "lld-link.exe":
                gaps.append(f"{key}: custom linker inputs cannot be authenticated")
                continue
            try:
                if value not in linkers:
                    linkers[value] = _file_sha256(path)
            except OperationDeadlineExceeded:
                raise
            except OSError:
                gaps.append(f"{key}: managed linker could not be authenticated")
    targets = [options[i + 1] for i, arg in enumerate(options[:-1]) if arg == "--target"]
    targets.extend(arg.partition("=")[2] for arg in options if arg.startswith("--target="))
    if _external_target([*targets, env.get("CARGO_BUILD_TARGET")]):
        gaps.append("custom target specification may change independently of captured source")
    # Hash the environment as a whole; never persist additional environment
    # values in receipts. This also covers unlisted Cargo and native settings.
    environment = hashlib.sha256(json.dumps(sorted(env.items()), ensure_ascii=True).encode()).hexdigest()
    return {"version": 1, "environmentSha256": environment, "linkerSha256": linkers}, gaps


def _package_option_spelling(command):
    """Normalize unambiguous Cargo build option spelling, not configurable aliases."""
    if not isinstance(command, list) or not command or Path(command[0]).stem.lower() != "cargo":
        return command
    index = _cargo_subcommand_index(command)
    if index is None or command[index] != "build":
        return command
    normalized = command[:index + 1]
    tail = iter(command[index + 1:])
    value_options = {"-p", "--package", "--bin", "--example", "--target", "--manifest-path",
                     "--profile", "--features", "-F", "--config", "-j", "--jobs"}
    switches = {"--locked", "--offline", "--frozen", "--release", "--lib", "--bins",
                "--workspace", "--all-features", "--no-default-features", "--all-targets",
                "--examples", "--quiet", "-q", "--verbose", "-v", "-vv"}
    for token in tail:
        option, eq, value = token.partition("=")
        if option in value_options:
            if not eq:
                value = next(tail, None)
            if not value or value.startswith("-"):
                return command
            if option == "--package":
                normalized.extend(("-p", value))
            else:
                normalized.extend([token] if eq else [token, value])
        elif token in switches:
            normalized.append(token)
        else:
            return command  # Unrecognized arity: keep exact reuse only.
    return normalized


def _reuse_key(receipt: Mapping[str, object], *, exact_command=False) -> str:
    context = dict(receipt.get("buildContext") or {})
    context.pop("sourceRoot", None)
    manifest = receipt.get("sourceManifest") or {}
    command = receipt.get("command")
    if not exact_command:
        command = _package_option_spelling(command)
    key = [
        command,
        manifest.get("sha256") if isinstance(manifest, dict) else None,
        context,
        receipt.get("rustc"),
        receipt.get("executionIdentity"),
    ]
    return hashlib.sha256(json.dumps(key, sort_keys=True).encode("utf-8")).hexdigest()


def _index_path_bytes(path: str | Path) -> bytes:
    return str(path).encode("utf-8", errors="surrogatepass")


def _index_path_from_bytes(path: bytes) -> Path:
    return Path(path.decode("utf-8", errors="surrogatepass"))


def _indexed_creation_time(bundle: Path) -> str:
    try:
        receipt_path = bundle / BUNDLE_RECEIPT_NAME
        info = receipt_path.lstat()
        if stat.S_ISREG(info.st_mode) and not _observation_is_indirect(info):
            metadata = json.loads(receipt_path.read_text(encoding="utf-8"))
            created = str(metadata.get("createdUtc", ""))
            created.encode("utf-8")  # Reject a malformed JSON surrogate before SQLite binding.
            return created
    except (OSError, ValueError, TypeError, AttributeError):
        pass  # Preserve the locator; normal verification reports a missing or invalid receipt.
    return ""


def _index_retry(operation):
    deadline = time.monotonic() + 30
    while True:
        check_operation()
        try:
            return operation()
        except sqlite3.OperationalError as error:
            if (error.sqlite_errorcode & 0xff) not in (sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED):
                raise
            if time.monotonic() >= deadline:
                raise
            time.sleep(.02)


def _legacy_index_stamp(info: os.stat_result) -> str:
    return f"{info.st_dev}:{info.st_ino}:{info.st_size}:{info.st_mtime_ns}:{info.st_ctime_ns}"


def _legacy_index_state(index: sqlite3.Connection):
    if index.execute("SELECT 1 FROM sqlite_schema WHERE name = 'legacy_import'").fetchone():
        return index.execute("SELECT stamp, invalid, unkeyed FROM legacy_import").fetchone()
    return None


def _import_legacy_index(index: sqlite3.Connection, legacy: Path) -> None:
    invalid = unkeyed = 0
    try:
        stream = legacy.open("rb")
    except FileNotFoundError:
        return
    with stream:
        stamp = _legacy_index_stamp(os.fstat(stream.fileno()))
        for line in stream:
            check_operation()
            try:
                entry = json.loads(line.decode("utf-8"))
                key = entry.get("key")
                if key is None:
                    unkeyed += 1
                    continue
                if not isinstance(key, str):
                    raise TypeError("bundle index key is not text")
                bundle = Path(entry["bundle"]).absolute()
                identity = _index_path_bytes(source_root_identity(bundle))
                key = key.encode("utf-8", errors="surrogatepass")
            except (ValueError, KeyError, TypeError, AttributeError):
                invalid += 1
                continue
            if not index.execute(
                "SELECT 1 FROM candidates WHERE key = ? AND identity = ?", (key, identity)
            ).fetchone():
                index.execute("INSERT INTO candidates VALUES (?, ?, ?, ?)",
                              (key, identity, _index_path_bytes(bundle), _indexed_creation_time(bundle)))
    index.execute("UPDATE legacy_import SET stamp = ?, invalid = ?, unkeyed = ?", (stamp, invalid, unkeyed))


def _prepare_bundle_index(index: sqlite3.Connection, legacy: Path, stamp: str) -> None:
    # WAL lets lookup verify artifacts from a consistent, ordered snapshot
    # without keeping publishers behind receipt reads and binary hashing.
    _index_retry(lambda: index.execute("PRAGMA journal_mode = WAL").fetchone())
    _index_retry(lambda: index.execute("BEGIN IMMEDIATE"))
    state = _legacy_index_state(index)
    if state is None:
        index.execute("""CREATE TABLE candidates (
            key BLOB NOT NULL, identity BLOB NOT NULL, bundle BLOB NOT NULL, created TEXT NOT NULL,
            PRIMARY KEY (key, identity)
        ) WITHOUT ROWID""")
        index.execute("CREATE INDEX by_creation ON candidates (key, created DESC, bundle DESC)")
        index.execute("CREATE INDEX by_location ON candidates (identity)")
        index.execute("CREATE TABLE legacy_import (stamp TEXT NOT NULL, invalid INTEGER NOT NULL, unkeyed INTEGER NOT NULL)")
        index.execute("INSERT INTO legacy_import VALUES ('', 0, 0)")
    if stamp and (state is None or state[0] != stamp):
        _import_legacy_index(index, legacy)
    _index_retry(lambda: index.execute("COMMIT"))


@contextmanager
def _bundle_index(*, create: bool = False) -> Iterator[sqlite3.Connection | None]:
    path = bundle_index_path()
    legacy = path.with_suffix(".jsonl")
    try:
        stamp = _legacy_index_stamp(legacy.stat())
    except FileNotFoundError:
        stamp = ""
    if not (create or stamp or path.exists()):
        yield None
        return
    if create:
        path.parent.mkdir(parents=True, exist_ok=True)
    try:
        with ExitStack() as stack:
            existed = path.exists()
            try:
                index = sqlite3.connect(path, timeout=.05, isolation_level=None)
                stack.callback(index.close)
                state = _index_retry(lambda: _legacy_index_state(index))
                if state is None or (stamp and state[0] != stamp):
                    _prepare_bundle_index(index, legacy, stamp)
            except sqlite3.OperationalError as error:
                if (create or not stamp or existed
                        or error.sqlite_errorcode & 0xff not in (sqlite3.SQLITE_CANTOPEN, sqlite3.SQLITE_READONLY)):
                    raise
                # A read-only legacy store was still searchable before the
                # migration. Do not require users to make it writable.
                stack.close()
                index = sqlite3.connect(":memory:", isolation_level=None)
                stack.callback(index.close)
                _prepare_bundle_index(index, legacy, stamp)
            yield index
    except sqlite3.Error as error:
        raise OSError(f"bundle index {path}: {error}") from error


def index_bundle(bundle_dir: Path, key: str, *, created_utc: str | None = None) -> None:
    """Publish one keyed transaction; the live receipt still gates reuse."""
    timestamp = _indexed_creation_time(bundle_dir) if created_utc is None else created_utc
    # The locator must still work if the next lookup uses another cwd.
    bundle_dir = bundle_dir.absolute()
    entry = (_index_path_bytes(key), _index_path_bytes(source_root_identity(bundle_dir)),
             _index_path_bytes(bundle_dir), timestamp)
    with _bundle_index(create=True) as index:
        assert index is not None
        _index_retry(lambda: index.execute("""INSERT INTO candidates VALUES (?, ?, ?, ?)
                     ON CONFLICT(key, identity) DO UPDATE SET bundle = excluded.bundle, created = excluded.created""",
                     entry))


def _recorded_file_match(path: Path, digest: object) -> dict[str, object]:
    if not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None:
        return {"status": "unavailable", "reason": "missing or invalid recorded SHA-256"}
    try:
        observation = path.lstat()
        if not stat.S_ISREG(observation.st_mode) or _observation_is_indirect(observation):
            return {"status": "unavailable", "reason": "not a regular, non-redirected file"}
        actual = _file_sha256(path)
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        return {"status": "unavailable", "reason": str(error)}
    return {"status": "match" if actual == digest else "mismatch",
            "recordedSha256": digest, "actualSha256": actual}


def _provenance_path_parts(relative: str) -> list[str]:
    parts = relative.split("/")
    if (any(part in ("", ".", "..") for part in parts)
            or any(char in relative for char in ("\\", ":", "\0"))
            or any(os.path.isreserved(part) for part in parts)):
        raise ValueError(f"expected a relative POSIX path: {relative!r}")
    return parts


def verify_bundle_provenance(
    bundle: Path, binary: str, repo_root: Path, source_files: Sequence[str],
) -> tuple[dict[str, object], int]:
    """Compare a known artifact and selected current files to its adjacent receipt."""
    if len(_provenance_path_parts(binary)) != 1:
        raise ValueError("--binary must be a local file name")
    requested = {name: _provenance_path_parts(name) for name in source_files}
    receipt_path = bundle.resolve() / BUNDLE_RECEIPT_NAME
    try:
        observation = receipt_path.lstat()
    except FileNotFoundError:
        artifact_receipt = receipt_path.with_name(ARTIFACT_RECEIPT_NAME)
        if artifact_receipt.is_file():
            raise ValueError(f"frozen artifacts have no verified source provenance: {artifact_receipt}") from None
        raise
    if not stat.S_ISREG(observation.st_mode) or _observation_is_indirect(observation):
        raise ValueError(f"expected an ordinary build receipt: {receipt_path}")
    receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    if (not isinstance(receipt, dict) or receipt.get("version") != BUNDLE_RECEIPT_VERSION
            or receipt.get("exitCode") != 0 or not isinstance(receipt.get("binaries"), list)):
        raise ValueError(f"not a successful managed build receipt: {receipt_path}")
    entries = [row for row in receipt["binaries"] if isinstance(row, dict) and row.get("name") == binary]
    artifact = (_recorded_file_match(receipt_path.parent / binary, entries[0].get("sha256"))
                if len(entries) == 1 else {"status": "unavailable", "reason": "no unique binary entry"})
    recorded_root = receipt.get("sourceRoot")
    root = repo_root.resolve()
    root_ids = (source_root_identity(root), source_root_identity(repo_root))
    if not isinstance(recorded_root, str) or not Path(recorded_root).is_absolute():
        root_status = "unavailable"
    else:
        # Normalize the recorded spelling without following paths from the receipt.
        root_status = "match" if source_root_identity(Path(recorded_root)) in root_ids else "mismatch"
    source_root = {"status": root_status, "recorded": recorded_root, "expected": str(root)}
    closure = receipt.get("sourceClosure")
    manifest = receipt.get("sourceManifest")
    handoff = receipt.get("sourceHandoff")
    if (root_status == "mismatch" and isinstance(handoff, dict) and isinstance(manifest, dict)
            and isinstance(receipt.get("reusedFrom"), str) and Path(receipt["reusedFrom"]).is_absolute()
            and isinstance(closure, dict) and closure.get("reusable") is True
            and isinstance(handoff.get("root"), str) and handoff["root"] in root_ids
            and isinstance(manifest.get("sha256"), str) and handoff.get("manifestSha256") == manifest["sha256"]):
        # A handoff is not a compile in this checkout. Recheck whole-tree
        # equivalence before projecting the producer's selected file hashes.
        source_root.update(binding="verified_reuse_handoff", handoffRoot=handoff["root"])
        context = receipt.get("buildContext")
        materialized = (isinstance(context, dict)
                        and context.get("sourceMaterialization") == "verified_relative_internal_file_links")
        try:
            observed = source_tree_manifest(root, materialize_internal_file_links=materialized)
            root_status = "match" if observed == manifest else "mismatch"
            source_root["observedManifestSha256"] = observed["sha256"]
        except (OSError, ValueError) as error:
            root_status = "unavailable"
            source_root["error"] = str(error)
        source_root["status"] = root_status
    inventory = receipt.get("sourceFiles")
    sources: dict[str, dict[str, object]] = {}
    if root_status == "match":
        for name, parts in requested.items():
            if not isinstance(inventory, dict) or name not in inventory:
                sources[name] = {"status": "unavailable", "reason": "not recorded in sourceFiles"}
                continue
            try:
                candidate = root.joinpath(*parts).resolve()
            except (OSError, RuntimeError) as error:
                sources[name] = {"status": "unavailable", "reason": str(error)}
                continue
            sources[name] = (_recorded_file_match(candidate, inventory[name]) if candidate.is_relative_to(root)
                             else {"status": "unavailable", "reason": "path resolves outside the source root"})
    result = {
        "receipt": str(receipt_path),
        "binary": {"name": binary, **artifact},
        "sourceRoot": source_root,
        "sourceManifest": ({key: manifest.get(key) for key in ("sha256", "files")}
                           if isinstance(manifest, dict) else None),
        "recordedReusableClosure": closure.get("reusable") if isinstance(closure, dict) else None,
        "sourceFiles": sources,
        "scope": ("recorded binary and selected source files; handoff also checks whole source manifest; "
                  "not a frozen-bundle reuse decision" if "binding" in source_root else
                  "recorded binary and selected source files only; not a frozen-bundle reuse decision"),
    }
    statuses = {root_status, artifact["status"], *(row["status"] for row in sources.values())}
    return result, 2 if "unavailable" in statuses else 1 if "mismatch" in statuses else 0


def _reuse_decision(
    decisions: list[dict[str, object]] | None, gate: str, status: str,
    *, candidate: object = None, expected: object = None, observed: object = None,
) -> None:
    if decisions is not None:
        decisions.append({"gate": gate, "status": status, "candidate": str(candidate) if candidate is not None else None,
                          "expected": expected, "observed": observed})


def _cache_evidence_summary(evidence: Mapping[str, object]) -> dict[str, object]:
    """Keep console diagnostics compact; timing JSON retains complete evidence."""
    summary = {key: value for key, value in evidence.items()
               if key not in ("artifacts", "decisions")}
    artifacts = evidence.get("artifacts")
    if isinstance(artifacts, list):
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
            counts[key] = counts.get(key, 0) + 1
        summary["decisionCounts"] = counts
        if decisions:
            summary["lastDecision"] = decisions[-1]
    return summary


def _verified_receipt(
    bundle: Path, key: str, decisions: list[dict[str, object]] | None = None,
) -> Mapping[str, object] | None:
    gate = "receipt_read"
    candidate = bundle / BUNDLE_RECEIPT_NAME
    expected: object = "readable JSON receipt"
    try:
        receipt = json.loads((bundle / BUNDLE_RECEIPT_NAME).read_text(encoding="utf-8"))
        for gate, expected in (("version", BUNDLE_RECEIPT_VERSION), ("exitCode", 0)):
            observed = receipt.get(gate)
            if observed != expected:
                _reuse_decision(decisions, gate, "missing_evidence" if observed is None else "mismatch",
                                candidate=bundle, expected=expected, observed=observed)
                return None
        gate = "reuse_identity_evidence"
        expected = "recorded command, build context, source manifest hash and compiler identity"
        # Two missing compiler identities are not a confirmed match. Keep this
        # distinct from a known composite-key mismatch and from Cargo freshness.
        manifest = receipt.get("sourceManifest")
        gaps = [field for field in ("command", "buildContext", "rustc", "executionIdentity")
                if not receipt.get(field)]
        if not isinstance(manifest, dict) or not manifest.get("sha256"):
            gaps.append("sourceManifest.sha256")
        if gaps:
            _reuse_decision(decisions, gate, "missing_evidence", candidate=bundle,
                            expected="recorded reuse identities", observed={"missing": gaps})
            return None
        closure = receipt.get("sourceClosure")
        if not isinstance(closure, dict) or closure.get("reusable") is not True:
            _reuse_decision(decisions, "compiled_source_closure", "missing_evidence", candidate=bundle,
                            expected="authenticated reusable source closure", observed=closure)
            return None
        gate = "receipt_reuse_key"
        expected = key
        actual_key = _reuse_key(receipt)
        if actual_key != key and _reuse_key(receipt, exact_command=True) != key:
            _reuse_decision(decisions, gate, "mismatch", candidate=bundle, expected=key, observed=actual_key)
            return None
        gate = "binary_manifest"
        expected = "nonempty binary manifest"
        if not receipt.get("binaries"):
            _reuse_decision(decisions, gate, "missing_evidence", candidate=bundle,
                            expected="nonempty binary manifest", observed=receipt.get("binaries"))
            return None
        for entry in [*receipt["binaries"], *receipt.get("linkArtifacts", [])]:
            gate = "binary_sha256"
            name = entry["name"]
            binary = bundle / name
            if binary.parent != bundle or binary.name != name or os.path.isreserved(name):
                raise ValueError("bundle artifact name must be a local file name")
            candidate = binary
            expected = entry["sha256"]
            observation = binary.lstat()
            if not stat.S_ISREG(observation.st_mode) or _observation_is_indirect(observation):
                raise ValueError("bundle artifact must be a regular, non-redirected file")
            actual_hash = _file_sha256(binary)
            if actual_hash != entry["sha256"]:
                _reuse_decision(decisions, gate, "mismatch", candidate=binary,
                                expected=entry["sha256"], observed=actual_hash)
                return None
        _reuse_decision(decisions, "verified_bundle", "match", candidate=bundle, expected=key, observed=actual_key)
        return receipt
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        _reuse_decision(decisions, gate, "missing_evidence", candidate=candidate, expected=expected, observed=str(error))
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        _reuse_decision(decisions, gate, "invalid_evidence", candidate=candidate, expected=expected, observed=str(error))
    return None


def _scan_indexed_bundles(
    key: str, legacy: str, decisions: list[dict[str, object]] | None,
) -> tuple[tuple[Path, Mapping[str, object]] | None, int]:
    scanned = 0
    try:
        with _bundle_index() as index:
            if index is None:
                _reuse_decision(decisions, "bundle_index", "missing_evidence",
                                candidate=bundle_index_path(), expected=key, observed="index unavailable")
                return None, scanned
            index.execute("BEGIN")
            _, invalid, unkeyed = _legacy_index_state(index)
            if invalid:
                _reuse_decision(decisions, "index_entry", "invalid_evidence", observed={"invalidEntries": invalid})
            if unkeyed:
                _reuse_decision(decisions, "indexed_reuse_key", "missing_evidence",
                                expected=key, observed={"unrelatedEntries": unkeyed})
            for wanted in dict.fromkeys((key, legacy)):
                matches = index.execute("""SELECT bundle FROM candidates WHERE key = ?
                                        ORDER BY created DESC, bundle DESC""", (_index_path_bytes(wanted),))
                found = False
                for (locator,) in matches:
                    check_operation()
                    found = True
                    scanned += 1
                    bundle = _index_path_from_bytes(locator)
                    receipt = _verified_receipt(bundle, wanted, decisions)
                    if receipt is not None:
                        return (bundle, receipt), scanned
                if not found:
                    if index.execute("SELECT 1 FROM candidates LIMIT 1").fetchone():
                        _reuse_decision(decisions, "indexed_reuse_key", "mismatch",
                                        expected=wanted, observed={"matchingEntries": 0})
                    else:
                        _reuse_decision(decisions, "bundle_index", "missing_evidence", expected=wanted,
                                        observed="empty index")
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        _reuse_decision(decisions, "bundle_index", "missing_evidence",
                        candidate=bundle_index_path(), expected=key, observed=str(error))
    return None, scanned


def _lookup_indexed_bundles(
    key: str, legacy: str, decisions: list[dict[str, object]] | None = None,
) -> tuple[Path, Mapping[str, object]] | None:
    return _scan_indexed_bundles(key, legacy, decisions)[0]


def _newest_indexed_bundle(
    key: str, decisions: list[dict[str, object]] | None = None,
) -> tuple[Path, Mapping[str, object]] | None:
    return _lookup_indexed_bundles(key, key, decisions)


def indexed_bundle_locations() -> dict[str, Path]:
    """Read the locator inventory for consumers that explicitly need every location."""
    with _bundle_index() as index:
        if index is None:
            return {}
        return {identity.decode("utf-8", errors="surrogatepass"): _index_path_from_bytes(bundle).absolute()
                for identity, bundle in index.execute("SELECT identity, bundle FROM candidates")}


def _indexed_bundle_paths() -> set[str]:
    return set(indexed_bundle_locations())


def _index_has_location(index: sqlite3.Connection | None, identity: str) -> bool:
    return index is not None and index.execute(
        "SELECT 1 FROM candidates WHERE identity = ? LIMIT 1", (_index_path_bytes(identity),)
    ).fetchone() is not None


def _open_advisory_index(stack: ExitStack, decisions: list[dict[str, object]] | None, key: str):
    try:
        return stack.enter_context(_bundle_index())
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        _reuse_decision(decisions, "bundle_index", "missing_evidence",
                        candidate=bundle_index_path(), expected=key, observed=str(error))
        return None


def _recover_managed_bundle(
    key: str, legacy: str, decisions: list[dict[str, object]] | None = None,
) -> tuple[tuple[Path, Mapping[str, object]] | None, int]:
    """Find a published bundle that never made it into the index."""
    store = bundle_store_root()
    ranked = []
    scanned = 0
    try:
        with ExitStack() as stack:
            index = _open_advisory_index(stack, decisions, key)
            entries = stack.enter_context(os.scandir(store))
            for entry in entries:
                check_operation()
                bundle = Path(entry.path)
                try:
                    if _index_has_location(index, source_root_identity(bundle)):
                        continue
                except sqlite3.Error as error:
                    _reuse_decision(decisions, "bundle_index", "missing_evidence",
                                    candidate=bundle_index_path(), expected=key, observed=str(error))
                    index = None
                try:
                    info = entry.stat(follow_symlinks=False)
                    if not stat.S_ISDIR(info.st_mode) or _observation_is_indirect(info):
                        continue
                    path = bundle / BUNDLE_RECEIPT_NAME
                    info = path.lstat()
                    if not stat.S_ISREG(info.st_mode) or _observation_is_indirect(info):
                        continue
                    scanned += 1
                    metadata = json.loads(path.read_text(encoding="utf-8"))
                    actual = _reuse_key(metadata)
                    if actual in (key, legacy):
                        match = actual
                    elif _reuse_key(metadata, exact_command=True) == legacy:
                        match = legacy
                    else:
                        continue
                    ranked.append((str(metadata.get("createdUtc", "")), bundle, match))
                except (OSError, ValueError, TypeError, AttributeError):
                    continue
    except FileNotFoundError:
        pass
    except OperationDeadlineExceeded:
        raise
    except OSError as error:
        _reuse_decision(decisions, "managed_bundle_store", "missing_evidence", candidate=store, observed=str(error))
    for _, bundle, match in sorted(ranked, key=lambda row: (row[0], str(row[1])), reverse=True):
        receipt = _verified_receipt(bundle, match, decisions)
        if receipt is not None:
            # Repair optional registration for a completed bundle so future
            # lookups can find it without rescanning managed directories.
            _index_published_bundle(bundle, receipt)
            return (bundle, receipt), scanned
    return None, scanned


def _observe_bundle_producer(key, evidence):
    """Do not join a build whose process tree belongs to another cancellation owner."""
    path = bundle_index_path().with_name("bundle-producers") / (key + ".lock")
    path.parent.mkdir(parents=True, exist_ok=True)
    check_operation()
    handle = _try_acquire_binary_file_lock(path)
    if handle is None:
        evidence["activeProducer"] = "independently_owned"
    return handle


def _cargo_tail(command: object) -> list[str] | None:
    """The Cargo invocation inside a recorded (possibly wrapped) argv list."""
    if not isinstance(command, list) or not all(isinstance(token, str) for token in command):
        return None
    for index, token in enumerate(command):
        if Path(token).stem.lower() == "cargo" and index + 1 < len(command):
            return command[index:]
    return None


def bundle_lookup_inputs(repo_root, command, *, config_observation=None):
    """Observe the build inputs used by frozen-bundle lookup without running Cargo."""
    env = os.environ.copy()
    env.update(local_rust_env(env, repo_root=repo_root, which=shutil.which))
    env.setdefault("RUST_MIN_STACK", RUST_MIN_STACK_BYTES)
    context = cargo_build_context(repo_root, command, env, config_observation=config_observation)
    original_cwd = repo_root / context["workingDirectory"]
    context["rustupToolchain"] = _rustup_active_toolchain(env, original_cwd, command)
    source = _source_manifest(repo_root, materialize_internal_file_links=True)
    if source.materialized_links:
        context["sourceMaterialization"] = "verified_relative_internal_file_links"
    _require_captured_manifest(repo_root, context, source)
    context["compileTimeEnvironment"] = {
        key: hashlib.sha256(env[key].encode()).hexdigest() if key in env else None
        for key in sorted(source.environment_dependencies)
    }
    execution, execution_gaps = _bundle_execution_identity(env, command, context, source)
    return env, context, source, execution, execution_gaps


def find_reusable_bundle(
    *, repo_root: Path, command: Sequence[str], search_roots: Sequence[Path] = (),
    decisions: list[dict[str, object]] | None = None,
) -> tuple[Path | None, int]:
    """Newest frozen bundle built from identical compiled inputs and settings.

    Matches the command, source manifest, recorded build settings and resolved
    rustc; every listed binary must still exist with its recorded SHA-256.
    Candidates come from the bundle index; search roots add unindexed receipts.
    """
    cargo_index = _cargo_subcommand_index(command)
    if cargo_index is None or command[cargo_index] != 'build':
        # Cargo configuration can redefine b.
        _reuse_decision(decisions, "command_requires_execution", "not_eligible",
                        expected="literal cargo build", observed=command[cargo_index] if cargo_index is not None else None)
        return None, 0
    config_snapshot: dict[Path, tuple[str, tuple[int, ...]]] = {}
    env, context, source, execution, execution_gaps = bundle_lookup_inputs(
        repo_root, command, config_observation=config_snapshot,
    )
    gaps = [*source.reuse_gaps, *context.get("reuseGaps", []), *execution_gaps]
    if gaps:
        _reuse_decision(decisions, "compiled_source_closure", "missing_evidence", candidate=repo_root,
                        expected="authenticated source closure", observed=list(dict.fromkeys(gaps)))
        return None, 0
    identity = {
        "command": list(command), "sourceManifest": source.summary(), "buildContext": context,
        "executionIdentity": execution, "rustc": _rustc_identity(env, repo_root / context["workingDirectory"], command),
    }
    if not identity["rustc"]:
        _reuse_decision(decisions, "compiler_identity", "missing_evidence", candidate=repo_root,
                        expected="resolved compiler identity")
        return None, 0
    wanted = _reuse_key(identity)
    legacy = _reuse_key(identity, exact_command=True)
    scanned = 0
    if search_roots:
        with ExitStack() as stack:
            index = _open_advisory_index(stack, decisions, wanted)
            added: set[str] = set()
            for search_root in search_roots:
                for directory, names, files in os.walk(search_root):
                    check_operation()
                    names[:] = [
                        name for name in names
                        if name not in SOURCE_TREE_SKIP_DIRS and name not in SOURCE_TREE_DIRS
                        and name != "target"
                        and not os.path.isfile(os.path.join(directory, name, "CACHEDIR.TAG"))
                    ]
                    if BUNDLE_RECEIPT_NAME not in files:
                        continue
                    bundle = Path(directory)
                    identity = source_root_identity(bundle)
                    if identity in added:
                        continue
                    try:
                        if _index_has_location(index, identity):
                            continue
                    except sqlite3.Error as error:
                        _reuse_decision(decisions, "bundle_index", "missing_evidence",
                                        candidate=bundle_index_path(), expected=wanted, observed=str(error))
                        index = None
                    scanned += 1
                    try:
                        receipt = json.loads((bundle / BUNDLE_RECEIPT_NAME).read_text(encoding="utf-8"))
                        index_bundle(bundle, _reuse_key(receipt), created_utc=str(receipt.get("createdUtc", "")))
                    except OperationDeadlineExceeded:
                        raise
                    except (OSError, ValueError, TypeError, AttributeError):
                        continue
                    added.add(identity)
    newest, indexed_scans = _scan_indexed_bundles(wanted, legacy, decisions)
    scanned += indexed_scans
    if newest is None:
        newest, recovered_scans = _recover_managed_bundle(wanted, legacy, decisions)
        scanned += recovered_scans
    if newest is not None:
        if source_tree_manifest(repo_root, materialize_internal_file_links=True) != source.summary():
            _reuse_decision(decisions, "source_handoff", "mismatch", candidate=newest[0],
                            expected=source.summary()["sha256"], observed="checkout changed during lookup")
            return None, scanned
        _require_same_cargo_configuration(
            repo_root, command, env, config_snapshot, phase="during frozen-bundle lookup; reuse refused",
        )
    return (newest[0] if newest is not None else None), scanned
