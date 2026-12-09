"""Seed new Cargo lanes from a consistent warm template of the same build context.

A template is taken from a lane while its reservation is still held after a
successful build, so no Cargo process can change it during the snapshot.
Compiler and linker outputs that rustc/lld only ever replace by rename
(rlib/rmeta/dll/exe/pdb/lib under ``deps``, uplifted binaries and compiled build
scripts) are hard-linked; a later rebuild in any lane gives that lane a new file
and leaves every other link untouched. Everything Cargo, rustc or a build script
may rewrite in place (fingerprints, dep-info, build-script output files and
OUT_DIR contents) is copied. Finalized rustc incremental sessions are linked
too (rustc deletes before saving because it hard-links sessions itself); their
lock files are copied and unfinished `-working` sessions are skipped.

Seeding a cold lane repeats that split from the template and rewrites relocatable
path metadata. Recorded compiler environment values are not relocated: units
which still name the original placement lose their fingerprints and rebuild.
A generation is published by one directory rename and held by a context lease
while it is read; cleanup takes the same context lock.
"""

from __future__ import annotations

import errno
import hashlib
import json
import os
import re
import shutil
import stat
import struct
import tempfile
import time
import uuid
from collections.abc import Collection, Iterator, Mapping
from concurrent.futures import CancelledError
from contextlib import ExitStack, contextmanager
from pathlib import Path

from scripts.build.managed_cargo.paths import BUILD_ROOT, LANE_SEED_PENDING, LANE_SEED_STAGE
from scripts.common.atomic_json import write_json_atomic
from scripts.common.process_owner import check_operation, OperationDeadlineExceeded, run_finite

# V2 templates can contain artifacts reused after unsafe generated-output relocation.
SEED_FORMAT = 3
_PRUNABLE_SEED_FORMATS = {2, SEED_FORMAT}
_FAMILY_NAME = re.compile(r"[A-Za-z0-9_.-]+")
_CONTEXT_NAME = re.compile(r"[0-9a-f]{16}")
_GENERATION_NAME = re.compile(r"([1-9][0-9]{0,19})-([1-9][0-9]*)(?:-([0-9a-f]{32}))?")
_CONTEXT_LOCK_NAME = ".seed-context.lock"
_REFRESH_LOCK_NAME = ".seed-refresh.lock"
_RETIRE_LOCK_NAME = ".seed-retire.lock"
_RETIRED_PREFIX = ".seed-retired-"
_STAGING_NAME = re.compile(r"\.seed-stage-[0-9a-f]{32}\.tmp")
_STAGING_OWNER_NAME = ".seed-stage-owner"
_REPARSE_POINT = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
LINK_SUFFIXES = frozenset({".rlib", ".rmeta", ".dll", ".exe", ".pdb", ".lib", ".a"})
SKIP_NAMES = frozenset({
    ".lane-active.lock", ".lane-last-used", ".lane-cleanup-unconfirmed",
    ".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock", ".rust-test-runner.lock",
    LANE_SEED_PENDING, LANE_SEED_STAGE,
})
SKIP_DIRS = frozenset({"test-runner-logs"})
_CARGO_ARTIFACT_TREES = frozenset({".fingerprint", "build", "deps", "examples", "incremental"})
_UNIT_HASH = re.compile(r"-[0-9a-f]{16}$")
_BUILD_SCRIPT = re.compile(r"(?:build-script-build|build_script_build-[0-9a-f]{16})")
TEXT_MAX_BYTES = 16 * 1024 * 1024
DEP_INFO_HEADER = b"\x01\x00\x00\x00\xff\x01"


def seeds_root(lane_root: Path) -> Path:
    """Seed store beside (never inside) the lanes root, on the same volume."""
    return lane_root.with_name(lane_root.name + "-seeds")


def context_key(build_context: Mapping[str, object]) -> str:
    return hashlib.sha256(json.dumps(build_context, sort_keys=True).encode("utf-8")).hexdigest()[:16]


def _profile_relative(parts: tuple[str, ...], *, uplifted: bool = False) -> tuple[str, ...] | None:
    """Find Cargo profile contents by layout, not target/profile spelling."""
    for depth in (2, 1):
        if len(parts) > depth and parts[depth] in _CARGO_ARTIFACT_TREES:
            return parts[depth:]
    if len(parts) == 2 or (len(parts) == 3 and uplifted):
        return parts[-1:]
    return None


def classify(relative: str, *, uplifted: bool = False) -> str:
    """'skip', 'link' or 'copy' for a path relative to the lane target dir."""
    parts = tuple(Path(relative).parts)
    name = parts[-1]
    if name in SKIP_NAMES or name.startswith(".cargo-messages-"):
        return "skip"
    if any(part in SKIP_DIRS for part in parts[:-1]):
        return "skip"
    inner = _profile_relative(parts, uplifted=uplifted)
    if not inner:
        return "copy"
    suffix = Path(name).suffix.lower()
    if inner[0] == "incremental":
        # rustc never rewrites a finalized session file in place: it deletes
        # before saving because sessions are hard-linked between compilations.
        # Session lock files are copied so locks never span lanes; unfinished
        # (-working) sessions are skipped.
        if any(part.endswith("-working") for part in inner):
            return "skip"
        return "copy" if suffix == ".lock" else "link"
    if inner[0] in ("deps", "examples") and len(inner) == 2:
        return "link" if suffix in LINK_SUFFIXES else "copy"
    if inner[0] == "build" and len(inner) == 3:
        return "link" if suffix in (".exe", ".pdb") else "copy"
    if len(inner) == 1 and inner[0] not in _CARGO_ARTIFACT_TREES:
        return "link" if suffix in LINK_SUFFIXES else "copy"
    return "copy"


def _is_uplifted_member(parts: tuple[str, ...], path: Path) -> bool:
    # Only a known profile directory may contain an uplifted cross-target
    # artifact. Recognize it from the neighboring Cargo fingerprint tree.
    if len(parts) != 3 or _profile_relative(parts) is not None:
        return False
    try:
        _direct_directory(path.parent / ".fingerprint")
    except (FileNotFoundError, NotADirectoryError):
        return False
    return True


def _is_reparse(info: os.stat_result) -> bool:
    return bool(getattr(info, "st_file_attributes", 0) & _REPARSE_POINT)


def _raise_walk_error(error: OSError) -> None:
    raise error


def _skip_tree(relative: str) -> bool:
    parts = Path(relative).parts
    inner = _profile_relative(parts)
    return bool(any(part in SKIP_DIRS for part in parts)
                or (inner and inner[0] == "incremental" and any(p.endswith("-working") for p in inner)))


def _walk(root: Path) -> Iterator[tuple[str, Path, os.stat_result]]:
    check_operation()
    for directory, dirs, files in os.walk(root, onerror=_raise_walk_error):
        check_operation()
        children = Path(directory)
        for name in dirs[:]:
            check_operation()
            path = children / name
            relative = os.path.relpath(path, root)
            if _skip_tree(relative):
                dirs.remove(name)
                continue
            info = path.lstat()
            if not stat.S_ISDIR(info.st_mode) or _is_reparse(info):
                dirs.remove(name)
            yield relative, path, info
        for name in files:
            check_operation()
            path = children / name
            yield os.path.relpath(path, root), path, path.lstat()


def _lexical_link_target(path: Path) -> Path:
    link = os.readlink(path)
    # Windows can return a reparse substitution spelling for absolute links.
    if link.startswith("\\\\?\\UNC\\"):
        link = "\\\\" + link[8:]
    elif link.startswith("\\\\?\\") and Path(link[4:]).is_absolute():
        link = link[4:]
    return Path(os.path.abspath(path.parent / link))


def _copy_link(path: Path, target: Path, locations: tuple[tuple[Path, Path], ...]) -> None:
    # Relocate a link's name, not its contents. Do not capture dependencies on
    # links escaping the lane/mirror or silently turn a link into a foreign copy.
    lexical = _lexical_link_target(path)
    try:
        resolved = path.resolve(strict=True)
    except RuntimeError as error:
        raise ValueError(f"seed link cannot be resolved: {path}") from error
    if not any(resolved.is_relative_to(source) for source, _ in locations):
        raise ValueError(f"seed link resolves outside its target/mirror: {path}")
    source_target = locations[0][0]
    if resolved != source_target and resolved.is_relative_to(source_target):
        relative_target = str(resolved.relative_to(source_target))
        if _skip_tree(relative_target) or (not resolved.is_dir() and classify(relative_target) == "skip"):
            raise ValueError(f"seed link points at an excluded target entry: {path}")
    for source, destination in locations:
        if lexical.is_relative_to(source):
            new_link_target = destination / lexical.relative_to(source)
            try:
                link = os.path.relpath(new_link_target, target.parent)
            except ValueError:  # Windows cannot express a cross-volume relative link.
                link = str(new_link_target)
            target.symlink_to(link, target_is_directory=resolved.is_dir())
            return
    raise ValueError(f"seed link escapes its target/mirror: {path}")


def _variants(path: str) -> list[str]:
    raw = path.rstrip("\\/")
    forward = raw.replace("\\", "/")
    return [raw.replace("\\", "\\\\"), raw, forward]


# A lane path must end at a path boundary: `...-lane` is a prefix of `...-lane-2`.
_BOUNDARY = rb"(?![A-Za-z0-9_.\-])"


def _prefix_pattern(form: str) -> re.Pattern[bytes]:
    return re.compile(re.escape(form.encode("utf-8")) + _BOUNDARY, re.IGNORECASE)


def _observation_patterns(rewrites: Mapping[str, str]) -> list[re.Pattern[bytes]]:
    return [_prefix_pattern(form) for old in rewrites for form in dict.fromkeys(_variants(old))]


def _depfile_pairs(rewrites: Mapping[str, str]) -> list[tuple[re.Pattern[bytes], bytes]]:
    pairs = []
    for old, new in rewrites.items():
        for old_form, new_form in zip(_variants(old), _variants(new)):
            # rustc Make rules escape spaces in both targets and prerequisites.
            # A backslash-escaped space inside a token is not a token boundary.
            pattern = re.compile(
                rb"(?<![^ \t])(?<!\\[ \t])" + re.escape(old_form.replace(" ", "\\ ").encode("utf-8"))
                + rb"(?=$|[/:\s]|\\(?![ \t\r\n]))", re.IGNORECASE,
            )
            pairs.append((pattern, new_form.replace(" ", "\\ ").encode("utf-8")))
    return pairs


def _rewrite_text(data: bytes, pairs: Collection[tuple[re.Pattern[bytes], bytes]]) -> bytes:
    for pattern, replacement in pairs:
        data = pattern.sub(lambda _match, value=replacement: value, data)
    return data


def _relocate_path(text: str, rewrites: Mapping[str, str]) -> str:
    for old, new in rewrites.items():
        old, new = old.rstrip("\\/"), new.rstrip("\\/")
        if os.path.normcase(text[:len(old)]) == os.path.normcase(old) and (
            len(text) == len(old) or text[len(old):len(old) + 1] in ("\\", "/")
        ):
            return new + text[len(old):]
    return text


def _read_bytes(data: bytes, offset: int) -> tuple[bytes, int]:
    (length,) = struct.unpack_from("<I", data, offset)
    offset += 4
    end = offset + length
    if end > len(data):
        raise IndexError("truncated Cargo dep-info field")
    return data[offset:end], end


def rewrite_dep_info(data: bytes, rewrites: Mapping[str, str]) -> bytes | None:
    """Relocate dependency paths, not compiler-observed environment bytes."""
    if not data.startswith(DEP_INFO_HEADER):
        return None
    # Dependency path fields are UTF-8; environment values below are opaque.

    try:
        offset = len(DEP_INFO_HEADER)
        (count,) = struct.unpack_from("<I", data, offset)
        offset += 4
        out = bytearray(data[:offset])
        for _ in range(count):
            kind = data[offset]
            offset += 1
            path, offset = _read_bytes(data, offset)
            has_checksum = data[offset]
            offset += 1
            if has_checksum not in (0, 1) or has_checksum:
                return None  # checksum freshness entries are not rewritten
            new_path = _relocate_path(path.decode("utf-8"), rewrites).encode("utf-8")
            out += bytes([kind]) + struct.pack("<I", len(new_path)) + new_path + b"\x00"
        (env_count,) = struct.unpack_from("<I", data, offset)
        offset += 4
        out += struct.pack("<I", env_count)
        for _ in range(env_count):
            key, offset = _read_bytes(data, offset)
            present = data[offset]
            offset += 1
            out += struct.pack("<I", len(key)) + key + bytes([present])
            if present == 1:
                value, offset = _read_bytes(data, offset)
                # Cargo must see the value baked into the linked artifact,
                # not a value that only a later compilation would observe.
                out += struct.pack("<I", len(value)) + value
            elif present != 0:
                return None
        if offset != len(data):
            return None
        return bytes(out)
    except (IndexError, struct.error, UnicodeDecodeError):
        return None


def _copy_preserving(source: Path, destination: Path, data: bytes | None = None) -> None:
    check_operation()
    destination.parent.mkdir(parents=True, exist_ok=True)
    with destination.open("wb") as output:
        if data is None:
            with source.open("rb") as stream:
                while True:
                    check_operation()
                    chunk = stream.read(1 << 20)
                    if not chunk:
                        break
                    output.write(chunk)
        else:
            view = memoryview(data)
            for start in range(0, len(data), 1 << 20):
                check_operation()
                output.write(view[start:start + (1 << 20)])
    if data is None:
        shutil.copystat(source, destination)
    else:
        info = source.stat()
        os.utime(destination, ns=(info.st_atime_ns, info.st_mtime_ns))
        shutil.copymode(source, destination)


def _copy_mirror(source: Path, destination: Path) -> None:
    def check_directory(_path, _names):
        check_operation()
        return ()

    def copy_file(source_path, destination_path):
        _copy_preserving(Path(source_path), Path(destination_path))

    shutil.copytree(source, destination, copy_function=copy_file, ignore=check_directory)


def _metadata_kind(inner: tuple[str, ...]) -> str | None:
    if inner[0] == ".fingerprint" and len(inner) == 3:
        if inner[-1].startswith("dep-"):
            return "binary-dep-info"
        if inner[-1].endswith(".json"):
            return "fingerprint"
    elif inner[0] == "build" and len(inner) == 3:
        if inner[-1] in ("output", "root-output"):
            return inner[-1]
        if inner[-1].endswith(".d") and _BUILD_SCRIPT.fullmatch(inner[-1][:-2]):
            return "depfile"
    elif inner[-1].endswith(".d") and (
        (len(inner) == 1 and inner[0] not in _CARGO_ARTIFACT_TREES)
        or (len(inner) == 2 and inner[0] in ("deps", "examples"))
    ):
        return "depfile"
    return None


def _rewrite_text_metadata(
    raw: bytes, kind: str, rewrites: Mapping[str, str],
    observed_patterns: Collection[re.Pattern[bytes]],
    depfile_pairs: Collection[tuple[re.Pattern[bytes], bytes]],
) -> tuple[bytes, bool]:
    """Return relocatable metadata and whether an observation requires rebuilding."""
    def names_donor(data: bytes) -> bool:
        return any(pattern.search(data) for pattern in observed_patterns)

    if kind == "fingerprint":
        return raw, names_donor(raw)  # JSON can contain compiler observations.
    if kind == "binary-dep-info":
        rewritten = rewrite_dep_info(raw, rewrites)
        return (raw, True) if rewritten is None else (rewritten, names_donor(rewritten))
    if b"\0" in raw:
        return raw, True
    if kind == "depfile":
        try:
            raw.decode("utf-8")
        except UnicodeDecodeError:
            return raw, True
        lines = []
        invalid = False
        for line in raw.splitlines(keepends=True):
            if line.startswith(b"# env-dep:"):
                # Cargo's binary dep-info can omit OUT_DIR and build-script
                # environment values. The rustc record must remain truthful.
                invalid |= names_donor(line)
            elif line.strip() and not line.lstrip().startswith(b"#"):
                # Recognize rustc's "targets: prerequisites" and phony
                # "path:" rules, not arbitrary text bearing a .d suffix.
                if not re.search(rb"(?<!\\):(?=[ \t\r\n]|$)", line):
                    return raw, True
                line = _rewrite_text(line, depfile_pairs)
            lines.append(line)
        return b"".join(lines), invalid

    def relocate(value: bytes) -> bytes:
        path = value.rstrip(b"\r\n")
        return _relocate_path(path.decode("utf-8"), rewrites).encode("utf-8") + value[len(path):]

    try:
        if kind == "root-output":
            rewritten = relocate(raw)
        else:
            lines = []
            for line in raw.splitlines(keepends=True):
                # No generic substitution into rustc-env, link flags, or
                # downstream metadata captured from a real build script.
                if line.startswith((b"cargo:rerun-if-changed=", b"cargo::rerun-if-changed=")):
                    key, value = line.split(b"=", 1)
                    line = key + b"=" + relocate(value)
                lines.append(line)
            rewritten = b"".join(lines)
    except UnicodeDecodeError:
        return raw, True
    return rewritten, names_donor(rewritten)


def _invalid_units(
    source_root: Path, profile: Path, inner: tuple[str, ...],
    by_profile: dict[Path, tuple[dict[str, str], list[str]]],
) -> list[str]:
    fingerprints = profile / ".fingerprint"
    if inner[0] == ".fingerprint":
        return [str(fingerprints / inner[1])]
    if inner[0] == "build" and inner[-1] in ("output", "root-output"):
        return [str(fingerprints / inner[1])]  # Build-script run-unit identity.
    if fingerprints not in by_profile:
        units = {}
        all_units = []
        try:
            _direct_directory(source_root / fingerprints)
            for entry in (source_root / fingerprints).iterdir():
                all_units.append(str(fingerprints / entry.name))
                if (match := _UNIT_HASH.search(entry.name)) is not None:
                    suffix = match[0]
                    # Treat a non-unique suffix as unknown ownership.
                    units[suffix] = entry.name if suffix not in units else ""
        except FileNotFoundError:
            pass
        by_profile[fingerprints] = units, all_units
    units, all_units = by_profile[fingerprints]
    match = _UNIT_HASH.search(Path(inner[-1]).stem)
    owner = units.get(match[0]) if match else None
    if owner:
        return [str(fingerprints / owner)]
    # Uplifted/unrecognized depfile: reject fingerprint reuse for the
    # containing profile rather than depending on an unproven mapping.
    return all_units


def _materialize(
    source_root: Path, destination_root: Path, rewrites: Mapping[str, str] | None,
    *, source_mirror: Path, destination_mirror: Path,
) -> dict[str, object]:
    """Link or copy `source_root` into an empty `destination_root`."""
    observed_patterns = _observation_patterns(rewrites) if rewrites else []
    depfile_pairs = _depfile_pairs(rewrites) if rewrites else []
    stats = {"linked": 0, "linkedBytes": 0, "copied": 0, "copiedBytes": 0, "rewritten": 0,
             "skipped": 0, "symlinks": 0, "invalidUnits": []}
    invalid: set[str] = set()
    by_profile: dict[Path, tuple[dict[str, str], list[str]]] = {}
    locations = ((source_root.resolve(strict=True), destination_root.absolute()),
                 (source_mirror.resolve(strict=True), destination_mirror.absolute()))
    destination_root.mkdir(parents=True, exist_ok=True)
    for relative, path, info in _walk(source_root):
        parts = Path(relative).parts
        uplifted = _is_uplifted_member(parts, path)
        inner = _profile_relative(parts, uplifted=uplifted)
        profile = Path(*parts[:-len(inner)]) if inner else None
        action = classify(relative, uplifted=uplifted)
        metadata = _metadata_kind(inner) if rewrites and inner else None
        if (rewrites and inner and inner[0] == "build" and inner[2:3] == ("out",)
                and (len(inner) > 3 or stat.S_ISLNK(info.st_mode))):
            # A nonempty OUT_DIR may encode its origin in an arbitrary format.
            # Copy its opaque bytes once and force its producer to regenerate.
            invalid.add(str(profile / ".fingerprint" / inner[1]))
        is_directory = stat.S_ISDIR(info.st_mode) or (stat.S_ISLNK(info.st_mode) and path.is_dir())
        if action == "skip" and not is_directory:
            stats["skipped"] += 1
            continue
        target = destination_root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        if stat.S_ISLNK(info.st_mode):
            if metadata:
                invalid.update(_invalid_units(source_root, profile, inner, by_profile))
            _copy_link(path, target, locations)
            stats["symlinks"] += 1
            continue
        if _is_reparse(info):
            raise ValueError(f"unsupported seed reparse point: {path}")
        if stat.S_ISDIR(info.st_mode):
            target.mkdir(exist_ok=True)
            continue
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"unsupported seed file type: {path}")
        size = info.st_size
        if action == "link":
            os.link(path, target)
            stats["linked"] += 1
            stats["linkedBytes"] += size
            continue
        data = None
        if metadata:
            if size > TEXT_MAX_BYTES:
                dirty = True
            else:
                raw = path.read_bytes()
                data, dirty = _rewrite_text_metadata(raw, metadata, rewrites, observed_patterns, depfile_pairs)
                if data != raw:
                    stats["rewritten"] += 1
            if dirty:
                invalid.update(_invalid_units(source_root, profile, inner, by_profile))
        _copy_preserving(path, target, data)
        stats["copied"] += 1
        stats["copiedBytes"] += size
    stats["invalidUnits"] = sorted(invalid)
    return stats


def _invalidate(destination_root: Path, units: set[str]) -> list[str]:
    removed = []
    for unit in sorted(units):
        check_operation()
        fingerprint = destination_root / unit
        if fingerprint.exists() or fingerprint.is_symlink():
            _direct_directory(fingerprint.parent)
            _direct_directory(fingerprint)
            shutil.rmtree(fingerprint)
            removed.append(unit)
    return removed


def _direct_directory(path: Path) -> os.stat_result:
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or _is_reparse(info):
        raise NotADirectoryError(errno.ENOTDIR, "not a direct seed-store directory", str(path))
    return info


def _direct_chain(path: Path) -> None:
    for part in reversed((path, *path.parents)):
        _direct_directory(part)


def _family_name_valid(name: str) -> bool:
    return bool(_FAMILY_NAME.fullmatch(name) and name.strip(".")
                and not name.endswith(".") and not os.path.isreserved(name))


def _context_dir(lane_root: Path, base_lane: str, key: str, *, create: bool = False) -> Path:
    if not _family_name_valid(base_lane) or not _CONTEXT_NAME.fullmatch(key):
        raise ValueError(f"invalid seed family/context: {base_lane!r}/{key!r}")
    root = seeds_root(lane_root.absolute())
    _direct_chain(root.parent)
    for path in (root, root / base_lane, root / base_lane / key):
        if create:
            path.mkdir(exist_ok=True)
        _direct_directory(path)
    return path


def _open_seed_lock(path: Path, *, create: bool, exclusive_create: bool = False) -> int:
    try:
        info = path.lstat()
    except FileNotFoundError:
        if not create:
            raise
    else:
        if not stat.S_ISREG(info.st_mode) or _is_reparse(info):
            raise OSError(f"refusing indirect seed lock: {path}")
    flags = os.O_RDWR | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    if create:
        flags |= os.O_CREAT
    if exclusive_create:
        flags |= os.O_EXCL
    fd = os.open(path, flags, 0o600)
    try:
        info = path.lstat()
        opened = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or _is_reparse(info) or not os.path.samestat(info, opened):
            raise OSError(f"seed lock changed during open: {path}")
    except BaseException:
        os.close(fd)
        raise
    return fd


def _lock_context_fd(fd: int, *, exclusive: bool) -> bool:
    # LockFileEx supports shared readers, unlike msvcrt.locking. The file
    # descriptor is the lease, so closing it (including process exit) unlocks.
    import ctypes
    import msvcrt
    from ctypes import wintypes

    class Overlapped(ctypes.Structure):
        _fields_ = [("Internal", ctypes.c_size_t), ("InternalHigh", ctypes.c_size_t),
                    ("Offset", wintypes.DWORD), ("OffsetHigh", wintypes.DWORD),
                    ("hEvent", wintypes.HANDLE)]

    lock_file = ctypes.WinDLL("kernel32", use_last_error=True).LockFileEx
    lock_file.argtypes = (wintypes.HANDLE, wintypes.DWORD, wintypes.DWORD,
                          wintypes.DWORD, wintypes.DWORD, ctypes.POINTER(Overlapped))
    lock_file.restype = wintypes.BOOL
    flags = (2 if exclusive else 0) | 1  # EXCLUSIVE / FAIL_IMMEDIATELY
    position = Overlapped()
    if lock_file(msvcrt.get_osfhandle(fd), flags, 0, 1, 0, ctypes.byref(position)):
        return True
    error = ctypes.get_last_error()
    if error == 33:  # ERROR_LOCK_VIOLATION
        return False
    raise ctypes.WinError(error)


@contextmanager
def _context_lock(
    context: Path, *, exclusive: bool, wait: bool, create: bool, check_cancelled: bool = True,
    name: str = _CONTEXT_LOCK_NAME,
) -> Iterator[bool]:
    _direct_chain(context)
    fd = _open_seed_lock(context / name, create=create)
    try:
        while True:
            if check_cancelled:
                check_operation()
            acquired = _lock_context_fd(fd, exclusive=exclusive)
            if acquired or not wait:
                yield acquired
                return
            time.sleep(0.05)
    finally:
        os.close(fd)


def _managed_record(
    generation: Path, lane_root: Path, *, for_pruning: bool = False,
) -> dict[str, object] | None:
    generation_name = generation.name.removeprefix(_RETIRED_PREFIX) if for_pruning else generation.name
    identity = _GENERATION_NAME.fullmatch(generation_name)
    if identity is None:
        return None
    try:
        _direct_directory(generation)
        contents = {entry.name for entry in generation.iterdir()}
        if not contents <= {"target", "mirror", "seed.json", _STAGING_OWNER_NAME}:
            return None
        if _STAGING_OWNER_NAME in contents:
            owner = (generation / _STAGING_OWNER_NAME).lstat()
            if not stat.S_ISREG(owner.st_mode) or _is_reparse(owner):
                return None
        for name in contents & {"target", "mirror"}:
            _direct_directory(generation / name)
        metadata = generation / "seed.json"
        info = metadata.lstat()
        if not stat.S_ISREG(info.st_mode) or _is_reparse(info):
            return None
        record = json.loads(metadata.read_text(encoding="utf-8"))
    except (FileNotFoundError, NotADirectoryError, ValueError):
        return None
    if (not isinstance(record, dict) or record.get("complete") is not True
            or type(record.get("format")) is not int):
        return None
    format_version = record["format"]
    if _STAGING_OWNER_NAME in contents and format_version != SEED_FORMAT:
        return None
    if not {"target", "mirror"} <= contents and not (for_pruning and format_version in _PRUNABLE_SEED_FORMATS):
        return None  # A partially removed modern record may be pruned, but not used.
    created = record.get("createdNs")
    build_context = record.get("buildContext")
    target_name = record.get("sourceTarget")
    mirror_name = record.get("sourceMirror")
    mirror_state = record.get("mirrorState")
    if (
        type(created) is not int or created < int(identity[1])
        or not isinstance(build_context, dict) or context_key(build_context) != generation.parent.name
        or not isinstance(target_name, str) or not isinstance(mirror_name, str)
        or not isinstance(mirror_state, dict) or not isinstance(record.get("target"), dict)
    ):
        return None
    target = Path(target_name)
    mirror = Path(mirror_name)
    base = generation.parent.parent.name
    if (not target.is_absolute() or target.parent != lane_root.absolute()
            or not re.fullmatch(rf"{re.escape(base)}(?:-[0-9]+)?", target.name)
            or not mirror.is_absolute() or mirror_state.get("targetDir") != target_name):
        return None
    if format_version == SEED_FORMAT or (for_pruning and format_version in _PRUNABLE_SEED_FORMATS):
        if (identity[3] is None or created != int(identity[1])
                or record.get("generation") != generation_name
                or record.get("baseLane") != generation.parent.parent.name):
            return None
    elif not (for_pruning and record.get("format") == 1 and identity[3] is None):
        return None
    return record


def _generations(context: Path) -> Iterator[Path]:
    for path in context.iterdir():
        if _GENERATION_NAME.fullmatch(path.name):
            yield path


def _abandoned_stage(path: Path, cutoff_ns: int) -> bool:
    """A populated staging tree is eligible only after the publisher lease dies."""
    try:
        _direct_directory(path)
        owner = path / _STAGING_OWNER_NAME
        # Publishers lock the empty owner before writing it; a planner must
        # not contend with that creation window.
        info = owner.lstat()
        if not stat.S_ISREG(info.st_mode) or _is_reparse(info) or not 0 < info.st_size <= 1024:
            return False
        fd = _open_seed_lock(owner, create=False)
    except (FileNotFoundError, NotADirectoryError):
        return False
    try:
        if not _lock_context_fd(fd, exclusive=True):
            return False
        try:
            record = json.loads(os.read(fd, 1025))
        except (UnicodeError, ValueError):
            return False
        if not isinstance(record, dict):
            return False
        created = record.get("createdNs")
        if (record.get("stage") != path.name or record.get("family") != path.parent.parent.name
                or record.get("context") != path.parent.name or type(created) is not int
                or not 0 < created < cutoff_ns):
            return False
        contents = {entry.name for entry in path.iterdir()}
        if not contents <= {"target", "mirror", "seed.json", _STAGING_OWNER_NAME}:
            return False
        for name in contents & {"target", "mirror"}:
            _direct_directory(path / name)
        return True
    except (FileNotFoundError, NotADirectoryError):
        return False
    finally:
        os.close(fd)


def _find_template(context: Path, lane_root: Path, build_context: Mapping[str, object]) -> Path | None:
    for generation in sorted(_generations(context), key=lambda path: path.name, reverse=True):
        try:
            record = _managed_record(generation, lane_root)
        except OSError:
            continue
        if record is not None and record["buildContext"] == build_context:
            return generation
    return None


def latest_template(lane_root: Path, base_lane: str, build_context: Mapping[str, object]) -> Path | None:
    """Unleased availability hint only; consume templates through template_lease."""
    try:
        context = _context_dir(lane_root, base_lane, context_key(build_context))
        lock = (context / _CONTEXT_LOCK_NAME).lstat()
        if not stat.S_ISREG(lock.st_mode) or _is_reparse(lock):
            return None
        return _find_template(context, lane_root, build_context)
    except OSError:
        return None


@contextmanager
def template_lease(
    lane_root: Path, base_lane: str, build_context: Mapping[str, object],
) -> Iterator[Path | None]:
    """Hold a generation against retirement/pruning until its consumer is done."""
    try:
        context = _context_dir(lane_root, base_lane, context_key(build_context))
    except (FileNotFoundError, NotADirectoryError):
        yield None
        return
    # V2 cannot be published without creating the context lock. Avoid
    # taking a write side effect on empty/legacy-only contexts.
    if not (context / _CONTEXT_LOCK_NAME).exists():
        yield None
        return
    with _context_lock(context, exclusive=False, wait=True, create=False):
        yield _find_template(context, lane_root, build_context)


def template_age_seconds(template: Path) -> float:
    """Read the age of a template held by template_lease."""
    record = json.loads((template / "seed.json").read_text(encoding="utf-8"))
    return (time.time_ns() - int(record["createdNs"])) / 1e9


@contextmanager
def _pin_delete_parent(path: Path) -> Iterator[None]:
    """Prevent a replaced ancestor from redirecting a destructive operation."""
    parts = tuple(reversed((path, *path.parents)))
    import ctypes
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    open_directory = kernel.CreateFileW
    open_directory.argtypes = (wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p,
                               wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE)
    open_directory.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.CloseHandle.restype = wintypes.BOOL
    invalid_handle = ctypes.c_void_p(-1).value

    share_read_write = 0x00000003
    open_existing = 3
    directory_no_follow = 0x02000000 | 0x00200000  # BACKUP_SEMANTICS / OPEN_REPARSE_POINT
    with ExitStack() as stack:
        for part in parts:
            # Deny delete sharing while preserving READ/WRITE sharing.
            # OPEN_REPARSE_POINT opens a link itself, never its destination.
            handle = open_directory(str(part), 0, share_read_write, None, open_existing,
                                    directory_no_follow, None)
            if handle == invalid_handle:
                raise ctypes.WinError(ctypes.get_last_error())
            stack.callback(kernel.CloseHandle, handle)
            _direct_directory(part)
        yield None


def _detach_generation(path: Path, lane_root: Path) -> Path | None:
    """Move an owned generation out of the reader namespace under its context lease."""
    if not _GENERATION_NAME.fullmatch(path.name):
        return None
    with _pin_delete_parent(path.parent):
        try:
            identified = _direct_directory(path)
        except (FileNotFoundError, NotADirectoryError):
            return None
        if _managed_record(path, lane_root, for_pruning=True) is None:
            return None
        if not os.path.samestat(identified, _direct_directory(path)):
            raise OSError(f"seed generation changed before retirement: {path}")
        return path.rename(path.with_name(_RETIRED_PREFIX + path.name))


def _remove_generation(path: Path, lane_root: Path, *, stage_cutoff_ns: int | None = None) -> bool:
    """Recheck ownership under the retirement lease (context lease for abandoned stages)."""
    staging = _STAGING_NAME.fullmatch(path.name) is not None
    if not staging and not path.name.startswith(_RETIRED_PREFIX):
        return False  # Never recursively delete a path readers can acquire.
    with _pin_delete_parent(path.parent):
        try:
            identified = _direct_directory(path)
        except (FileNotFoundError, NotADirectoryError):
            return False
        if staging:
            if stage_cutoff_ns is None or not _abandoned_stage(path, stage_cutoff_ns):
                return False
        elif _managed_record(path, lane_root, for_pruning=True) is None:
            return False
        with _pin_delete_parent(path):
            if not os.path.samestat(identified, _direct_directory(path)):
                raise OSError(f"seed generation changed before deletion: {path}")
            # Keep the ownership record while payload cleanup can still fail.
            for name in ("target", "mirror"):
                payload = path / name
                try:
                    _direct_directory(payload)
                except FileNotFoundError:
                    continue
                shutil.rmtree(payload)
            # Keep the applicable ownership marker until payload removal and
            # deletion of the other record have completed.
            records = ("seed.json", _STAGING_OWNER_NAME) if staging else (_STAGING_OWNER_NAME, "seed.json")
            for name in records:
                (path / name).unlink(missing_ok=True)
        path.rmdir()
        try:
            path.lstat()
        except FileNotFoundError:
            return True
        raise OSError(f"seed generation remains after deletion: {path}")


def _external_v8_seed_link(lane: Path, mirror: Path) -> Path | None:
    """Find a recognized, nonrelocatable Cargo profile link without following it."""
    from scripts.build.managed_cargo.locking import _is_v8_gn_source_link

    _direct_directory(lane)
    roots = (lane.resolve(strict=True), mirror.resolve(strict=True))

    def direct_children(parent: Path) -> Iterator[Path]:
        for child in parent.iterdir():
            check_operation()
            info = child.lstat()
            if stat.S_ISDIR(info.st_mode) and not _is_reparse(info):
                yield child

    def external_link(profile: Path) -> Path | None:
        link = profile / "gn_root"
        if _is_v8_gn_source_link(link) and not any(
            _lexical_link_target(link).is_relative_to(root) for root in roots
        ):
            return link
        return None

    for directory in direct_children(lane):
        # A profile may be directly under the target or under a target triple.
        if (link := external_link(directory)) is not None:
            return link
        for profile in direct_children(directory):
            if (link := external_link(profile)) is not None:
                return link
    return None


def snapshot_template(
    *, lane: Path, mirror: Path, mirror_state: Mapping[str, object], build_context: Mapping[str, object],
    lane_root: Path, base_lane: str, refresh_after_seconds: float | None,
) -> dict[str, object] | None:
    """Publish only when still needed, without blocking seed consumers during staging."""
    check_operation()
    if (
        lane.parent != lane_root.absolute()
        or not re.fullmatch(rf"{re.escape(base_lane)}(?:-[0-9]+)?", lane.name)
        or not mirror.is_absolute()
        or mirror_state.get("targetDir") != str(lane)
    ):
        raise ValueError("seed snapshot source does not match its owning lane")
    context = _context_dir(lane_root, base_lane, context_key(build_context), create=True)
    fd = _open_seed_lock(context / _REFRESH_LOCK_NAME, create=True)
    try:
        if not _lock_context_fd(fd, exclusive=True):
            return None  # Another independent lane owns this optional refresh.
        with _context_lock(context, exclusive=False, wait=True, create=True):
            template = _find_template(context, lane_root, build_context)
            if template is not None and (
                refresh_after_seconds is None or template_age_seconds(template) < refresh_after_seconds
            ):
                return None
        if (v8_link := _external_v8_seed_link(lane, mirror)) is not None:
            # Never follow the external dependency or seed artifacts that may
            # retain build-script metadata for that nonrelocatable link.
            raise ValueError(f"external V8 gn_root link cannot be seeded: {v8_link}")
        return _snapshot_template(
            lane=lane, mirror=mirror, mirror_state=mirror_state, build_context=build_context,
            lane_root=lane_root, base_lane=base_lane, context=context,
        )
    finally:
        os.close(fd)


def _snapshot_template(
    *, lane: Path, mirror: Path, mirror_state: Mapping[str, object], build_context: Mapping[str, object],
    lane_root: Path, base_lane: str, context: Path,
) -> dict[str, object]:
    started = time.perf_counter()
    # Consumers hold the context lock only while reading; publish and prune
    # serialize there and the staging owner protects this private payload.
    staging = context / f".seed-stage-{uuid.uuid4().hex}.tmp"
    staging.mkdir(mode=0o700)
    stage_fd = None
    try:
        stage_fd = _open_seed_lock(staging / _STAGING_OWNER_NAME, create=True, exclusive_create=True)
        if not _lock_context_fd(stage_fd, exclusive=True):
            raise OSError(f"could not acquire new seed staging lease: {staging}")
        with os.fdopen(stage_fd, "wb", closefd=False) as owner:
            owner.write(json.dumps({
                "stage": staging.name, "context": context.name, "family": base_lane, "createdNs": time.time_ns(),
            }).encode("utf-8"))
            owner.flush()
            os.fsync(stage_fd)
        target_stats = _materialize(lane, staging / "target", None,
                                    source_mirror=mirror, destination_mirror=staging / "mirror")
        _copy_mirror(mirror, staging / "mirror")
        with _context_lock(context, exclusive=True, wait=True, create=True, name=_RETIRE_LOCK_NAME):
            detached = []
            errors = []
            with _context_lock(context, exclusive=True, wait=True, create=True):
                existing = list(_generations(context))
                created = time.time_ns()
                generation = f"{created}-{os.getpid()}-{uuid.uuid4().hex}"
                final = context / generation
                record = {
                    "format": SEED_FORMAT, "complete": True, "createdNs": created,
                    "generation": generation, "baseLane": base_lane,
                    "sourceTarget": str(lane), "sourceMirror": str(mirror), "buildContext": build_context,
                    "mirrorState": dict(mirror_state), "target": target_stats,
                }
                (staging / "seed.json").write_text(json.dumps(record), encoding="utf-8")
                check_operation()
                # Windows cannot rename a tree containing the open lease file.
                # Under the context lock, closing is safe even if publication fails.
                os.close(stage_fd)
                stage_fd = None
                staging.rename(final)  # the atomic publication point
                for older in existing:
                    check_operation()
                    try:
                        retired = _detach_generation(older, lane_root)
                        if retired is not None:
                            detached.append(retired)
                    except OSError as error:
                        errors.append(f"{older}: {error}")
            # Readers can acquire the new generation now. A stopped or failed
            # cleanup leaves an owned, non-consumable generation for pruning.
            for retired in detached:
                check_operation()
                try:
                    _remove_generation(retired, lane_root)
                except OSError as error:
                    errors.append(f"{retired}: {error}")
            if errors:
                record["retirementErrors"] = errors
    except BaseException as error:
        try:
            if os.path.lexists(staging):
                # Keep normal failure cleanup. If already stopping, do not
                # queue behind a consumer: abandoned-stage pruning can use
                # the stage record after this owner closes the lease.
                stopping = isinstance(error, (CancelledError, KeyboardInterrupt, OperationDeadlineExceeded))
                with _context_lock(context, exclusive=True, wait=not stopping, create=True,
                                   check_cancelled=not stopping) as acquired:
                    if acquired:
                        if stage_fd is not None:
                            os.close(stage_fd)
                            stage_fd = None
                        if os.path.lexists(staging):
                            _direct_chain(staging)
                            shutil.rmtree(staging)
                    else:
                        error.add_note(f"Seed staging remains owned for pruning: {staging}")
        except (OSError, CancelledError) as cleanup_error:
            error.add_note(f"Could not remove partial seed staging {staging}: {cleanup_error}")
        raise
    finally:
        if stage_fd is not None:
            os.close(stage_fd)
    record["path"] = str(final)
    record["snapshotMs"] = round((time.perf_counter() - started) * 1000, 1)
    return record


def _seed_contexts(lane_root: Path) -> Iterator[Path]:
    root = seeds_root(lane_root.absolute())
    try:
        _direct_chain(root)
    except (FileNotFoundError, NotADirectoryError):
        return
    for family in root.iterdir():
        if not _family_name_valid(family.name):
            continue
        try:
            _direct_directory(family)
        except (FileNotFoundError, NotADirectoryError):
            continue
        for context in family.iterdir():
            if not _CONTEXT_NAME.fullmatch(context.name):
                continue
            try:
                _direct_directory(context)
            except (FileNotFoundError, NotADirectoryError):
                continue
            yield context


def _expired_generations(context: Path, lane_root: Path, cutoff_ns: int) -> Iterator[Path]:
    for path in context.iterdir():
        if _STAGING_NAME.fullmatch(path.name):
            if _abandoned_stage(path, cutoff_ns):
                yield path
        elif _GENERATION_NAME.fullmatch(path.name.removeprefix(_RETIRED_PREFIX)):
            record = _managed_record(path, lane_root, for_pruning=True)
            if record is not None and (path.name.startswith(_RETIRED_PREFIX) or record["createdNs"] < cutoff_ns):
                yield path


def prune_template_plan(lane_root: Path, max_age_days: float) -> list[str]:
    """Return expired generations/staging and unfinished retirements, without writes."""
    cutoff_ns = time.time_ns() - int(max_age_days * 86400 * 1e9)
    return sorted(str(path) for context in _seed_contexts(lane_root)
                  for path in _expired_generations(context, lane_root, cutoff_ns))


def prune_templates(
    lane_root: Path, max_age_days: float, *, dry_run: bool = False,
    candidates: Collection[str] | None = None, failures: list[str] | None = None,
) -> list[str]:
    """Release only expired, owned seed data; report actual delete failures."""
    selected = set(candidates if candidates is not None else prune_template_plan(lane_root, max_age_days))
    if dry_run:
        return sorted(selected if candidates is None else selected.intersection(
            prune_template_plan(lane_root, max_age_days)
        ))
    errors = [] if failures is None else failures
    cutoff_ns = time.time_ns() - int(max_age_days * 86400 * 1e9)
    removed = []
    by_context: dict[Path, set[Path]] = {}
    root = seeds_root(lane_root.absolute())
    for spelling in sorted(selected):
        path = Path(spelling)
        context = path.parent
        if (context.parent.parent == root and _FAMILY_NAME.fullmatch(context.parent.name)
                and _CONTEXT_NAME.fullmatch(context.name)
                 and (_GENERATION_NAME.fullmatch(path.name.removeprefix(_RETIRED_PREFIX))
                      or _STAGING_NAME.fullmatch(path.name))):
            by_context.setdefault(context, set()).add(path)
    for context, planned in by_context.items():
        try:
            owned_context = _context_dir(lane_root, context.parent.name, context.name)
            with _context_lock(owned_context, exclusive=True, wait=False, create=True,
                               name=_RETIRE_LOCK_NAME) as retiring:
                if not retiring:
                    errors.append(f"{context}: seed retirement is in use")
                    continue
                detached = []
                with _context_lock(owned_context, exclusive=True, wait=False, create=True) as acquired:
                    if not acquired:
                        errors.append(f"{context}: seed generation is in use")
                        continue
                    for path in sorted(planned):
                        check_operation()
                        try:
                            if _STAGING_NAME.fullmatch(path.name):
                                if _remove_generation(path, lane_root, stage_cutoff_ns=cutoff_ns):
                                    removed.append(str(path))
                            elif path.name.startswith(_RETIRED_PREFIX):
                                detached.append((path, path))
                            else:
                                record = _managed_record(path, lane_root, for_pruning=True)
                                if record is not None and record["createdNs"] < cutoff_ns:
                                    retired = _detach_generation(path, lane_root)
                                    if retired is not None:
                                        detached.append((path, retired))
                        except OSError as error:
                            errors.append(f"{path}: {error}")
                for path, retired in detached:
                    check_operation()
                    try:
                        if _remove_generation(retired, lane_root):
                            removed.append(str(path))
                    except OSError as error:
                        errors.append(f"{retired}: {error}")
        except (FileNotFoundError, NotADirectoryError):
            continue
        except OperationDeadlineExceeded:
            raise
        except OSError as error:
            errors.append(f"{context}: {error}")
    if failures is None and errors:
        raise OSError(f"seed cleanup incomplete: {errors}")
    return removed


def _remove_seed_entry(path: Path) -> None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return
    if stat.S_ISDIR(info.st_mode):
        if _is_reparse(info):  # Remove a junction's entry, not its target.
            path.rmdir()
        else:
            shutil.rmtree(path)
    else:
        path.unlink()


NATIVE_RECOVERY_SOURCE = Path(__file__).with_name("lane_seed_recovery.rs")


@contextmanager
def seed_recovery(env: Mapping[str, str], cwd: Path, lane: Path):
    """Load the native gate into the existing lane owner, never a child owner."""
    import _ctypes
    import ctypes

    compiler = shutil.which("rustc.exe", path=env.get("PATH"))
    if compiler is None:
        raise OSError("legacy Cargo lane seed recovery requires an installed rustc.exe")
    if not NATIVE_RECOVERY_SOURCE.is_file() or NATIVE_RECOVERY_SOURCE.is_symlink():
        raise OSError(f"missing or indirect lane seed recovery source: {NATIVE_RECOVERY_SOURCE}")
    # An installed adapter may live in read-only site-packages. Its caller
    # already owns this managed lane root; no writes to the package are needed.
    if NATIVE_RECOVERY_SOURCE.parent.name == "kdr_build_shared":
        local = lane.parent / ".local"
    else:
        local = BUILD_ROOT.parent
    _direct_chain(local.parent)
    scratch = local / "scratch"
    for directory in (local, scratch):
        directory.mkdir(exist_ok=True)
        _direct_directory(directory)
    with tempfile.TemporaryDirectory(prefix="lane-seed-", dir=scratch) as directory:
        library = Path(directory) / "kdr_lane_seed_recovery.dll"
        result = run_finite(
            [compiler, "--edition=2024", "--crate-type=cdylib", "-C", "panic=abort",
             str(NATIVE_RECOVERY_SOURCE), "-o", str(library)],
            cwd=cwd, env=env, timeout=120,
        )
        if result.returncode != 0:
            raise OSError(f"could not compile native lane seed recovery: {result.stdout.strip()}")
        native = ctypes.WinDLL(str(library))
        try:
            dispatch = native.kdr_lane_seed_recovery
            dispatch.argtypes = [ctypes.c_uint32, ctypes.c_wchar_p, ctypes.c_size_t,
                                 ctypes.c_wchar_p, ctypes.c_size_t]
            dispatch.restype = ctypes.c_uint32

            def advance(action: str, lane: Path, state: Path) -> None:
                lane, state = str(lane), str(state)
                lane_len = len(lane.encode("utf-16-le", errors="surrogatepass")) // 2
                state_len = len(state.encode("utf-16-le", errors="surrogatepass")) // 2
                code = dispatch({"recover": 0, "begin": 1, "commit": 2, "clear-child": 3}[action],
                                lane, lane_len, state, state_len)
                if code:
                    error = ctypes.WinError(code)
                    raise OSError(error.errno, f"native lane seed {action}: {error.strerror}; mirror state {state}",
                                  lane, code)

            yield advance
        finally:
            _ctypes.FreeLibrary(native._handle)


def seed_lane(*, template: Path, lane: Path, mirror: Path, mirror_state_path: Path,
              gate) -> dict[str, object]:
    """Populate a cold lane; the caller holds the lane reservation and template lease."""
    check_operation()
    started = time.perf_counter()
    root = template.parents[2]
    record = _managed_record(template, root.with_name(root.name.removesuffix("-seeds")))
    if record is None:
        raise ValueError(f"invalid or retired seed template: {template}")
    rewrites = {
        old: new for old, new in ((record["sourceTarget"], str(lane)), (record["sourceMirror"], str(mirror)))
        if os.path.normcase(old) != os.path.normcase(new)
    }
    gate("begin", lane, mirror_state_path)
    for child in list(lane.iterdir()) if lane.exists() else []:
        check_operation()
        gate("clear-child", child, mirror_state_path)
    stats = _materialize(template / "target", lane, rewrites,
                         source_mirror=template / "mirror", destination_mirror=mirror)
    check_operation()
    _remove_seed_entry(mirror)
    _copy_mirror(template / "mirror", mirror)
    check_operation()
    state = dict(record["mirrorState"])
    state["targetDir"] = str(lane)
    write_json_atomic(mirror_state_path, state)
    invalidated = _invalidate(lane, set(stats["invalidUnits"]))
    gate("commit", lane, mirror_state_path)
    return {"template": str(template), "templateCreatedNs": record["createdNs"],
            "sourceTarget": record["sourceTarget"], **{k: v for k, v in stats.items() if k != "invalidUnits"},
            "invalidatedUnits": invalidated, "seedMs": round((time.perf_counter() - started) * 1000, 1)}
