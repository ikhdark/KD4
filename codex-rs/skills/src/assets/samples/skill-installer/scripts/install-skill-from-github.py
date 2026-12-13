#!/usr/bin/env python3
"""Install a skill from a GitHub repo path into $CODEX_HOME/skills."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import locale
import os
import stat
import shutil
import subprocess
import sys
import tempfile
import time
import unicodedata
import urllib.error
import urllib.parse
import zipfile
from pathlib import PureWindowsPath

from github_utils import github_download
from publish_directory import publish_directory

DEFAULT_REF = "main"
INSTALL_TIMEOUT = 300
ARCHIVE_LIMIT = 512 * 1024 * 1024
EXPANDED_LIMIT = 2 * 1024 * 1024 * 1024


@dataclass
class Args:
    url: str | None = None
    repo: str | None = None
    path: list[str] | None = None
    ref: str | None = None
    dest: str | None = None
    name: str | None = None
    method: str = "auto"


@dataclass
class Source:
    owner: str
    repo: str
    ref: str
    paths: list[str]
    repo_url: str | None = None


class InstallError(Exception):
    pass


def _codex_home() -> str:
    return os.environ.get("CODEX_HOME") or os.path.expanduser("~/.codex")


def _tmp_root() -> str:
    base = os.path.join(tempfile.gettempdir(), "codex")
    os.makedirs(base, exist_ok=True)
    return base


def _repo_identity(owner: str, repo: str) -> tuple[str, str]:
    repo = repo.removesuffix(".git")
    allowed = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-"
    if any(not part or part in (".", "..") or not all(c in allowed for c in part)
           for part in (owner, repo)):
        raise InstallError("Invalid GitHub owner or repository.")
    return owner, repo


def _parse_github_url(url: str, explicit_ref: str | None) -> tuple[str, str, str, str | None]:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("http", "https") or parsed.netloc.lower() != "github.com":
        raise InstallError("Only GitHub HTTPS or HTTP URLs are supported.")
    parts = [urllib.parse.unquote(p) for p in parsed.path.split("/") if p]
    if len(parts) < 2:
        raise InstallError("Invalid GitHub URL.")
    owner, repo = _repo_identity(*parts[:2])
    ref = explicit_ref or DEFAULT_REF
    tail = parts[2:]
    if tail and tail[0] in ("tree", "blob"):
        kind, *components = tail
        if not components:
            raise InstallError("GitHub URL missing ref.")
        if explicit_ref is None:
            ref, *tail = components
        else:
            for end in range(1, len(components) + 1):
                candidate = "/".join(components[:end])
                if candidate == explicit_ref:
                    tail = components[end:]
                    break
                if not explicit_ref.startswith(candidate + "/"):
                    raise InstallError("--ref does not match the URL; use --repo with --path for a different ref.")
            else:
                raise InstallError("--ref does not match the URL.")
        if kind == "blob":
            if not tail or tail[-1] != "SKILL.md":
                raise InstallError("Only blob links to SKILL.md are supported.")
            tail = tail[:-1] or ["."]
    return owner, repo, ref, "/".join(tail) or None


def _download_repo_zip(
    owner: str, repo: str, ref: str, dest_dir: str, paths: list[str], deadline: float
) -> str:
    owner, repo, ref = (
        urllib.parse.quote(value, safe="") for value in (owner, repo, ref)
    )
    zip_url = f"https://codeload.github.com/{owner}/{repo}/zip/{ref}"
    zip_path = os.path.join(dest_dir, "repo.zip")
    try:
        github_download(zip_url, "codex-skill-install", zip_path, deadline, ARCHIVE_LIMIT)
    except urllib.error.HTTPError as exc:
        raise InstallError(f"Download failed: HTTP {exc.code}") from exc
    with zipfile.ZipFile(zip_path, "r") as zip_file:
        _safe_extract_zip(zip_file, dest_dir, paths, deadline)
        top_levels = {name.split("/")[0] for name in zip_file.namelist() if name}
    if not top_levels:
        raise InstallError("Downloaded archive was empty.")
    if len(top_levels) != 1:
        raise InstallError("Unexpected archive layout.")
    return os.path.join(dest_dir, next(iter(top_levels)))


def _remaining(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise InstallError("Skill installation exceeded its time budget.")
    return remaining


class GitCloneFailure(InstallError):
    pass


def _read_git_output(path: str) -> str:
    # Use a separate file position from inherited write handles. On Windows
    # O_TEMPORARY shares delete access with the still-open temporary file.
    def open_reader(name, flags):
        return os.open(name, flags | getattr(os, "O_TEMPORARY", 0))

    with open(path, "rb", opener=open_reader) as output:
        size = os.fstat(output.fileno()).st_size
        text = output.read(size).decode(locale.getpreferredencoding(False), errors="replace")
    return text.replace("\r\n", "\n").replace("\r", "\n")


def _run_git(args: list[str], deadline: float, *, clone=False) -> str:
    # On Windows, run() drains PIPEs without a timeout after killing Git.
    # A helper inheriting a pipe can prevent EOF even after Git has exited.
    with tempfile.NamedTemporaryFile() as stdout, tempfile.NamedTemporaryFile() as stderr:
        command_deadline = min(deadline, time.monotonic() + 90)
        timeout = _remaining(command_deadline)
        env = {**os.environ, "GIT_TERMINAL_PROMPT": "0"}
        if os.name == "nt":
            from windows_git_job import run_in_job

            returncode = run_in_job(args, stdout, stderr, env, timeout)
        else:
            result = subprocess.run(
                args, stdout=stdout, stderr=stderr,
                timeout=_remaining(command_deadline), stdin=subprocess.DEVNULL,
                env=env,
            )
            returncode = result.returncode
        if returncode != 0:
            failure = GitCloneFailure if clone else InstallError
            raise failure(_read_git_output(stderr.name).strip() or "Git command failed.")
        return _read_git_output(stdout.name)


def _portable_path_key(path: str) -> str:
    return unicodedata.normalize("NFD", os.path.normcase(path)).casefold()


def _extract_member(zip_file, info, dest_dir, deadline, selected):
    _remaining(deadline)
    mode = info.external_attr >> 16 if info.create_system == 3 else 0
    if selected:
        if stat.S_IFMT(mode) not in (0, stat.S_IFREG, stat.S_IFDIR):
            raise InstallError(f"Skill archive contains a non-regular entry: {info.filename}")
        if info.is_dir():
            zip_file.extract(info, dest_dir)
            return
        # Reuse ZipFile's native extraction naming rules, which are required
        # for the fallback path. The bytes themselves are copied in bounded
        # chunks so a large member can't bypass the deadline.
        name = info.filename.replace("/", os.sep)
        if os.altsep:
            name = name.replace(os.altsep, os.sep)
        name = os.path.splitdrive(name)[1]
        name = os.sep.join(part for part in name.split(os.sep) if part not in ("", ".", ".."))
        if os.name == "nt":
            name = zipfile.ZipFile._sanitize_windows_name(name, os.sep)
        path = os.path.normpath(os.path.join(dest_dir, name))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with zip_file.open(info) as source, open(path, "wb") as output:
            while chunk := source.read(64 * 1024):
                _remaining(deadline)
                output.write(chunk)
        if os.name != "nt" and mode & 0o111:
            os.chmod(path, stat.S_IMODE(os.stat(path).st_mode) | (mode & 0o111))
        _remaining(deadline)
    elif not info.is_dir():
        # Keep the existing whole-archive integrity contract even when only
        # selected members are written to disk.
        with zip_file.open(info) as source:
            while source.read(64 * 1024):
                _remaining(deadline)


def _safe_extract_zip(
    zip_file: zipfile.ZipFile, dest_dir: str, paths: list[str], deadline: float
) -> None:
    dest_root = os.path.realpath(dest_dir)
    members = zip_file.infolist()
    if sum(info.file_size for info in members) > EXPANDED_LIMIT:
        raise InstallError("Archive exceeds the expanded-size budget; use Git sparse checkout.")
    for info in members:
        extracted_path = os.path.realpath(os.path.join(dest_dir, info.filename))
        if extracted_path == dest_root or extracted_path.startswith(dest_root + os.sep):
            continue
        raise InstallError("Archive contains files outside the destination.")
    roots = {info.filename.split("/")[0] for info in members if info.filename}
    if len(roots) != 1:
        raise InstallError("Unexpected archive layout.")
    # Select using normalized Unicode keys. Native aliases or ambiguous
    # paths still use the existing full extractor to preserve path behavior.
    ordinary = True
    is_reserved = getattr(os.path, "isreserved", None)
    def needs_native_windows_name(part: str) -> bool:
        return (
            any(ch in part for ch in '<>:"|?*')
            or any(ord(ch) < 32 for ch in part)
            or part.endswith((".", " "))
            or (is_reserved(part) if is_reserved else PureWindowsPath(part).is_reserved())
        )

    files: set[str] = set()
    directories: set[str] = set()
    members_by_name: set[str] = set()
    for info in members:
        parts = info.filename.rstrip("/").split("/")
        if not all(parts) or any(part in (".", "..") for part in parts):
            ordinary = False
        if len(parts) == 1 and not info.is_dir():
            ordinary = False
        if os.name == "nt" and (
            "\\" in info.filename
            or any("~" in part or needs_native_windows_name(part) for part in parts)
        ):
            ordinary = False
        if not ordinary:
            break
        logical = _portable_path_key(info.filename.rstrip("/"))
        if logical in members_by_name or logical in files or (
            not info.is_dir() and logical in directories
        ):
            ordinary = False
            break
        members_by_name.add(logical)
        (directories if info.is_dir() else files).add(logical)
        directories.update(_portable_path_key("/".join(parts[:end])) for end in range(1, len(parts)))
    if files & directories:
        ordinary = False
    for selected in paths or []:
        components = selected.replace(os.sep, "/").split("/")
        if selected != "." and any(part in (".", "..") for part in components):
            ordinary = False
        if os.name == "nt" and selected != "." and any("~" in part or needs_native_windows_name(part) for part in components):
            ordinary = False
    if not ordinary:
        for info in members:
            _extract_member(zip_file, info, dest_dir, deadline, selected=True)
        return

    root = next(iter(roots))
    # Case folding can only widen selection on a case-sensitive filesystem;
    # ZipFile still writes every selected member with its original name.
    selected_roots = [
        _portable_path_key(os.path.realpath(os.path.join(dest_dir, root, selected)))
        for selected in paths or []
    ]
    for info in members:
        target = _portable_path_key(os.path.realpath(os.path.join(dest_dir, info.filename)))
        selected = any(os.path.commonpath((prefix, target)) == prefix for prefix in selected_roots)
        _extract_member(zip_file, info, dest_dir, deadline, selected)
    # Even an empty selection preserves the single-root archive layout.
    os.makedirs(os.path.join(dest_dir, root), exist_ok=True)


def _normalize_relative_path(path: str) -> str:
    if os.altsep:
        path = path.replace(os.altsep, os.sep)
    if (not path or "\x00" in path or os.path.splitdrive(path)[0]
            or os.path.isabs(path) or os.pardir in path.split(os.sep)):
        raise InstallError("Skill path must be a relative path inside the repo.")
    return os.path.normpath(path).replace(os.sep, "/")


def _validate_skill_name(name: str) -> None:
    altsep = os.path.altsep
    if (
        not name or '\x00' in name
        or os.path.splitdrive(name)[0]
        or os.path.sep in name
        or (altsep and altsep in name)
    ):
        raise InstallError("Skill name must be a single path segment.")
    if name in (".", ".."):
        raise InstallError("Invalid skill name.")


def _git_sparse_checkout(
    repo_url: str, ref: str, paths: list[str], dest_dir: str, deadline: float
) -> str:
    clone = ["git", "clone", "--filter=blob:none", "--depth", "1", "--sparse", "--single-branch"]
    repo_dir = os.path.join(tempfile.mkdtemp(prefix="git-branch-", dir=dest_dir), "repo")
    try:
        _run_git([*clone, "--branch", ref, "--", repo_url, repo_dir], deadline, clone=True)
    except GitCloneFailure as error:
        if "remote branch" not in str(error).lower() or "not found" not in str(error).lower():
            raise
        repo_dir = os.path.join(tempfile.mkdtemp(prefix="git-default-", dir=dest_dir), "repo")
        _run_git([*clone, "--", repo_url, repo_dir], deadline, clone=True)
    if "." in paths:
        _run_git(["git", "-C", repo_dir, "sparse-checkout", "disable"], deadline)
    else:
        _run_git(["git", "-C", repo_dir, "sparse-checkout", "set", "--", *paths], deadline)
    object_id = _run_git(
        ["git", "-C", repo_dir, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}"],
        deadline,
    ).strip()
    _run_git(["git", "-C", repo_dir, "checkout", "--detach", object_id], deadline)
    return repo_dir


def _validate_skill(path: str) -> None:
    if not os.path.isdir(path):
        raise InstallError(f"Skill path not found: {path}")
    skill_md = os.path.join(path, "SKILL.md")
    if not os.path.isfile(skill_md):
        raise InstallError("SKILL.md not found in selected skill directory.")


def _require_direct_checkout_tree(repo_root: str, relative: str) -> str:
    root = os.path.realpath(repo_root)
    if os.path.isabs(relative) or os.path.splitdrive(relative)[0]:
        raise InstallError(f"Skill path must be repository-relative: {relative}")
    if os.altsep:
        relative = relative.replace(os.altsep, os.sep)
    parts = [part for part in relative.split(os.sep) if part not in ("", os.curdir)]
    if not relative or os.pardir in parts:
        raise InstallError(f"Invalid skill checkout path: {relative}")

    def reject_indirect(path: str) -> None:
        state = os.lstat(path)
        if stat.S_ISLNK(state.st_mode) or (
            getattr(state, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
        ):
            raise InstallError(f"Skill checkout contains an indirect path: {path}")

    def traversal_error(error: OSError) -> None:
        raise InstallError(f"Unable to inspect skill checkout: {error}") from error

    git_root = not parts and os.path.isdir(os.path.join(root, '.git'))
    current = root
    try:
        for part in parts:
            current = os.path.join(current, part)
            reject_indirect(current)
        for directory, dirs, files in os.walk(current, onerror=traversal_error):
            if git_root and directory == root and '.git' in dirs:
                dirs.remove('.git')
            for name in (*dirs, *files):
                reject_indirect(os.path.join(directory, name))
    except OSError as error:
        traversal_error(error)
    return current


def _copy_skill(src: str, dest_dir: str, *, omit_git_metadata: bool = False) -> None:
    parent = os.path.dirname(dest_dir)
    os.makedirs(parent, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".skill-install-", dir=parent) as staging:
        candidate = os.path.join(staging, "skill")
        def ignore_metadata(directory, names):
            return {'.git'} if omit_git_metadata and directory == src and '.git' in names else set()

        shutil.copytree(src, candidate, symlinks=True, ignore=ignore_metadata)
        _validate_skill(candidate)
        publish_directory(candidate, dest_dir)


def _build_repo_url(owner: str, repo: str) -> str:
    return f"https://github.com/{owner}/{repo}.git"


def _build_repo_ssh(owner: str, repo: str) -> str:
    return f"git@github.com:{owner}/{repo}.git"


def _prepare_repo(source: Source, method: str, tmp_dir: str, deadline: float) -> str:
    if method in ("download", "auto"):
        try:
            return _download_repo_zip(source.owner, source.repo, source.ref, tmp_dir, source.paths, deadline)
        except InstallError as exc:
            if method == "download":
                raise
            err_msg = str(exc)
            if "HTTP 401" in err_msg or "HTTP 403" in err_msg or "HTTP 404" in err_msg:
                pass
            else:
                raise
    if method in ("git", "auto"):
        repo_url = source.repo_url or _build_repo_url(source.owner, source.repo)
        try:
            return _git_sparse_checkout(repo_url, source.ref, source.paths, tmp_dir, deadline)
        except GitCloneFailure:
            repo_url = _build_repo_ssh(source.owner, source.repo)
            return _git_sparse_checkout(repo_url, source.ref, source.paths, tmp_dir, deadline)
    raise InstallError("Unsupported method.")


def _resolve_source(args: Args) -> Source:
    if args.url:
        owner, repo, ref, url_path = _parse_github_url(args.url, args.ref)
        if args.path is not None:
            paths = list(args.path)
        elif url_path:
            paths = [url_path]
        else:
            paths = []
        if not paths:
            raise InstallError("Missing --path for GitHub URL.")
        return Source(owner=owner, repo=repo, ref=ref, paths=paths)

    if not args.repo:
        raise InstallError("Provide --repo or --url.")
    if "://" in args.repo:
        return _resolve_source(
            Args(url=args.repo, repo=None, path=args.path, ref=args.ref)
        )

    repo_parts = [p for p in args.repo.split("/") if p]
    if len(repo_parts) != 2:
        raise InstallError("--repo must be in owner/repo format.")
    if not args.path:
        raise InstallError("Missing --path for --repo.")
    paths = list(args.path)
    owner, repo = _repo_identity(*repo_parts)
    return Source(
        owner=owner,
        repo=repo,
        ref=args.ref or DEFAULT_REF,
        paths=paths,
    )


def _default_dest() -> str:
    return os.path.join(_codex_home(), "skills")


def _parse_args(argv: list[str]) -> Args:
    parser = argparse.ArgumentParser(description="Install a skill from GitHub.")
    parser.add_argument("--repo", help="owner/repo")
    parser.add_argument("--url", help="https://github.com/owner/repo[/tree/ref/path]")
    parser.add_argument(
        "--path",
        nargs="+",
        help="Path(s) to skill(s) inside repo",
    )
    parser.add_argument("--ref", help="Git ref (provide it explicitly for URL refs containing slashes)")
    parser.add_argument("--dest", help="Destination skills directory")
    parser.add_argument(
        "--name", help="Destination skill name (defaults to basename of path)"
    )
    parser.add_argument(
        "--method",
        choices=["auto", "download", "git"],
        default="auto",
    )
    return parser.parse_args(argv, namespace=Args())


def main(argv: list[str]) -> int:
    args = _parse_args(argv)
    try:
        source = _resolve_source(args)
        if not source.paths:
            raise InstallError("No skill paths provided.")
        source.paths = [_normalize_relative_path(path) for path in source.paths]
        dest_root = os.path.abspath(args.dest or _default_dest())
        if args.name is not None and len(source.paths) != 1:
            raise InstallError("--name requires exactly one skill path.")
        targets = []
        names = set()
        for path in source.paths:
            skill_name = args.name if args.name is not None else path.rsplit("/", 1)[-1]
            if skill_name == "." and args.name is None:
                skill_name = source.repo
            _validate_skill_name(skill_name)
            dest_dir = os.path.join(dest_root, skill_name)
            key = _portable_path_key(dest_dir)
            if key in names:
                raise InstallError(f"Multiple skills would install to {dest_dir}")
            if os.path.lexists(dest_dir):
                raise InstallError(f"Destination already exists: {dest_dir}")
            names.add(key)
            targets.append((path, skill_name, dest_dir))
        deadline = time.monotonic() + INSTALL_TIMEOUT
        with tempfile.TemporaryDirectory(prefix="skill-install-", dir=_tmp_root()) as tmp_dir:
            repo_root = _prepare_repo(source, args.method, tmp_dir, deadline)
            validated = []
            for path, skill_name, dest_dir in targets:
                skill_src = _require_direct_checkout_tree(repo_root, path)
                _validate_skill(skill_src)
                validated.append((path, skill_src, skill_name, dest_dir))
            for path, skill_src, skill_name, dest_dir in validated:
                _remaining(deadline)
                _copy_skill(skill_src, dest_dir, omit_git_metadata=path == '.')
                print(f"Installed {skill_name} to {dest_dir}", flush=True)
        return 0
    except (InstallError, OSError, ValueError, subprocess.TimeoutExpired,
            zipfile.BadZipFile, RuntimeError) as exc:
        print(f"Error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
