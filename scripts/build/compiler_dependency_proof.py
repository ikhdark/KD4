"""Record Cargo's aggregate dependency inventory for an owned build artifact."""

from __future__ import annotations

import hashlib
import json
import os
import re
import stat
from pathlib import Path

from scripts.common.atomic_json import write_bytes_atomic

# The only non-Git directory explicitly watched by the KDA build script.
_DIRECTORY_WATCHES = {"src"}
_GIT_FILE_WATCHES = {".git/HEAD", ".git/index", ".git/packed-refs", ".git/reftable/tables.list"}
_RECORD_DIRECTORY = Path(".kda/analyzer-dependencies/v1")
_MAX_PROOF_BYTES = 1024 * 1024  # Consumer limit in src/compiler_dependency_proof.rs.
_MAX_DEPFILE_BYTES = 8 * 1024 * 1024


def _cargo_dependency_rule(data: bytes) -> tuple[str, list[str]]:
    """Decode Cargo's one-target Make rule, not arbitrary Make syntax."""
    rule = data.decode("utf-8").replace("\r\n", "\n")
    if not rule.endswith("\n"):
        raise ValueError("Cargo depfile has no terminating newline")
    # A single backslash followed by a physical newline continues the rule.
    # Do not guess the meaning of repeated backslashes before newlines.
    rule = re.sub(r"(?<!\\)\\\n", " ", rule[:-1])
    if any(ord(char) < 32 and char != "\t" or ord(char) == 127 for char in rule):
        raise ValueError("Cargo depfile contains multiple rules or control characters")

    target = None
    words: list[str] = []
    token: list[str] = []
    index = 0
    while index < len(rule):
        char = rule[index]
        following = rule[index + 1 : index + 2]
        index += 1
        if char in (" ", "\t"):
            if token:
                words.append("".join(token))
                token.clear()
            continue
        if char == "\\":
            if following in (" ", "\t", "#", ":", "\\"):
                token.append(following)
                index += 1
            elif os.name == "nt" and following:
                # Cargo writes native Windows separators alongside escaped
                # spaces and paths using forward slashes.
                token.append(char)
            else:
                raise ValueError("unsupported backslash in Cargo depfile")
            continue
        if char == "$" and following == "$":
            token.append(char)
            index += 1
            continue
        if char == ":":
            if (
                os.name == "nt"
                and len(token) == 1
                and token[0] in "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
                and following in ("/", "\\")
            ):
                token.append(char)
                continue
            if token:
                words.append("".join(token))
                token.clear()
            if target is not None or len(words) != 1:
                raise ValueError("Cargo depfile must contain exactly one target rule")
            target = words.pop()
            continue
        if char in "#$;|=%*?[]":
            raise ValueError(f"unsupported Make syntax in Cargo depfile: {char!r}")
        token.append(char)

    if token:
        words.append("".join(token))
    if target is None or not words:
        raise ValueError("Cargo depfile must contain a target and at least one prerequisite")
    return target, words


def _absolute_path(word: str) -> Path:
    path = Path(word)
    if (
        not path.is_absolute()
        or ".." in path.parts
        or (os.name != "nt" and "\\" in word)
        or (os.name == "nt" and any(":" in part for part in path.parts[1:]))
    ):
        raise ValueError(f"unrecognized absolute Cargo path: {word!r}")
    return path


def _git_branch_watch(root: Path) -> str | None:
    # build.rs watches the symbolic HEAD ref (or its nearest existing
    # ancestor for a packed ref). Do not classify all refs as metadata.
    head_path = root / ".git/HEAD"
    if head_path.resolve(strict=True).parts != head_path.parts:
        raise ValueError("Git HEAD watch uses an aliased path")
    head_state = _file_state(head_path, head_path.lstat())
    with head_path.open("rb") as stream:
        opened = _open_state(head_path, stream, head_state)
        head = stream.read().decode("utf-8")
        _require_state(head_path, os.fstat(stream.fileno()), opened)
    _require_state(head_path, head_path.lstat(), head_state)
    head = head.removesuffix("\n").removesuffix("\r")
    if not head.startswith("ref: refs/"):
        return None
    parts = head.removeprefix("ref: ").split("/")
    if any(
        part in ("", ".", "..") or any(c in "\\:" or ord(c) <= 32 for c in part)
        for part in parts
    ):
        raise ValueError("unrecognized symbolic Git HEAD watch")
    git_dir = root / ".git"
    watch = git_dir.joinpath(*parts)
    while True:
        try:
            watch.stat()
        except FileNotFoundError:
            if watch == git_dir:
                raise
            watch = watch.parent
        else:
            return watch.relative_to(root).as_posix()


def _dependency_paths(root: Path, prerequisites: list[str]) -> list[str]:
    dependencies = set()
    branch_watch = None
    read_branch_watch = False
    for word in prerequisites:
        path = _absolute_path(word)
        if not path.is_relative_to(root):
            raise ValueError(f"Cargo dependency is outside the repository: {path}")
        resolved = path.resolve(strict=True)
        if path != resolved or resolved.parts[: len(root.parts)] != root.parts:
            raise ValueError(f"Cargo dependency uses an aliased or extra-root path: {path}")
        relative = resolved.relative_to(root)
        name = relative.as_posix()
        mode = resolved.stat().st_mode
        regular = stat.S_ISREG(mode)
        directory = stat.S_ISDIR(mode)
        if relative.parts and relative.parts[0] == ".git":
            if regular and name in _GIT_FILE_WATCHES:
                continue
            if not read_branch_watch:
                branch_watch = _git_branch_watch(root)
                read_branch_watch = True
            if name == branch_watch and (regular or directory):
                continue
            raise ValueError(f"unrecognized Git dependency: {path}")
        if directory and name in _DIRECTORY_WATCHES:
            continue
        if not regular or ":" in name:
            raise ValueError(f"Cargo dependency is not a canonical regular file: {path}")
        dependencies.add(name)
    if not dependencies:
        raise ValueError("Cargo depfile contains no repository file dependencies")
    return sorted(dependencies)


def _file_state(path: Path, info: os.stat_result) -> tuple[int, ...]:
    if not stat.S_ISREG(info.st_mode):
        raise ValueError(f"not a regular file: {path}")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _require_state(path: Path, info: os.stat_result, expected: tuple[int, ...]) -> None:
    if _file_state(path, info) != expected:
        raise ValueError(f"file changed during compiler dependency collection: {path}")


def _open_state(path: Path, stream, path_state: tuple[int, ...]) -> tuple[int, ...]:
    state = _file_state(path, os.fstat(stream.fileno()))
    # Windows path stat and descriptor stat expose different ctime semantics.
    # Match their stable file identity, size and write time, then check each
    # observation against its own ctime for the duration of collection.
    if state[:4] != path_state[:4]:
        raise ValueError(f"opened a different compiler dependency file: {path}")
    return state


def publish_compiler_dependency_proof(root: Path, executable: Path) -> Path:
    """Use only the exact artifact selected and held stable by the Cargo owner.

    The caller must supply the executable reported by its just-successful
    build and serialize collection with it. The sibling rule is Cargo's
    aggregate filesystem inventory, not a source digest, toolchain or
    environment inventory, or independent attestation of build ownership.
    """
    root = _absolute_path(str(root)).resolve(strict=True)
    if not root.is_dir():
        raise ValueError(f"repository root is not a directory: {root}")
    executable = _absolute_path(str(executable))
    if executable.name not in {"cargo-kda", "cargo-kda.exe"}:
        raise ValueError(f"not a cargo-kda artifact path: {executable}")
    depfile = executable.with_suffix(".d")
    resolved_executable = executable.resolve(strict=True)
    resolved_depfile = depfile.resolve(strict=True)
    if (
        executable != resolved_executable
        or depfile != resolved_depfile
        or resolved_depfile.parts != resolved_executable.with_suffix(".d").parts
    ):
        raise ValueError("Cargo executable and sibling depfile must not use aliased paths")

    executable_state = _file_state(executable, executable.lstat())
    depfile_state = _file_state(depfile, depfile.lstat())
    with depfile.open("rb") as stream:
        opened = _open_state(depfile, stream, depfile_state)
        data = stream.read(_MAX_DEPFILE_BYTES + 1)
        if len(data) > _MAX_DEPFILE_BYTES:
            raise ValueError("Cargo depfile exceeds the supported 8 MiB limit")
        target, prerequisites = _cargo_dependency_rule(data)
        _require_state(depfile, os.fstat(stream.fileno()), opened)
    target_path = _absolute_path(target)
    if target_path != executable or target_path.resolve(strict=True).parts != resolved_executable.parts:
        raise ValueError(f"Cargo depfile target does not match the selected executable: {target!r}")
    dependencies = _dependency_paths(root, prerequisites)

    digest = hashlib.sha256()
    with executable.open("rb") as stream:
        opened = _open_state(executable, stream, executable_state)
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
        _require_state(executable, os.fstat(stream.fileno()), opened)
    binary_sha256 = digest.hexdigest()

    destination = root / _RECORD_DIRECTORY / f"{binary_sha256}.json"
    if destination.parent.resolve().parts != destination.parent.parts:
        raise ValueError("compiler dependency record directory uses an aliased path")
    payload = {
        "schema_version": 1,
        "binary_sha256": binary_sha256,
        "dependencies": dependencies,
    }
    encoded = (json.dumps(payload, indent=2, sort_keys=True) + "\n").encode("utf-8")
    if len(encoded) > _MAX_PROOF_BYTES:
        raise ValueError("compiler dependency record exceeds the 1 MiB reader limit")
    _require_state(depfile, depfile.lstat(), depfile_state)
    _require_state(executable, executable.lstat(), executable_state)
    try:
        write_bytes_atomic(destination, encoded, exclusive=True)
    except FileExistsError:
        # Cargo can report an already-built binary. Never overwrite or accept
        # a record on digest alone: rederive from this build's entire rule.
        previous_state = _file_state(destination, destination.lstat())
        with destination.open("rb") as stream:
            opened = _open_state(destination, stream, previous_state)
            if stream.read(len(encoded) + 1) != encoded:
                raise ValueError(f"conflicting compiler dependency record: {destination}")
            _require_state(destination, os.fstat(stream.fileno()), opened)
        _require_state(destination, destination.lstat(), previous_state)
    return destination

