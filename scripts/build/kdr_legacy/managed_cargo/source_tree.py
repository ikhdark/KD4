"""Capture build source manifests, pin inputs, and synchronize source mirrors."""

from __future__ import annotations

import atexit
import base64
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import contextvars
from contextvars import ContextVar
import hashlib
import inspect
import json
import os
from pathlib import Path
import re
import stat
import tempfile
from threading import Lock
import time
import tomllib
from typing import Callable
from typing import Iterator
from typing import Mapping
from typing import Sequence
import unicodedata

from scripts import build_checkout_root
from scripts.common.process_owner import check_operation
from scripts.common.atomic_json import write_bytes_atomic, write_json_atomic
from scripts.common.owned_files import owned_file

from .cargo_command import _cargo_subcommand_index
from .locking import _try_acquire_binary_file_lock
from .paths import (
    _is_warm_lane_dir,
    _lane_path_observation,
    _observation_is_indirect,
    BUILD_ROOT,
    BYTES_PER_MIB,
    STORAGE_CHECKOUT,
    source_root_identity,
)


# Sealed snapshots share one warm lane through a content-synced mirror. Only
# content-changed files are rewritten, after the lane's last build ended, so
# Cargo's mtime freshness stays sound across snapshots whatever their mtimes.
SOURCE_MIRROR_MODES = ("auto", "always", "never")
SOURCE_MIRRORS_ROOT_ENV = "CODEX_CARGO_LANE_SOURCE_MIRRORS_ROOT"
SOURCE_MIRROR_SUBCOMMANDS = frozenset({"build", "b", "check", "c", "rustc", "clippy", "doc", "d"})
# Compiled inputs: codex-rs and its vendored path dependencies, plus root-level
# toolchain/configuration that rustup and Cargo discover from the build cwd.
SOURCE_TREE_DIRS = ("codex-rs", "third_party", ".cargo")
SOURCE_TREE_FILES = ("rust-toolchain", "rust-toolchain.toml")
SHARED_CARGO_CONFIG = "scripts/build/cargo-config.toml"
SOURCE_TREE_SKIP_DIRS = frozenset({".git", "node_modules", "__pycache__"})
_CHECKOUT_INVENTORY = ContextVar("cargo_checkout_inventory", default=False)


@contextmanager
def checkout_inventory(enabled: bool):
    """Include root checkout files for a caller that seals a whole-checkout treatment."""
    token = _CHECKOUT_INVENTORY.set(enabled)
    try:
        yield
    finally:
        _CHECKOUT_INVENTORY.reset(token)


def source_inventory_scope():
    return "whole checkout" if _CHECKOUT_INVENTORY.get() else "managed Cargo source inventory"


SOURCE_MIRROR_CONTENT_CACHE_BYTES = 32 * BYTES_PER_MIB
_SOURCE_SCAN_MAX_BYTES = 32 * BYTES_PER_MIB
_SOURCE_IO_CHUNK_BYTES = BYTES_PER_MIB


def source_mirrors_root(env: Mapping[str, str] = os.environ) -> Path:
    raw = env.get(SOURCE_MIRRORS_ROOT_ENV, "").strip()
    if raw:
        root = Path(raw).expanduser().absolute()
    else:
        root = (BUILD_ROOT / "sources").absolute()
    return root.with_name(root.name + "-whole-checkout") if _CHECKOUT_INVENTORY.get() else root


def _internal_source_link(root: Path, path: Path) -> Path:
    """Materialize only a direct file symlink to a root-owned regular file."""
    observation = os.lstat(path)
    if not stat.S_ISLNK(observation.st_mode):
        raise ValueError(f"source reparse point is not a file symlink: {path}")
    link = Path(os.readlink(path))
    if link.is_absolute() or link.drive:
        raise ValueError(f"source link must be relative: {path}")
    root = root.absolute()
    target = Path(os.path.abspath(path.parent / link))
    try:
        parts = target.relative_to(root).parts
    except ValueError as error:
        raise ValueError(f"source link escapes its root: {path}") from error
    current = root
    for part in ("", *parts):
        current = current / part
        state = os.lstat(current)
        if _observation_is_indirect(state):
            raise ValueError(f"source link target has an indirect ancestor: {current}")
    if not stat.S_ISREG(state.st_mode):
        raise ValueError(f"source link target is not a regular file: {path}")
    current_observation = os.lstat(path)
    stable_fields = ("st_dev", "st_ino", "st_mode", "st_size", "st_mtime_ns", "st_ctime_ns")
    if any(getattr(current_observation, field) != getattr(observation, field) for field in stable_fields):
        raise ValueError(f"source link changed during admission: {path}")
    return target


@contextmanager
def _open_source_input(root: Path, relative: str, path: Path):
    alias = root.absolute() / relative
    if alias == path.absolute():
        with path.open("rb") as handle:
            yield handle
        return
    # Keep the non-reparse target and its ancestors open while copying bytes.
    with owned_file(path) as handle:
        if _internal_source_link(root, alias) != path:
            raise ValueError(f"source link changed before capture: {alias}")
        yield handle
        if _internal_source_link(root, alias) != path:
            raise ValueError(f"source link changed during capture: {alias}")


def _stream_source_content(handle, expected_size: int, destination=None) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    while size <= expected_size:
        check_operation()
        chunk = handle.read(min(_SOURCE_IO_CHUNK_BYTES, expected_size + 1 - size))
        if not chunk:
            break
        digest.update(chunk)
        size += len(chunk)
        if destination is not None:
            destination.write(chunk)
    return digest.hexdigest(), size


_SOURCE_HASH_WORKERS = 8
_SOURCE_HASH_WINDOW = 256


def _observe_source_file(root: Path, relative: str, path: Path, keep: Callable[[str, int], bool]):
    """One inventory file's stamp, digest and size, with its bytes when `keep` asks for them."""
    before = _source_file_stamp(path)
    data = None
    with _open_source_input(root, relative, path) as handle:
        if keep(relative, before[3]):
            data = handle.read(before[3] + 1)
            digest, size = hashlib.sha256(data).hexdigest(), len(data)
        else:
            digest, size = _stream_source_content(handle, before[3])
    return before, digest, size, data, size != before[3] or before != _source_file_stamp(path)


def _observed_source_files(
    root: Path, files: Mapping[str, Path], keep: Callable[[str, int], bool] = lambda relative, size: False,
) -> Iterator[tuple]:
    """Yield (relative, path, stamp, digest, size, bytes, changed) in inventory order.

    Every file is still opened, read whole and hashed between two stamps.
    Worker threads only read ahead: opening, reading and SHA-256 release the
    interpreter lock, and a capture that is not in the file cache is disk-bound.
    Each worker runs in a copy of the caller's context so cancellation applies.
    """
    pending: deque = deque()
    with ThreadPoolExecutor(max_workers=_SOURCE_HASH_WORKERS, thread_name_prefix="source-hash") as pool:
        try:
            for relative, path in files.items():
                pending.append((relative, path, pool.submit(
                    contextvars.copy_context().run, _observe_source_file, root, relative, path, keep)))
                if len(pending) >= _SOURCE_HASH_WINDOW:
                    ready_relative, ready_path, future = pending.popleft()
                    yield (ready_relative, ready_path, *future.result())
            while pending:
                ready_relative, ready_path, future = pending.popleft()
                yield (ready_relative, ready_path, *future.result())
        finally:
            for _, _, future in pending:
                future.cancel()


def _runner_storage_names(root: Path) -> set[str]:
    # Ignored checkout state and workspace junctions are not source inputs.
    # Limit this exclusion to KDR's runner checkout and its managed snapshots.
    return {".local", ".builds"} if build_checkout_root(root.absolute()) == STORAGE_CHECKOUT else set()


def _in_source_inventory(root: Path, output: Path) -> bool:
    """Whether a write would be visible to source discovery, even before it exists."""
    root, output = root.resolve(), output.resolve()
    if root.is_relative_to(output):
        return True
    if not output.is_relative_to(root) or output.is_relative_to(BUILD_ROOT.absolute()):
        return False
    parts = output.relative_to(root).parts
    if parts[0] in _runner_storage_names(root):
        return False
    whole = _CHECKOUT_INVENTORY.get()
    if not (whole or (root / "Cargo.toml").is_file()):
        if output.relative_to(root).as_posix() == SHARED_CARGO_CONFIG:
            return True
        if parts[0] in SOURCE_TREE_FILES:
            return len(parts) == 1
        if parts[0] not in SOURCE_TREE_DIRS:
            return False
    skip = SOURCE_TREE_SKIP_DIRS | {".local", ".codex", ".kdvup-source-mirror"} if whole else SOURCE_TREE_SKIP_DIRS
    if (parts[0] == "target" or parts[:2] == ("codex-rs", "target")
            or any(part in skip or (whole and part == "target") for part in parts[:-1])
            or (whole and parts[-1] in skip)):
        return False
    for count in range(1, len(parts) + 1):
        if root.joinpath(*parts[:count], "CACHEDIR.TAG").is_file():
            return False
    return True


def _require_source_output_separation(root: Path, output: Path) -> None:
    if _in_source_inventory(root, output):
        raise ValueError(f"build output intersects the captured source inventory: {output}")


def source_tree_files(
    root: Path, *, materialize_internal_file_links: bool = False,
) -> dict[str, Path]:
    """Compiled-input files below a source root, keyed by POSIX relative path.

    Cargo target directories (CACHEDIR.TAG, codex-rs/target) and VCS/package
    caches are skipped. Links remain refused by default. The explicit mirror-only
    mode accepts relative file symlinks only after validating every target ancestor.
    """
    files: dict[str, Path] = {}
    pending: list[tuple[Path, str]] = []
    # Root Cargo workspaces (including Cargo itself and KDR's Rust helpers)
    # also compile root manifests/build scripts, local crates and embedded
    # non-Rust assets. Keep KD4's established inventory unchanged otherwise.
    whole_checkout = _CHECKOUT_INVENTORY.get()
    skip = SOURCE_TREE_SKIP_DIRS
    if whole_checkout:
        skip |= {".local", ".codex", ".kdvup-source-mirror"}
    root_skip = skip | _runner_storage_names(root)
    managed_storage = BUILD_ROOT.absolute()
    root_workspace = whole_checkout or (root / "Cargo.toml").is_file()
    names = (
        tuple(path.name for path in root.iterdir()
              if path.name not in root_skip and path.name != "target")
        if root_workspace else (*SOURCE_TREE_DIRS, *SOURCE_TREE_FILES)
    )
    if not root_workspace:
        shared = root / SHARED_CARGO_CONFIG
        for parent in (shared.parent.parent, shared.parent):
            if (observed := _lane_path_observation(parent)) is None:
                break
            if _observation_is_indirect(observed):
                raise ValueError(f"source tree contains a link or junction: {parent}")
            if not stat.S_ISDIR(observed.st_mode):
                break
        else:
            if (observed := _lane_path_observation(shared)) is not None:
                if _observation_is_indirect(observed):
                    if not materialize_internal_file_links:
                        raise ValueError(f"source tree contains a link or junction: {shared}")
                    files[SHARED_CARGO_CONFIG] = _internal_source_link(root, shared)
                elif stat.S_ISREG(observed.st_mode):
                    files[SHARED_CARGO_CONFIG] = shared
    for name in names:
        path = root / name
        if path.absolute() == managed_storage:
            continue
        observation = _lane_path_observation(path)
        if observation is None:
            continue
        if _observation_is_indirect(observation):
            if materialize_internal_file_links:
                target = _internal_source_link(root, path)
                if root_workspace or name in SOURCE_TREE_FILES:
                    files[name] = target
                elif name in SOURCE_TREE_DIRS:
                    raise ValueError(f"source tree directory is a file link: {path}")
                continue
            raise ValueError(f"source tree contains a link or junction: {path}")
        if (root_workspace or name in SOURCE_TREE_FILES) and stat.S_ISREG(observation.st_mode):
            files[name] = path
        elif (root_workspace or name in SOURCE_TREE_DIRS) and stat.S_ISDIR(observation.st_mode):
            if os.path.isfile(path / "CACHEDIR.TAG"):
                continue
            pending.append((path, f"{name}/"))
    while pending:
        directory, prefix = pending.pop()
        with os.scandir(directory) as entries:
            for entry in entries:
                relative = f"{prefix}{entry.name}"
                if ((whole_checkout and entry.name in skip)
                        or Path(entry.path).absolute() == managed_storage):
                    continue
                observation = entry.stat(follow_symlinks=False)
                if _observation_is_indirect(observation):
                    if materialize_internal_file_links:
                        files[relative] = _internal_source_link(root, Path(entry.path))
                        continue
                    raise ValueError(f"source tree contains a link or junction: {entry.path}")
                if stat.S_ISDIR(observation.st_mode):
                    if not (
                        entry.name in skip
                        or (whole_checkout and entry.name == "target")
                        or relative.casefold() in ("target", "codex-rs/target")
                        or os.path.isfile(os.path.join(entry.path, "CACHEDIR.TAG"))
                    ):
                        pending.append((Path(entry.path), f"{relative}/"))
                elif stat.S_ISREG(observation.st_mode):
                    files[relative] = Path(entry.path)
    return files


def _decode_rust_string(token: str) -> str | None:
    # Rust's lexer normalizes CRLF before tokenization. Cooked Rust strings
    # are not JSON: only Rust escapes, ASCII byte escapes and Unicode scalars
    # are valid here.
    simple = {"0": "\0", "n": "\n", "r": "\r", "t": "\t", "\\": "\\", '"': '"', "'": "'"}
    parts = []
    cursor, end = 1, len(token) - 1
    while cursor < end:
        escape = token.find("\\", cursor, end)
        if escape == -1:
            parts.append(token[cursor:end])
            break
        parts.append(token[cursor:escape])
        key = token[escape + 1]
        cursor = escape + 2
        if key in simple:
            parts.append(simple[key])
        elif key == "\n":
            while cursor < end and token[cursor] in " \t\n\r":
                cursor += 1
        elif key == "x" and (digits := re.match(r"[0-7][0-9a-fA-F]", token[cursor:cursor + 2])):
            parts.append(chr(int(digits[0], 16)))
            cursor += 2
        elif key == "u" and (digits := re.match(r"\{([0-9A-Fa-f][0-9A-Fa-f_]*)\}", token[cursor:end])):
            scalar = digits[1].replace("_", "")
            if len(scalar) > 6 or (code := int(scalar, 16)) > 0x10FFFF or 0xD800 <= code <= 0xDFFF:
                return None
            parts.append(chr(code))
            cursor += digits.end()
        else:
            return None
    return "".join(parts)


def _rust_compile_time_macros(text):
    """Recognize Rust compile-time macro and explicit path operands."""
    for kind, value, _ in _rust_input_edges(text.replace("\r\n", "\n")):
        if kind.startswith("manifest "):
            yield kind.removeprefix("manifest "), None
        elif kind != "module":
            yield "path" if kind == "module directory" else kind, value


def _rust_input_edges(text):
    """Recover literal macro inputs and lexical Rust module edges."""
    non_code = (
        r'//[^\n]*|/\*|(?:[bc]?r)(?P<hashes>#{0,255})"|(?P<string>[bc]?")|'
        r"'(?:\\(?:u\{[0-9A-Fa-f_]+\}|x[0-9A-Fa-f]{2}|.)|[^'\\\r\n])'|"
    )
    token = re.compile(
        non_code + r'(?P<attribute>#)|(?P<brace>[{}])|\b(?P<module>mod)\b|'
        r'\b(?P<macro>(?:option_)?env|include(?:_str|_bytes)?)\b'
    )
    cfg_token = re.compile(non_code + r'(?P<delimiter>[\[\](){},])')
    quoted = re.compile(r'"(?:\\.|[^"\\])*"', re.S)
    trivia = re.compile(r'\s+|//[^\n]*|/\*')
    comments = re.compile(r'/\*|\*/')
    raw = re.compile(r'r(#{0,255})"')
    identifier = re.compile(r'(?:r#)?[^\W\d]\w*')
    closers = {"(": ")", "[": "]", "{": "}"}

    def skip(start):
        while (match := trivia.match(text, start)) is not None:
            start = match.end()
            if match[0] == "/*":
                depth = 1
                while depth and (part := comments.search(text, start)) is not None:
                    depth += 1 if part[0] == "/*" else -1
                    start = part.end()
                if depth:
                    return len(text)
        return start

    def skip_literal_or_comment(match):
        if match[0].startswith(("//", "/*")):
            return skip(match.start())
        if match["hashes"] is not None:
            close = '"' + match["hashes"]
            end = text.find(close, match.end())
            return len(text) if end < 0 else end + len(close)
        if match["string"] is not None:
            end = quoted.match(text, match.end() - 1)
            return len(text) if end is None else end.end()
        return match.end()

    def literal(arg):
        if argument := raw.match(text, arg):
            close = '"' + argument[1]
            end = text.find(close, argument.end())
            if end >= 0:
                return text[argument.end():end], end + len(close)
        elif argument := quoted.match(text, arg):
            return _decode_rust_string(argument[0]), argument.end()
        return None, arg

    def module_identifier(start):
        name_start = start + 2 if text.startswith("r#", start) else start
        end = name_start
        if text[end:end + 1].isidentifier():
            end += 1
            while end < len(text) and ("_" + text[end]).isidentifier():
                end += 1
        return unicodedata.normalize("NFC", text[name_start:end]), end

    def macro_arg(name, start):
        item = identifier.match(text, start)
        if item is None or item[0] != name:
            return None
        bang = skip(item.end())
        if text[bang:bang + 1] != "!":
            return None
        opening = skip(bang + 1)
        closer = closers.get(text[opening:opening + 1])
        return (skip(opening + 1), closer) if closer is not None else None

    def manifest_include_path(arg, include_close):
        # Cargo provides a new absolute CARGO_MANIFEST_DIR after relocation.
        # Recognize only the common rooted concat form and only a downward
        # literal suffix. Other expressions may depend on any external path.
        concat = macro_arg("concat", arg)
        if concat is None:
            return None
        start, concat_close = concat
        env = macro_arg("env", start)
        if env is None:
            return None
        start, env_close = env
        name, end = literal(start)
        end = skip(end)
        if text[end:end + 1] == ",":
            end = skip(end + 1)
        if name != "CARGO_MANIFEST_DIR" or text[end:end + 1] != env_close:
            return None
        comma = skip(end + 1)
        if text[comma:comma + 1] != ",":
            return None
        suffix, end = literal(skip(comma + 1))
        end = skip(end)
        if text[end:end + 1] == ",":
            end = skip(end + 1)
        if text[end:end + 1] != concat_close or suffix is None or not suffix.startswith("/"):
            return None
        end = skip(end + 1)
        if text[end:end + 1] == ",":
            end = skip(end + 1)
        path = suffix[1:]
        if (text[end:end + 1] != include_close or any(c in path for c in "\\\0:")
                or any(part in ("", ".", "..") for part in path.split("/"))):
            return None
        return path

    def group_end(opening):
        closing = [closers[text[opening]]]
        cursor = opening + 1
        while closing and (item := cfg_token.search(text, cursor)) is not None:
            cursor = skip_literal_or_comment(item)
            delimiter = item["delimiter"]
            if delimiter in closers:
                closing.append(closers[delimiter])
            elif delimiter == closing[-1]:
                closing.pop()
        return cursor if not closing else len(text)

    def annotated_module(opening):
        cursor = opening
        while text[cursor:cursor + 1] == "[":
            cursor = skip(group_end(cursor))
            if text[cursor:cursor + 1] != "#":
                break
            cursor = skip(cursor + 1)
        if (item := identifier.match(text, cursor)) and item[0] == "pub":
            cursor = skip(item.end())
            if text[cursor:cursor + 1] == "(":
                cursor = skip(group_end(cursor))
        item = identifier.match(text, cursor)
        return cursor if item is not None and item[0] == "mod" else None

    def conditional_paths(start):
        # Only process meta items after each cfg_attr predicate. A
        # path key inside a predicate or an unrelated attribute is not #[path].
        depth, cfg_levels = 1, {1}
        while depth and (item := cfg_token.search(text, start)) is not None:
            start = skip_literal_or_comment(item)
            delimiter = item["delimiter"]
            if delimiter in closers:
                depth += 1
            elif delimiter in closers.values():
                cfg_levels.discard(depth)
                depth -= 1
            elif delimiter == "," and depth in cfg_levels:
                key = skip(start)
                if text[key:key + 8] == "cfg_attr":
                    opening = skip(key + 8)
                    if text[opening:opening + 1] == "(":
                        cfg_levels.add(depth + 1)
                elif text[key:key + 4] == "path":
                    equals = skip(key + 4)
                    if text[equals:equals + 1] == "=":
                        value, end = literal(skip(equals + 1))
                        tail = skip(end)
                        yield value if text[tail:tail + 1] in (",", ")") else None

    cursor = 0
    scope = ()
    brace_scopes = []
    inline_bodies = {}
    module_paths = {}
    while (match := token.search(text, cursor)) is not None:
        cursor = skip_literal_or_comment(match)
        if match["brace"] == "{":
            brace_scopes.append(scope)
            scope = inline_bodies.pop(match.start(), scope)
        elif match["brace"] == "}":
            if brace_scopes:
                scope = brace_scopes.pop()
        elif match["module"] is not None:
            module, end = module_identifier(skip(cursor))
            if not module:
                continue
            tail = skip(end)
            delimiter = text[tail:tail + 1]
            if delimiter not in ("{", ";"):
                continue
            paths = module_paths.pop(match.start(), [])
            defaults = not any(not conditional for _, conditional in paths)
            if delimiter == ";":
                if defaults:
                    yield "module", module, scope
                for value, _ in paths:
                    yield "path", value, scope
            else:
                if len(paths) > 1 or (paths and (paths[0][1] or paths[0][0] is None)):
                    # We do not know which cfg arm fixes the search directory.
                    yield "module directory", None, scope
                    inline_bodies[tail] = None
                elif paths:
                    value = paths[0][0]
                    yield "module directory", value, scope
                    inline_bodies[tail] = None if scope is None else (*scope, value)
                else:
                    inline_bodies[tail] = None if scope is None else (*scope, module)
            cursor = tail
        elif match["macro"] is not None:
            name = match["macro"]
            bang = skip(cursor)
            if text[bang:bang + 1] != "!":
                continue
            opening = skip(bang + 1)
            expected = closers.get(text[opening:opening + 1])
            if expected is None:
                continue
            arg = skip(opening + 1)
            value, cursor = literal(arg)
            tail = skip(cursor)
            if text[tail:tail + 1] == ",":
                tail = skip(tail + 1)
            if name.startswith("include") and text[tail:tail + 1] != expected:
                value = manifest_include_path(arg, expected)
                if value is not None:
                    name = f"manifest {name}"
            # include! family arguments are relative to the source file, not
            # the module directory, even inside inline modules.
            yield name, value, ()
        elif match["attribute"] is not None:
            bracket = skip(cursor)
            if text[bracket:bracket + 1] != "[":
                continue
            key = identifier.match(text, skip(bracket + 1))
            if key is None:
                continue
            following = skip(key.end())
            if key[0] == "cfg_attr" and text[following:following + 1] == "(":
                paths = [(v, True) for v in conditional_paths(following + 1)]
            elif key[0] == "path" and text[following:following + 1] == "=":
                value, end = literal(skip(following + 1))
                paths = [(value if text[skip(end):skip(end) + 1] == "]" else None, False)]
            else:
                continue
            if not paths:
                continue
            module_start = annotated_module(bracket)
            if module_start is None:
                for value, _ in paths:
                    yield "path", value, scope
            else:
                module_paths.setdefault(module_start, []).extend(paths)


class _RustEdgeCache:
    """`_rust_input_edges` results, kept across captures by the SHA-256 of the scanned bytes.

    The scan is a pure function of a file's bytes and was most of a capture:
    about 35 s of regular-expression work over KD4's 57k files, repeated by
    every stage, build and rebuild. Every byte is still read and hashed; only a
    scan whose exact input was scanned before is skipped. The file name carries
    a digest of the scanner's own source, so editing the scanner starts afresh.
    """

    LIMIT = 400_000

    def __init__(self) -> None:
        self.entries: dict[str, list] | None = None
        self.added: dict[str, list] = {}
        self.path: Path | None = None
        self.lock = Lock()

    def _load(self) -> dict[str, list]:
        if self.entries is None:
            self.entries = {}
            try:
                scanner = hashlib.sha256("\0".join(
                    inspect.getsource(function) for function in (_rust_input_edges, _decode_rust_string)
                ).encode("utf-8")).hexdigest()[:16]
                self.path = BUILD_ROOT / "source-scan-cache" / f"rust-input-edges-{scanner}.json"
                stored = json.loads(self.path.read_bytes())
                if isinstance(stored, dict):
                    self.entries = stored
            except (OSError, ValueError, TypeError):
                pass  # No scanner source or no usable file: scan as before.
        return self.entries

    def edges(self, data: bytes) -> list[tuple[str, str | None, tuple[str, ...] | None]]:
        digest = hashlib.sha256(data).hexdigest()
        with self.lock:
            entries = self._load()
            try:
                return [(name, value, None if scope is None else tuple(scope))
                        for name, value, scope in entries[digest]]
            except (KeyError, TypeError, ValueError):
                pass  # Absent or unreadable entry.
            found = list(_rust_input_edges(data.decode("utf-8", "replace").replace("\r\n", "\n")))
            entries[digest] = self.added[digest] = [
                [name, value, None if scope is None else list(scope)] for name, value, scope in found]
            return found

    def flush(self) -> None:
        """Serialize the read/merge/replace transaction, not just the write."""
        with self.lock:
            if not self.added or self.path is None:
                return
            # The lock has a stable name and inode across cache replacements.
            lock_path = self.path.with_suffix(".lock")
            try:
                lock_path.parent.mkdir(parents=True, exist_ok=True)
            except OSError:
                return
            deadline = time.monotonic() + 5
            while True:
                check_operation()
                try:
                    lease = _try_acquire_binary_file_lock(lock_path)
                except OSError:
                    return  # Advisory only; keep the pending entries for a later flush.
                if lease is not None:
                    break
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return
                time.sleep(min(0.05, remaining))
            try:
                with lease:
                    try:
                        stored = json.loads(self.path.read_bytes())
                    except (FileNotFoundError, ValueError):
                        stored = {}
                    if not isinstance(stored, dict):
                        stored = {}
                    stored.update(self.added)
                    if len(stored) > self.LIMIT:
                        stored = self.added
                    write_bytes_atomic(self.path, json.dumps(stored, separators=(",", ":")).encode("utf-8"))
                    self.added = {}
            except (OSError, ValueError, TypeError):
                pass  # A failed publication leaves the pending entries available for retry.


_RUST_EDGE_CACHE = _RustEdgeCache()
atexit.register(_RUST_EDGE_CACHE.flush)


class _SourceManifest:
    """Order-independent digest of captured regular-file bytes and effective modes."""

    def __init__(self) -> None:
        self.entries: dict[str, str] = {}
        self.modes: dict[str, int] = {}
        self.dependency_locks: dict[str, bool] = {}
        self.bytes = 0
        self.contents: dict[str, tuple[Path, tuple[int, ...], bytes]] = {}
        self.stamps: dict[str, tuple[int, ...]] = {}
        self._input_edges: list[tuple[str, str, str, tuple[str, ...]]] = []
        self.build_scripts: list[tuple[str, str]] = []
        self.cargo_packages: set[str] = set()
        self.rust_roots: set[str] = set()
        self.uncaptured_modules: dict[str, tuple[int, ...] | None] = {}
        self.scanned_rust: set[str] = set()
        self.seed_gaps: list[str] = []
        self.environment_dependencies: set[str] = set()
        self.reuse_gaps: list[str] = []
        self.mirror_gaps: list[str] = []
        self.materialized_links = False

    def record_digest(self, relative: str, digest: str, size: int, mode: int) -> None:
        self.entries[relative] = digest
        self.modes[relative] = _source_mode(mode)
        self.bytes += size

    def incomplete_rust_scan(self, relative: str, gap: str) -> None:
        self.reuse_gaps.append(f"{relative}: {gap}")
        self.mirror_gaps.append(f"{relative}: {gap}")
        self.seed_gaps.append(f"{relative}: {gap}")

    def scan_rust(self, relative: str, data: bytes | None) -> None:
        if relative in self.scanned_rust:
            return
        self.scanned_rust.add(relative)
        if data is None:
            self.incomplete_rust_scan(relative, "Rust source exceeds the source-closure scan limit")
            return
        for name, value, scope in _RUST_EDGE_CACHE.edges(data):
            if scope is None:
                # The ambiguous inline parent's own gap already blocks reuse
                # and mirroring. Environment and include! edges have no scope.
                continue
            if value is None:
                if name in ("path", "module directory"):
                    self.incomplete_rust_scan(relative, f"unresolved {name} is not source-closure authenticated")
                else:
                    gap = f"{relative}: nonliteral compile-time {name}! is not source-closure authenticated"
                    self.reuse_gaps.append(gap)
                    self.seed_gaps.append(gap)
                    if name.startswith("include"):
                        self.mirror_gaps.append(gap)
            elif name in ("env", "option_env"):
                self.environment_dependencies.add(value)
                if (value in {"CARGO_BUILD_BUILD_DIR", "CARGO_TARGET_DIR", "CARGO_MANIFEST_DIR",
                              "CARGO_MANIFEST_PATH", "CARGO_TARGET_TMPDIR", "NUM_JOBS", "OUT_DIR"}
                        or value.startswith(("CARGO_BIN_EXE_", "CODEX_CARGO_LANE_", "DEP_"))):
                    gap = f"{relative}: compile-time {value} depends on build placement"
                    self.reuse_gaps.append(gap)
                    self.seed_gaps.append(gap)
            else:
                self._input_edges.append((relative, value, name, scope))

    @property
    def input_paths(self) -> list[tuple[str, str, str]]:
        """Explicit compiled paths relative to their owning source files."""
        paths = []
        for owner, value, kind, scope in self._input_edges:
            if kind == "module" or kind.startswith("manifest "):
                continue
            if kind.startswith("cargo "):
                kind = "cargo path"
            elif kind == "module directory":
                kind = "path"
            values = (Path(prefix, *scope, value).as_posix()
                      for prefix in _rust_module_prefixes(self, owner)) if scope else (value,)
            paths.extend((owner, spelling, kind) for spelling in values)
        return paths

    def add(self, relative: str, data: bytes, mode: int) -> None:
        self.record_digest(relative, hashlib.sha256(data).hexdigest(), len(data), mode)
        self.add_source_text(relative, data)

    def add_source_text(self, relative: str, data: bytes | None) -> None:
        if relative.endswith(".rs"):
            self.scan_rust(relative, data)
        elif Path(relative).name == "Cargo.lock":
            try:
                if data is None:
                    self.dependency_locks[relative] = False
                else:
                    lock = tomllib.loads(data.decode("utf-8"))
                    self.dependency_locks[relative] = all(
                        isinstance(entry, dict) and "source" not in entry for entry in lock.get("package", ())
                    )
            except (ValueError, UnicodeError, TypeError):
                self.dependency_locks[relative] = False
        elif Path(relative).name == "Cargo.toml":
            if data is None:
                self.incomplete_rust_scan(relative, "Cargo manifest exceeds the source-closure scan limit")
                return

            def add_path(value, kind):
                if isinstance(value, str):
                    self._input_edges.append((relative, value, kind, ()))
                    if kind == "cargo target":
                        self.rust_roots.add(os.path.normpath(Path(relative).parent / value))

            def dependency_map(table):
                if isinstance(table, dict):
                    for dep in table.values():
                        if isinstance(dep, dict):
                            add_path(dep.get("path"), "cargo dependency")

            def dependencies(table):
                for key in ("dependencies", "dev-dependencies", "build-dependencies",
                            "dev_dependencies", "build_dependencies"):
                    dependency_map(table.get(key))

            try:
                document = tomllib.loads(data.decode("utf-8"))
                dependencies(document)
                for target in document.get("target", {}).values():
                    if isinstance(target, dict):
                        dependencies(target)
                workspace = document.get("workspace")
                if isinstance(workspace, dict):
                    dependency_map(workspace.get("dependencies"))
                for patch in document.get("patch", {}).values():
                    dependency_map(patch)
                dependency_map(document.get("replace"))

                library = document.get("lib")
                if isinstance(library, dict):
                    add_path(library.get("path"), "cargo target")
                    if library.get("proc-macro") or library.get("proc_macro"):
                        self.reuse_gaps.append(f"{relative}: procedural macro inputs are not closure authenticated")
                for key in ("bin", "example", "test", "bench"):
                    targets = document.get(key, ())
                    if isinstance(targets, list):
                        for target in targets:
                            if isinstance(target, dict):
                                add_path(target.get("path"), "cargo target")
                package = document.get("package")
                if isinstance(package, dict):
                    self.cargo_packages.add(relative)
                    add_path(package.get("workspace"), "cargo dependency")
                    script = package.get("build", "build.rs")
                    if script is True:
                        script = "build.rs"
                    if isinstance(script, str):
                        self.build_scripts.append((relative, script))
                        if "build" in package:
                            add_path(script, "cargo target")
            except (ValueError, TypeError, AttributeError) as error:
                self.reuse_gaps.append(f"{relative}: cannot authenticate Cargo input paths: {error}")

    def summary(self) -> dict[str, object]:
        return {"version": 2, "sha256": _manifest_sha256(self.entries, self.modes),
                "files": len(self.entries), "bytes": self.bytes}


def _source_mode(_mode: int) -> int:
    # Preserve the versioned manifest field and its Windows value.
    return 0


def _source_file_stamp(path: Path) -> tuple[int, ...]:
    observation = path.stat()
    return (observation.st_dev, observation.st_ino, observation.st_mode,
            observation.st_size, observation.st_mtime_ns, observation.st_ctime_ns)


def _relative_input_leaves_root(owner: str, spelling: Path) -> bool:
    # A spelling may leave the checkout and then name it again. The mirror
    # need not have the same directory name or the same sibling directories.
    if spelling.anchor:
        return True
    depth = len(Path(owner).parent.parts)
    for part in spelling.parts:
        depth += -1 if part == ".." else 1
        if depth < 0:
            return True
    return False


def _has_source_text(relative: str) -> bool:
    return relative.endswith(".rs") or Path(relative).name in ("Cargo.toml", "Cargo.lock")


def _rust_module_prefixes(manifest: _SourceManifest, owner: str) -> tuple[str, ...]:
    filename = Path(owner)
    if (filename.name in ("mod.rs", "main.rs", "lib.rs", "build.rs")
            or os.path.normpath(filename) in manifest.rust_roots):
        return ("",)
    # Files loaded as an ordinary foo.rs module use foo/ as their search
    # directory, whereas custom crate roots and path-attributed files may
    # use the containing directory. Inspect existing candidates at both
    # locations unless the root identity has been established.
    return (filename.stem, "") if filename.stem else ("",)


def _source_manifest(
    root: Path, *, materialize_internal_file_links: bool = False,
    retain_contents: bool = False, track_generation: bool = False,
) -> _SourceManifest:
    manifest = _SourceManifest()
    remaining = SOURCE_MIRROR_CONTENT_CACHE_BYTES if retain_contents else 0
    files = source_tree_files(root, materialize_internal_file_links=materialize_internal_file_links)
    resolved_root = root.resolve()
    root_absolute = root.absolute()
    # Retained contents share one byte budget in inventory order, so that capture
    # stays sequential. Every other capture reads ahead on worker threads.
    scanned = {} if retain_contents else files
    for relative, path, before, digest, size, data, changed in _observed_source_files(
            root, scanned, lambda name, length: _has_source_text(name) and length <= _SOURCE_SCAN_MAX_BYTES):
        manifest.materialized_links |= root_absolute / relative != path.absolute()
        if changed:
            raise RuntimeError(f"source changed during capture: {relative}")
        if track_generation:
            manifest.stamps[relative] = before
        manifest.record_digest(relative, digest, size, before[2])
        if _has_source_text(relative):
            manifest.add_source_text(relative, data)
    for relative, path in (files.items() if retain_contents else ()):
        before = _source_file_stamp(path)
        manifest.materialized_links |= root_absolute / relative != path.absolute()
        cacheable = 0 < remaining and before[3] <= remaining
        scan = _has_source_text(relative)
        data = None
        with _open_source_input(root, relative, path) as handle:
            if cacheable or (scan and before[3] <= _SOURCE_SCAN_MAX_BYTES):
                data = handle.read(before[3] + 1)
                digest, size = hashlib.sha256(data).hexdigest(), len(data)
            else:
                digest, size = _stream_source_content(handle, before[3])
        if size != before[3] or before != _source_file_stamp(path):
            raise RuntimeError(f"source changed during capture: {relative}")
        if track_generation:
            manifest.stamps[relative] = before
        manifest.record_digest(relative, digest, size, before[2])
        if scan:
            manifest.add_source_text(relative, data)
        if cacheable:
            manifest.contents[relative] = (path, before, data)
            remaining -= size

    # Appended edges are consumed by the same iterator; scan_rust deduplicates
    # recursive includes. Byte-only include_str/bytes never claims Rust syntax.
    checked_manifest_inputs = set()
    for owner, selected, kind, scope in manifest._input_edges:
        if kind.startswith("manifest "):
            # A shared Rust module can be compiled by multiple packages. Do
            # not guess its Cargo owner from the Rust file's parent. Require
            # every possible existing local input to be captured, and at
            # least one matched input before qualifying this relocation.
            matched = False
            input_kind = kind.removeprefix("manifest ")
            for package in sorted(manifest.cargo_packages):
                candidate = (Path(package).parent / selected).as_posix()
                matched |= candidate in files
                edge = (package, selected, input_kind, ())
                if edge not in checked_manifest_inputs and (resolved_root / candidate).exists():
                    manifest._input_edges.append(edge)
                    checked_manifest_inputs.add(edge)
            if not matched:
                manifest.incomplete_rust_scan(owner, f"Cargo manifest-relative include is not captured: {selected}")
            continue
        prefixes = _rust_module_prefixes(manifest, owner) if scope or kind == "module" else ("",)
        selections = (f"{selected}.rs", f"{selected}/mod.rs") if kind == "module" else (selected,)
        exists = False
        absent_modules = []
        for prefix in prefixes:
            for selection in selections:
                spelling = Path(prefix, *scope, selection)
                path = (resolved_root / owner).parent / spelling
                if "\0" in str(spelling):
                    manifest.incomplete_rust_scan(owner, f"invalid compiled input path: {selected!r}")
                    continue
                if (kind == "module" and not spelling.anchor and ".." not in spelling.parts
                        and (Path(owner).parent / spelling).as_posix() in files):
                    # Captured ordinary .rs inputs have already been scanned.
                    exists = True
                    continue
                resolved = path.resolve()
                is_file = resolved.is_file() if kind == "module" else False
                if kind == "module" and not is_file:
                    # The other naming form or a cfg-disabled candidate may be
                    # absent. Keep unresolved candidates for generation checks.
                    if (track_generation and not resolved.exists()
                            and resolved.is_relative_to(resolved_root)
                            and not _relative_input_leaves_root(owner, spelling)):
                        absent_modules.append(Path(os.path.abspath(path)).relative_to(resolved_root).as_posix())
                    continue
                gap = None
                relocates = not spelling.is_absolute()
                if not resolved.is_relative_to(resolved_root):
                    gap = f"{owner}: compiled input escapes captured source root: {spelling}"
                elif spelling.is_absolute():
                    gap = f"{owner}: absolute compiled input still points at the original checkout: {spelling}"
                    relocates = True
                elif _relative_input_leaves_root(owner, spelling):
                    gap = f"{owner}: compiled input is reached through a path outside captured source root: {spelling}"
                elif kind != "module directory":
                    relative = resolved.relative_to(resolved_root).as_posix()
                    lexical = Path(os.path.abspath(path)).relative_to(resolved_root).as_posix()
                    is_file = is_file or resolved.is_file()
                    is_dir = not is_file and kind == "cargo dependency" and resolved.is_dir()
                    exists |= is_file
                    if is_file and lexical not in files:
                        gap = f"{owner}: compiled input is absent from captured inventory: {spelling}"
                        if track_generation and kind in ("module", "path"):
                            manifest.uncaptured_modules[lexical] = _source_file_stamp(path)
                    elif is_dir:
                        crate_manifest = (Path(lexical) / "Cargo.toml").as_posix()
                        if crate_manifest not in files:
                            gap = f"{owner}: local dependency directory is absent from captured inventory: {spelling}"
                    elif is_file and kind in ("include", "module", "path", "cargo target"):
                        name = lexical if lexical in files else relative
                        if name not in manifest.scanned_rust:
                            cached = manifest.contents.get(name)
                            if cached is not None:
                                data = cached[2]
                            else:
                                with _open_source_input(root, name, files[name]) as handle:
                                    size = os.fstat(handle.fileno()).st_size
                                    data = (handle.read(size + 1)
                                            if size <= _SOURCE_SCAN_MAX_BYTES else None)
                            if data is not None and hashlib.sha256(data).hexdigest() != manifest.entries[name]:
                                raise RuntimeError(f"source changed during dependency discovery: {name}")
                            manifest.scan_rust(name, data)
                if gap:
                    manifest.reuse_gaps.append(gap)
                    if relocates:
                        manifest.mirror_gaps.append(gap)
        if not exists and kind in ("include", "include_str", "include_bytes", "path", "module"):
            # Missing cfg-disabled inputs can be harmless for this Cargo run,
            # but they are not evidence of a complete reusable closure.
            manifest.reuse_gaps.append(f"{owner}: compiled input is missing: {selected}")
            for relative in absent_modules:
                manifest.uncaptured_modules.setdefault(relative, None)
    for owner, selected in manifest.build_scripts:
        if ((root / owner).parent / selected).is_file():
            manifest.reuse_gaps.append(f"{owner}: build-script consumed files/environment are not closure authenticated")
    _require_matching_source_observation(root, files, manifest, materialize_internal_file_links)
    _RUST_EDGE_CACHE.flush()
    return manifest


def _require_matching_source_observation(
    root: Path, captured: Mapping[str, Path], manifest: _SourceManifest,
    materialize_internal_file_links: bool,
) -> None:
    """Reject observed inventory or byte drift, without asserting an atomic snapshot."""
    def recheck_inventory() -> dict[str, Path]:
        files = source_tree_files(root, materialize_internal_file_links=materialize_internal_file_links)
        if files != captured:
            changed = sorted(files.keys() ^ captured.keys()
                             or (relative for relative in files if files[relative] != captured[relative]))
            raise RuntimeError(f"source inventory changed during capture validation: {changed[0]}")
        return files

    # A single pass can read the old version of one path and the new version of
    # another. Repeat the full byte observation before returning a capture, even
    # when Windows file stamps match. Equal observations are not a filesystem
    # snapshot and cannot detect all coordinated concurrent edits.
    for relative, _, before, digest, _, _, changed in _observed_source_files(root, recheck_inventory()):
        if (changed or digest != manifest.entries[relative]
                or before != manifest.stamps.get(relative, before)):
            raise RuntimeError(f"source changed during capture validation: {relative}")
    recheck_inventory()
    for relative, stamp in manifest.uncaptured_modules.items():
        if not _source_stamp_matches(root / relative, stamp):
            raise RuntimeError(f"uncaptured source candidate changed during capture validation: {relative}")


def source_tree_manifest(root: Path, *, materialize_internal_file_links: bool = False) -> dict[str, object]:
    # A receipt recheck needs the same full byte hash, not a second discovery
    # of compile-time dependencies. Reuse admission still uses _source_manifest.
    manifest = _SourceManifest()
    for relative, _, before, digest, size, _, changed in _observed_source_files(root, source_tree_files(
        root, materialize_internal_file_links=materialize_internal_file_links,
    )):
        manifest.record_digest(relative, digest, size, before[2])
        if changed:
            raise RuntimeError(f"source changed during manifest observation: {relative}")
    return manifest.summary()


def _source_generation_matches(root: Path, source: _SourceManifest) -> bool:
    files = source_tree_files(root)
    return (files.keys() == source.stamps.keys()
            and all(_source_stamp_matches(path, source.stamps[relative]) for relative, path in files.items())
            and all(_source_stamp_matches(root / relative, stamp)
                    for relative, stamp in source.uncaptured_modules.items()))


def _source_stamp_matches(path: Path, stamp: tuple[int, ...] | None) -> bool:
    try:
        return _source_file_stamp(path) == stamp
    except (FileNotFoundError, NotADirectoryError):
        return stamp is None
    except OSError:
        return False


def _source_generation_drift(root: Path, source: _SourceManifest) -> list[str]:
    """Inventory paths added, removed or rewritten since a generation-tracked capture."""
    files = source_tree_files(root)
    changed = set(files.keys() ^ source.stamps.keys())
    changed.update(relative for relative, path in files.items() if relative not in changed
                   and not _source_stamp_matches(path, source.stamps[relative]))
    changed.update(relative for relative, stamp in source.uncaptured_modules.items()
                   if not _source_stamp_matches(root / relative, stamp))
    return sorted(changed)


def _require_captured_manifest(
    root: Path, context: Mapping[str, object], source: _SourceManifest,
) -> None:
    """Never attest to a Cargo manifest outside the captured source inventory."""
    selected = context.get("selectedManifest")
    manifest = (root / selected).resolve() if isinstance(selected, str) else None
    if (manifest is None or not manifest.is_relative_to(root.resolve())
            or manifest.relative_to(root.resolve()).as_posix() not in source.entries):
        raise ValueError(
            "cannot freeze or reuse: selected Cargo manifest is outside the captured "
            "--repo-root inputs; select the actual source root"
        )


def _manifest_sha256(entries: Mapping[str, str], modes: Mapping[str, int] | None = None) -> str:
    digest = hashlib.sha256()
    for relative in sorted(entries):
        mode = "" if modes is None else f"\0{modes[relative]:o}"
        digest.update(f"{relative}\0{entries[relative]}{mode}\n".encode("utf-8"))
    return digest.hexdigest()


def _posix_parents(relative: str) -> Iterator[str]:
    while "/" in relative:
        relative = relative.rsplit("/", 1)[0]
        yield relative


class AdmittedSourceUnavailable(RuntimeError):
    """A sealed capture cannot recover an input at its admitted digest."""

    def __init__(self, relative: str, reason: str = "source changed before Cargo; admitted bytes are unavailable"):
        self.relative = relative
        super().__init__(f"{reason}: {relative}")


@contextmanager
def _open_mirror_input(root: Path, relative: str, path: Path, *, seal_capture: bool):
    try:
        with _open_source_input(root, relative, path) as handle:
            yield handle
    except (FileNotFoundError, NotADirectoryError) as error:
        if not seal_capture:
            raise
        raise AdmittedSourceUnavailable(relative) from error


def sync_source_mirror(
    source_root: Path, mirror_root: Path, *, not_before_ns: int = 0,
    materialize_internal_file_links: bool = False,
    source_manifest: _SourceManifest | None = None, seal_capture: bool = False,
) -> dict[str, object]:
    """Make the mirror's compiled inputs equal the source's by content.

    Unchanged files keep their mirror mtimes; changed files are rewritten after
    `not_before_ns` (the lane's last build end), so Cargo sees them as newer
    than every artifact compiled from earlier mirror content.
    A live synchronization reads current bytes, never reusing retained bytes
    on the strength of matching file stamps, and checks a second observation.
    A sealed synchronization copies the admitted paths, including any retained
    original bytes, and refuses uncached inputs not recoverable at their digest.
    """
    started = time.perf_counter()
    if source_manifest is not None and source_manifest.mirror_gaps:
        raise ValueError("source cannot be relocated: " + "; ".join(dict.fromkeys(source_manifest.mirror_gaps)))
    if seal_capture and (source_manifest is None or source_manifest.stamps.keys() != source_manifest.entries.keys()):
        raise ValueError("sealing a source mirror requires a captured source generation")
    # If all captured bytes fit in memory, no more checkout reads are needed.
    source = (
        {} if seal_capture and source_manifest.contents.keys() == source_manifest.entries.keys()
        else source_tree_files(source_root, materialize_internal_file_links=materialize_internal_file_links)
    )
    wanted = source_manifest.entries.keys() if seal_capture else source.keys()
    mirror_root.mkdir(parents=True, exist_ok=True)
    if _observation_is_indirect(os.lstat(mirror_root)):
        raise ValueError(f"source mirror contains a link or junction: {mirror_root}")
    existing = source_tree_files(mirror_root)
    # Empty output directories are not represented in the file inventory.
    # Check collisions before removing stale files so a nonempty conflict is
    # never silently emptied to make way for a new source file.
    directory_ancestors = {mirror_root}
    for relative in sorted(wanted - existing.keys()):
        target = mirror_root
        observation = None
        parts = relative.split("/")
        for index, part in enumerate(parts):
            target = target / part
            if index < len(parts) - 1 and target in directory_ancestors:
                continue
            observation = _lane_path_observation(target)
            if observation is None:
                break
            if _observation_is_indirect(observation):
                raise ValueError(f"source mirror contains a link or junction: {target}")
            if index < len(parts) - 1:
                if stat.S_ISDIR(observation.st_mode):
                    directory_ancestors.add(target)
                    continue
                # A stale file at an ancestor is removed by inventory cleanup.
            break
        if target != mirror_root / relative or observation is None:
            continue
        if stat.S_ISDIR(observation.st_mode):
            try:
                target.rmdir()
            except OSError as error:
                raise ValueError(f"cannot replace a nonempty or unavailable source mirror directory: {target}") from error
        elif not stat.S_ISREG(observation.st_mode):
            raise ValueError(f"source mirror contains an unexpected object: {target}")
    removed = 0
    for relative in sorted(existing.keys() - wanted):
        existing[relative].unlink()
        removed += 1
    source_dirs = {parent for relative in wanted for parent in _posix_parents(relative)}
    stale_dirs = {parent for relative in existing for parent in _posix_parents(relative)}
    for directory in sorted(stale_dirs - source_dirs, key=len, reverse=True):
        try:
            (mirror_root / directory).rmdir()
        except OSError:
            pass
    manifest = _SourceManifest()
    floor_ns = not_before_ns + 1_000_000_000 if not_before_ns else 0
    written = 0
    reused_files = reused_bytes = 0
    for relative in sorted(wanted):
        path = source.get(relative)
        cached = source_manifest.contents.get(relative) if seal_capture else None
        data = None
        digest = None
        if cached is not None:
            source_stamp, data = cached[1:]
            digest = source_manifest.entries[relative]
            reused_files += 1
            reused_bytes += len(data)
        else:
            if path is None:
                raise AdmittedSourceUnavailable(relative, "admitted source is no longer available before Cargo")
            try:
                source_stamp = _source_file_stamp(path)
            except (FileNotFoundError, NotADirectoryError) as error:
                if not seal_capture:
                    raise
                raise AdmittedSourceUnavailable(relative) from error
        if not seal_capture:
            manifest.stamps[relative] = source_stamp
        size = source_stamp[3]
        mode = _source_mode(source_manifest.stamps[relative][2] if seal_capture else source_stamp[2])
        admitted_digest = source_manifest.entries[relative] if seal_capture else None
        target = mirror_root / relative
        try:
            target_stamp = _source_file_stamp(target)
        except FileNotFoundError:
            target_stamp = None
        if target_stamp is not None and target_stamp[3] == size:
            if digest is None:
                with _open_mirror_input(source_root, relative, path, seal_capture=seal_capture) as handle:
                    digest, read_size = _stream_source_content(handle, size)
                if read_size != size or not _source_stamp_matches(path, source_stamp):
                    if seal_capture:
                        raise AdmittedSourceUnavailable(relative)
                    raise RuntimeError(f"source changed during mirror synchronization: {relative}")
            if seal_capture and digest != admitted_digest:
                raise AdmittedSourceUnavailable(relative)
            try:
                with target.open("rb") as handle:
                    matching = _stream_source_content(handle, size) == (digest, size)
                matching &= _source_stamp_matches(target, target_stamp)
            except FileNotFoundError:
                matching = False
            if matching:
                manifest.record_digest(relative, digest, size, mode)
                continue
        target.parent.mkdir(parents=True, exist_ok=True)
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(mode="wb", prefix=".source-mirror-", dir=target.parent,
                                             delete=False) as output:
                temporary = Path(output.name)
                if data is not None:
                    output.write(data)
                else:
                    with _open_mirror_input(source_root, relative, path, seal_capture=seal_capture) as handle:
                        copied_digest, copied_size = _stream_source_content(handle, size, output)
                    if (copied_size != size or (digest is not None and copied_digest != digest)
                            or not _source_stamp_matches(path, source_stamp)):
                        if seal_capture:
                            raise AdmittedSourceUnavailable(relative)
                        raise RuntimeError(f"source changed while copying to the mirror: {relative}")
                    digest = copied_digest
            if seal_capture and digest != admitted_digest:
                raise AdmittedSourceUnavailable(relative)
            os.replace(temporary, target)
            temporary = None  # The owned temporary name was consumed by replace.
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)
        manifest.record_digest(relative, digest, size, mode)
        if time.time_ns() < floor_ns:
            os.utime(target, ns=(floor_ns, floor_ns))
        written += 1
    # Cargo rewinds dep-info to compilation start. Do not start it while a
    # deliberately advanced input timestamp is still in the future.
    while written and (remaining_ns := floor_ns - time.time_ns()) > 0:
        check_operation()
        time.sleep(min(remaining_ns / 1_000_000_000, 0.05))
    if not seal_capture:
        _require_matching_source_observation(source_root, source, manifest, materialize_internal_file_links)
    return {
        "root": str(mirror_root),
        **manifest.summary(),
        "written": written,
        "removed": removed,
        "reusedSourceFiles": reused_files,
        "reusedSourceBytes": reused_bytes,
        "syncMs": round((time.perf_counter() - started) * 1000, 1),
        "entries": manifest.entries,
    }


def _cargo_configs_from(directory: Path) -> list[tuple[str, str]]:
    """Compare uncopied Cargo configuration by origin as well as content."""

    directory = Path(os.path.abspath(directory))
    found = []
    for current in (directory, *directory.parents):
        for name in (".cargo/config.toml", ".cargo/config", *SOURCE_TREE_FILES):
            path = current / name
            if path.is_file():
                # Cargo paths are relative to the config's origin, even
                # when two files have byte-identical contents. Toolchain files
                # select by contents; path-specific rustup overrides are separate.
                origin = name
                if name.startswith(".cargo/"):
                    origin = str(path)
                    # Normalize ordinary case aliases without conflating
                    # distinct NTFS case siblings or redirected ancestors.
                    try:
                        if all((info := _lane_path_observation(parent)) is not None
                               and not _observation_is_indirect(info)
                               for parent in (current, *current.parents)):
                            origin = str(current.resolve(strict=True) / name)
                    except OSError:
                        pass  # Keep the conservative lexical identity.
                found.append((origin, hashlib.sha256(path.read_bytes()).hexdigest()))
    return found


def _source_mirror_ineligibility(command: Sequence[str], repo_root: Path) -> str | None:
    """Why a command cannot build from a relocated copy of its source root."""
    if not command or Path(command[0]).stem.lower() != "cargo":
        return "not a direct Cargo command"
    index = _cargo_subcommand_index(command)
    if index is None or command[index] not in SOURCE_MIRROR_SUBCOMMANDS:
        return "not a Cargo build/check command"
    root = source_root_identity(repo_root.resolve())
    tokens = iter(command[1:])
    for token in tokens:
        if token in ("--manifest-path", "-C", "-Z") or token.startswith(
            ("--manifest-path=", "-C", "-Z", "--target-dir")
        ):
            return f"explicit Cargo path option {token.split('=', 1)[0]}"
        if token == "--config" or token.startswith("--config="):
            value = token.split("=", 1)[1] if "=" in token else next(tokens, "")
            if "=" not in value:
                return "Cargo --config file"
        if root in os.path.normcase(token):
            return "argument names the source root"
    cwd = source_root_identity(Path.cwd().resolve())
    if cwd != root and not cwd.startswith(root.rstrip(os.sep) + os.sep):
        return "working directory is outside the source root"
    return None


def _source_mirror_skip_reason(
    mode: str,
    *,
    command: Sequence[str],
    repo_root: Path,
    external: bool,
    mirrors_root: Path,
    source_lane: Path | None,
    freeze_requested: bool = False,
) -> str | None:
    """None when the build should use the shared mirror lanes, else why not."""
    if mode == "never":
        return "disabled by --source-mirror never"
    reason = _source_mirror_ineligibility(command, repo_root)
    # Explicit bundles need a stable build source even in a live checkout.
    # Reuse the existing mirror; ordinary in-place builds keep their warm lane.
    if reason is None and mode == "auto" and not freeze_requested:
        if not external:
            reason = "owning checkout builds in place"
        elif (repo_root / ".git").exists():
            reason = "checkout with .git builds in place"
        elif source_lane is not None and _is_warm_lane_dir(source_lane):
            reason = "existing warm lane for this source root"
    # Mirrors copy the source root. Normalize ".." before choosing its parent,
    # or the invocation directory's own config can look like ancestor config.
    if reason is None:
        source_parent = Path(os.path.abspath(repo_root)).parent
        if _cargo_configs_from(source_parent) != _cargo_configs_from(mirrors_root):
            reason = "Cargo/rustup files above the source root differ from the mirror's"
    return reason


def _mirror_state_path(mirrors_root: Path, target_dir: Path) -> Path:
    key = hashlib.sha256(source_root_identity(target_dir).encode("utf-8")).hexdigest()[:16]
    return mirrors_root / f"{key}.json"


def _mirror_slot_distance(mirrors_root: Path, wanted: Mapping[str, str]) -> Callable[[Path], int]:
    """Files whose content differs between a mirror slot's last sync and `wanted`.

    Picking the nearest free slot keeps alternating arms in their own warm slot.
    Slots without recorded entries rank last.
    """
    cache: dict[str, tuple[int, int]] = {}

    def distance(lane_dir: Path) -> int:
        state_path = _mirror_state_path(mirrors_root, lane_dir.resolve())
        try:
            stamp = state_path.stat().st_mtime_ns
        except OSError:
            return len(wanted) + 1
        cached = cache.get(str(state_path))
        if cached is not None and cached[0] == stamp:
            return cached[1]
        try:
            entries = json.loads(state_path.read_text(encoding="utf-8")).get("entries")
        except (OSError, ValueError, AttributeError):
            entries = None
        value = (
            sum(1 for key in wanted.keys() | entries.keys() if wanted.get(key) != entries.get(key))
            if isinstance(entries, dict)
            else len(wanted) + 1
        )
        cache[str(state_path)] = (stamp, value)
        return value

    return distance


def _pin_verification_source(destination: Path, root: Path, digest: str) -> tuple[Path, dict[str, object]]:
    """Use the named, as-yet-unpublished bundle as the durable retry identity."""
    bundle = source_root_identity(destination.resolve())
    requested = {"version": 1, "bundle": bundle, "sourceRoot": source_root_identity(root.resolve()),
                 "sourceSha256": digest}
    key = hashlib.sha256(bundle.encode("utf-8")).hexdigest()
    pin = BUILD_ROOT / "verification-source-pins" / f"{key}.json"

    def read():
        with pin.open("rb") as handle:
            return json.loads(handle.read(128 * 1024 + 1))

    try:
        recorded = read()
    except FileNotFoundError:
        try:
            write_json_atomic(pin, requested, exclusive=True)
        except FileExistsError:
            recorded = read()
        else:
            return pin, requested
    if (not isinstance(recorded, dict) or recorded.get("version") != 1
            or recorded.get("bundle") != bundle or not isinstance(recorded.get("sourceRoot"), str)
            or re.fullmatch(r"[0-9a-f]{64}", str(recorded.get("sourceSha256"))) is None):
        raise ValueError(f"invalid verification source pin: {pin}")
    if recorded["sourceRoot"] != requested["sourceRoot"]:
        raise ValueError(f"verification build is pinned to workspace {recorded['sourceRoot']}; "
                         f"retry from that workspace ({pin}); Cargo was not started")
    if recorded["sourceSha256"] != digest:
        # The destination is still unpublished, so no bundle holds the earlier
        # capture. The caller rebinds the pin once it owns the destination.
        return pin, {**requested, "supersededSourceSha256": recorded["sourceSha256"]}
    return pin, requested


def _parse_expected_source_files(values: Sequence[str]) -> dict[str, str | None]:
    expected = {}
    for value in values:
        relative, separator, digest = value.rpartition("=")
        parts = relative.split("/")
        if (not separator or any(part in ("", ".", "..") for part in parts)
                or any(char in relative for char in ("\\", ":", "\0"))
                or any(os.path.isreserved(part) for part in parts)):
            raise ValueError(f"--expected-source-file requires a repository-relative POSIX path: {value!r}")
        if digest != "absent" and not re.fullmatch(r"[0-9a-fA-F]{64}", digest):
            raise ValueError(f"--expected-source-file needs a SHA-256 or absent: {relative!r}")
        identity = None if digest == "absent" else digest.lower()
        if relative in expected and expected[relative] != identity:
            raise ValueError(f"conflicting expected source identities for {relative!r}")
        expected[relative] = identity
    return expected


def _require_removed_source_files(root: Path, paths: Sequence[str]) -> None:
    for relative in paths:
        current = root
        parts = relative.split("/")
        for index, part in enumerate(parts):
            current = current / part
            observation = _lane_path_observation(current)
            if observation is None:
                break
            if index == len(parts) - 1:
                raise ValueError(f"expected source path to be absent: {relative!r}")
            if _observation_is_indirect(observation) or not stat.S_ISDIR(observation.st_mode):
                raise ValueError(f"cannot verify absent source path through {current}")


def _capture_build_source(
    root: Path, entries: Mapping[str, str], paths: Sequence[str],
) -> dict[str, str]:
    remaining = 4 * BYTES_PER_MIB
    captured = {}
    for relative in paths:
        if relative not in entries or relative in captured:
            raise ValueError(f"invalid or duplicate captured source file: {relative}")
        with (root / relative).open("rb") as handle:
            data = handle.read(remaining // 4 * 3 + 1)
        if len(data) > remaining // 4 * 3:
            raise ValueError("captured source files exceed the 4 MiB encoded limit")
        if hashlib.sha256(data).hexdigest() != entries[relative]:
            raise RuntimeError(f"source changed before Cargo: {relative}")
        encoded = base64.b64encode(data).decode("ascii")
        captured[relative] = encoded
        remaining -= len(encoded)
    return captured
