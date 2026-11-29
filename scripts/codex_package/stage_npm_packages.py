#!/usr/bin/env python3
"""Stage one or more Codex npm packages for release."""

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import argparse
import errno
from concurrent.futures import as_completed
from contextlib import contextmanager
from dataclasses import dataclass
from functools import cache
import hashlib
import importlib.util
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import uuid
from pathlib import Path, PurePosixPath
from typing import Sequence
from urllib.parse import urlparse
import zipfile


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.common.atomic_json import write_json_atomic  # noqa: E402
from scripts.common.generated_output_lock import exclusive_file_lock  # noqa: E402
from scripts.common.process_owner import (  # noqa: E402
    run_owned,
    check_output_owned,
    OwnedThreadPoolExecutor as ThreadPoolExecutor,
    operation,
)
from scripts.codex_package.targets import BINARY_TARGETS  # noqa: E402
from scripts.codex_package.layout import sha256_file as file_sha256  # noqa: E402

from scripts.codex_package.stage_npm_archives import (  # noqa: E402
    DEFAULT_GHA_DOWNLOAD_WORKERS,
    download_worker_count_for,
    install_codex_package_archives,
    worker_count_for,
)

BUILD_SCRIPT = REPO_ROOT / "codex-cli" / "scripts" / "build_npm_package.py"
DEFAULT_GITHUB_REPO = "ikhdark/KD4"
COMPLETE_MARKER = ".complete"
VENDOR_COPY_MODES = ("auto", "copy", "hardlink")
MAX_CAPTURED_LOG_CHARS = 20_000


@dataclass(frozen=True, slots=True)
class WorkflowArtifact:
    name: str
    size_in_bytes: int
    artifact_id: int
    archive_sha256: str | None


@dataclass(frozen=True, slots=True)
class WorkflowRunReference:
    github_repo: str
    run_id: str


@dataclass(frozen=True, slots=True)
class StagePackageResult:
    package: str
    pack_output: Path
    log: str


def _gha_enabled() -> bool:
    return os.environ.get("GITHUB_ACTIONS") == "true"


def _gha_escape(value: str) -> str:
    return value.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def positive_int(value: str) -> int:
    parsed = int(value)
    if parsed <= 0:
        raise argparse.ArgumentTypeError("must be > 0")
    return parsed


@contextmanager
def _gha_group(title: str):
    if _gha_enabled():
        print(f"::group::{_gha_escape(title)}", flush=True)
    try:
        yield
    finally:
        if _gha_enabled():
            print("::endgroup::", flush=True)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Stage local Codex npm tarballs; this command never publishes.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "From the KD4 root, for a prehydrated canonical vendor tree:\n"
            '  python scripts/codex_package/stage_npm_packages.py --release-version 0.0.0-dev '
            '--vendor-src "C:/path/to/vendor" --package codex --package codex-sdk\n\n'
            "Native tarballs contain vendor/<target>/; the launcher and SDK do not embed\n"
            "native payloads. Current native packages do not require sandbox helpers.\n"
            "Local vendor input does not make SDK staging offline: pnpm installs dependencies\n"
            "with lifecycle scripts and the SDK builds before packing. When staged together,\n"
            "the SDK smoke install uses this run's launcher and host native tarballs. For an\n"
            "offline SDK smoke install, set NPM_CONFIG_OFFLINE=true and point NPM_CONFIG_CACHE\n"
            "at a prepared cache for the SDK's other dependencies.\n\n"
            "After interruption, rerun the original command with the same inputs and output\n"
            f"directory. A pending {ACTIVATION_JOURNAL} checks the request and tarball\n"
            "digests and resumes activation without downloading, building, or packing again.\n"
            "Before the journal exists, staging starts over. After reported success, the next\n"
            "run is new. If recovery refuses, keep the journal, tarballs, and hidden files."
        ),
    )
    parser.add_argument(
        "--release-version",
        required=True,
        help="Version to stage (e.g. 0.1.0 or 0.1.0-alpha.1).",
    )
    parser.add_argument(
        "--package",
        dest="packages",
        action="append",
        required=True,
        help=(
            "Repeat for multiple packages. codex expands to the launcher and native "
            f"packages for {', '.join(BINARY_TARGETS)}; codex-sdk stages the TypeScript SDK."
        ),
    )
    parser.add_argument(
        "--workflow-url",
        help="Explicit GitHub Actions run URL to download native artifacts from; requires gh access.",
    )
    parser.add_argument(
        "--vendor-src",
        type=Path,
        help=(
            "Prehydrated canonical vendor tree with one directory per selected target. "
            "Cannot be combined with --workflow-url or --workflow-name "
            "(including CODEX_STAGE_WORKFLOW_NAME)."
        ),
    )
    parser.add_argument(
        "--github-repo",
        default=os.environ.get("CODEX_STAGE_GITHUB_REPO"),
        help=(
            "GitHub repository to query for release artifacts, in owner/name form. "
            "Defaults to CODEX_STAGE_GITHUB_REPO, then the current gh repo, then ikhdark/KD4."
        ),
    )
    parser.add_argument(
        "--workflow-name",
        default=os.environ.get("CODEX_STAGE_WORKFLOW_NAME"),
        help=(
            "Explicit GitHub Actions workflow name/path to query when "
            "--workflow-url is not provided. There is no implicit workflow default."
        ),
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="Directory where npm tarballs should be written (default: dist/npm).",
    )
    parser.add_argument(
        "--keep-staging-dirs",
        action="store_true",
        help="Retain temporary staging directories instead of deleting them.",
    )
    parser.add_argument(
        "--max-download-workers",
        type=positive_int,
        default=None,
        help=(
            "Maximum parallel GitHub artifact downloads "
            f"(default: {DEFAULT_GHA_DOWNLOAD_WORKERS} on GitHub Actions, "
            "otherwise CPU count)."
        ),
    )
    parser.add_argument(
        "--max-stage-workers",
        type=positive_int,
        default=1,
        help="Maximum packages to stage in parallel (default: 1).",
    )
    parser.add_argument(
        "--cache-dir",
        type=Path,
        default=None,
        help=(
            "Persistent native artifact cache directory. By default a per-run "
            "temporary cache is used and deleted."
        ),
    )
    parser.add_argument(
        "--vendor-copy-mode",
        choices=VENDOR_COPY_MODES,
        default="auto",
        help=(
            "How cached vendor trees are materialized: auto uses hardlinks with "
            "copy fallback (default), copy always copies, hardlink requires links."
        ),
    )
    return parser.parse_args()


def resolve_github_repo(override: str | None) -> str:
    if override:
        return override
    try:
        repo = check_output_owned(
            ["gh", "repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            cwd=REPO_ROOT,
            text=True,
            stderr=subprocess.DEVNULL,
        ).strip()
    except (OSError, subprocess.CalledProcessError):
        repo = ""
    return repo or DEFAULT_GITHUB_REPO


def github_repo_cache_key(github_repo: str) -> str:
    return github_repo.replace("/", "__")


def parse_workflow_run_url(workflow_url: str) -> WorkflowRunReference:
    parsed = urlparse(workflow_url)
    parts = [part for part in parsed.path.split("/") if part]
    if (
        parsed.scheme.casefold() != "https"
        or parsed.netloc.casefold() != "github.com"
        or len(parts) != 5
        or parts[2] != "actions"
        or parts[3] != "runs"
        or not parts[4].isdigit()
    ):
        raise ValueError(
            "workflow URL must match "
            "https://github.com/<owner>/<repo>/actions/runs/<run-id>"
        )
    return WorkflowRunReference(
        github_repo=f"{parts[0]}/{parts[1]}",
        run_id=parts[4],
    )


def github_repo_from_workflow_url(workflow_url: str) -> str | None:
    try:
        return parse_workflow_run_url(workflow_url).github_repo
    except ValueError:
        return None


@cache
def load_build_module():
    spec = importlib.util.spec_from_file_location(
        "codex_build_npm_package", BUILD_SCRIPT
    )
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Unable to load module from {BUILD_SCRIPT}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def package_native_components() -> dict[str, set[str]]:
    return getattr(load_build_module(), "PACKAGE_NATIVE_COMPONENTS", {})


def package_expansions() -> dict[str, list[str]]:
    return getattr(load_build_module(), "PACKAGE_EXPANSIONS", {})


def codex_platform_packages() -> dict[str, dict[str, str]]:
    return getattr(load_build_module(), "CODEX_PLATFORM_PACKAGES", {})


def package_target_filters() -> dict[str, set[str]]:
    raw_filters = getattr(load_build_module(), "PACKAGE_TARGET_FILTERS", {})
    return {
        package: {targets} if isinstance(targets, str) else set(targets)
        for package, targets in raw_filters.items()
    }


def codex_package_component() -> str:
    return getattr(load_build_module(), "CODEX_PACKAGE_COMPONENT", "codex-package")


def native_components_for_package(package: str) -> tuple[str, ...]:
    return tuple(sorted(package_native_components().get(package, [])))


def native_targets_for_package(package: str) -> tuple[str, ...]:
    target_filter = package_target_filters().get(package)
    if target_filter is None:
        return tuple(BINARY_TARGETS)
    return tuple(target for target in BINARY_TARGETS if target in target_filter)


def native_component_key_for_package(
    package: str,
) -> tuple[tuple[str, ...], tuple[str, ...]]:
    return native_components_for_package(package), native_targets_for_package(package)


def collect_native_component_sets(
    packages: list[str],
) -> list[tuple[tuple[str, ...], tuple[str, ...]]]:
    component_sets: list[tuple[tuple[str, ...], tuple[str, ...]]] = []
    seen: set[tuple[tuple[str, ...], tuple[str, ...]]] = set()
    for package in packages:
        key = native_component_key_for_package(package)
        components, _targets = key
        if not components or key in seen:
            continue
        seen.add(key)
        component_sets.append(key)
    return component_sets


def expand_packages(packages: list[str]) -> list[str]:
    expanded: list[str] = []
    for package in packages:
        for expanded_package in package_expansions().get(package, [package]):
            if expanded_package in expanded:
                continue
            expanded.append(expanded_package)
    return expanded


def resolve_release_workflow(
    version: str, github_repo: str, workflow_name: str
) -> dict:
    stdout = check_output_owned(
        [
            "gh",
            "run",
            "list",
            "--repo",
            github_repo,
            "--branch",
            f"rust-v{version}",
            "--json",
            "workflowName,url,headSha,status,conclusion",
            "--workflow",
            workflow_name,
            "--jq",
            "first(.[])",
        ],
        cwd=REPO_ROOT,
        text=True,
    )
    workflow = json.loads(stdout or "null")
    if not workflow:
        raise RuntimeError(
            f"Unable to find workflow {workflow_name!r} for version {version} in {github_repo}."
        )
    return workflow


def resolve_workflow_url(
    version: str, override: str | None, github_repo: str | None, workflow_name: str | None
) -> tuple[str, str | None, str]:
    if override:
        reference = parse_workflow_run_url(override)
        github_repo = github_repo or reference.github_repo
        stdout = check_output_owned(
            [
                "gh",
                "run",
                "view",
                reference.run_id,
                "--repo",
                reference.github_repo,
                "--json",
                "url,headSha,status,conclusion",
            ],
            cwd=REPO_ROOT,
            text=True,
        )
        workflow = json.loads(stdout)
        workflow["url"] = override
    elif workflow_name:
        github_repo = resolve_github_repo(github_repo)
        workflow = resolve_release_workflow(version, github_repo, workflow_name)
    else:
        raise ValueError(
            "--workflow-url is required unless an explicit --workflow-name or "
            "CODEX_STAGE_WORKFLOW_NAME is provided"
        )

    if workflow.get("status") != "completed" or workflow.get("conclusion") != "success":
        raise RuntimeError(
            "native artifact workflow must be completed successfully; "
            f"status={workflow.get('status')!r}, conclusion={workflow.get('conclusion')!r}"
        )
    return workflow["url"], workflow.get("headSha"), github_repo


def workflow_id_from_url(workflow_url: str) -> str:
    return parse_workflow_run_url(workflow_url).run_id


def ensure_source_matches_workflow(
    expected_head_sha: str,
    *,
    repo_root: Path = REPO_ROOT,
    owned_paths: Sequence[Path] = (),
) -> None:
    current_head_sha = check_output_owned(
        ["git", "rev-parse", "HEAD"], cwd=repo_root, text=True
    ).strip()
    dirty_output = check_output_owned(
        ["git", "status", "--porcelain=v1", "-z", "--untracked-files=all"],
        cwd=repo_root,
    )
    dirty_records = parse_porcelain_v1_z(dirty_output)
    owned_roots = [path.resolve() for path in owned_paths]
    repo_root = repo_root.resolve()
    if any(path == repo_root for path in owned_roots):
        raise ValueError(
            "script-owned source-validation path cannot be the repository root"
        )
    dirty_records = [
        paths
        for paths in dirty_records
        if not paths
        or not all(
            any(
                (repo_root / path).resolve(strict=False).is_relative_to(owned_root)
                for owned_root in owned_roots
            )
            for path in paths
        )
    ]
    problems = []
    if current_head_sha.casefold() != expected_head_sha.casefold():
        problems.append(
            f"checkout HEAD {current_head_sha} != workflow HEAD {expected_head_sha}"
        )
    if dirty_records:
        problems.append("checkout has uncommitted changes")
    if not problems:
        return
    message = "; ".join(problems)
    raise RuntimeError(f"refusing source/native mismatch: {message}")


def parse_porcelain_v1_z(output: bytes) -> list[tuple[Path, ...]]:
    fields = output.split(b"\0")
    records: list[tuple[Path, ...]] = []
    index = 0
    while index < len(fields):
        entry = fields[index]
        index += 1
        if not entry:
            continue
        if len(entry) < 4 or entry[2:3] != b" ":
            raise RuntimeError("unexpected git status --porcelain=v1 -z record")
        status = entry[:2]
        paths = [Path(os.fsdecode(entry[3:]))]
        if b"R" in status or b"C" in status:
            if index >= len(fields) or not fields[index]:
                raise RuntimeError("incomplete rename/copy record from git status")
            paths.append(Path(os.fsdecode(fields[index])))
            index += 1
        records.append(tuple(paths))
    return records


@cache
def list_workflow_artifacts(
    workflow_id: str, github_repo: str
) -> tuple[WorkflowArtifact, ...]:
    stdout = check_output_owned(
        [
            "gh",
            "api",
            f"repos/{github_repo}/actions/runs/{workflow_id}/artifacts",
            "--paginate",
            "--jq",
            '.artifacts[] | [.id, .name, .size_in_bytes, (.digest // "")] | @tsv',
        ],
        cwd=REPO_ROOT,
        text=True,
    )
    artifacts = []
    for line in stdout.splitlines():
        if not line.strip():
            continue
        artifact_id, name, size_in_bytes, digest = line.split("\t", 3)
        archive_sha256 = None
        if digest:
            match = re.fullmatch(r"sha256:([0-9a-fA-F]{64})", digest)
            if match is None:
                raise RuntimeError(
                    f"workflow artifact {name!r} has unsupported digest {digest!r}"
                )
            archive_sha256 = match.group(1).lower()
        artifacts.append(
            WorkflowArtifact(name, int(size_in_bytes), int(artifact_id), archive_sha256)
        )
    return tuple(artifacts)


def install_native_components(
    workflow_url: str,
    github_repo: str,
    components: set[str],
    targets: Sequence[str],
    vendor_root: Path,
    artifacts_dir: Path,
    *,
    extracted_cache_dir: Path | None = None,
    max_download_workers: int | None = None,
    vendor_copy_mode: str = "auto",
) -> None:
    if not components:
        return

    vendor_dir = vendor_root / "vendor"
    vendor_dir.mkdir(parents=True, exist_ok=True)

    workflow_id = workflow_id_from_url(workflow_url)
    print(f"Downloading native artifacts from workflow {workflow_id}...", flush=True)
    with _gha_group(f"Download native artifacts from workflow {workflow_id}"):
        artifacts_dir.mkdir(parents=True, exist_ok=True)
        install_from_workflow_artifacts(
            workflow_id,
            github_repo,
            artifacts_dir,
            sorted(components),
            targets,
            vendor_dir,
            extracted_cache_dir=extracted_cache_dir,
            max_download_workers=max_download_workers,
            vendor_copy_mode=vendor_copy_mode,
        )
    print(f"Installed native dependencies into {vendor_dir}", flush=True)


def install_from_workflow_artifacts(
    workflow_id: str,
    github_repo: str,
    artifacts_dir: Path,
    components: Sequence[str],
    targets: Sequence[str],
    vendor_dir: Path,
    *,
    extracted_cache_dir: Path | None = None,
    max_download_workers: int | None = None,
    vendor_copy_mode: str = "auto",
) -> None:
    unknown_components = sorted(
        set(components) - {codex_package_component()}
    )
    if unknown_components:
        raise ValueError(
            "unregistered native component(s): " + ", ".join(unknown_components)
        )
    artifacts = select_target_artifacts(workflow_id, github_repo, components, targets)
    download_artifacts(
        github_repo, artifacts_dir, artifacts, max_download_workers
    )
    if codex_package_component() in components:
        install_codex_package_archives(
            artifacts_dir,
            vendor_dir,
            targets,
            extracted_cache_dir,
            vendor_copy_mode=vendor_copy_mode,
            selected_archives={
                target: _workflow_artifact_dir(artifacts_dir, github_repo, artifact)
                / f"codex-package-{target}.tar.gz"
                for target, artifact in zip(targets, artifacts, strict=True)
            },
        )


def select_target_artifacts(
    workflow_id: str,
    github_repo: str,
    components: Sequence[str],
    targets: Sequence[str] = BINARY_TARGETS,
) -> list[WorkflowArtifact]:
    needs_target_artifacts = codex_package_component() in components
    if not needs_target_artifacts:
        return []

    artifacts_by_name: dict[str, WorkflowArtifact] = {}
    for artifact in list_workflow_artifacts(workflow_id, github_repo):
        if artifact.name in artifacts_by_name:
            raise RuntimeError(f"duplicate workflow artifact name: {artifact.name}")
        artifacts_by_name[artifact.name] = artifact
    selected_artifacts: list[WorkflowArtifact] = []
    for target in targets:
        for artifact_name in [target, f"{target}-unsigned"]:
            artifact = artifacts_by_name.get(artifact_name)
            if artifact is not None:
                if artifact.archive_sha256 is None:
                    raise RuntimeError(
                        f"workflow artifact {artifact.name!r} has no authoritative sha256 digest"
                    )
                selected_artifacts.append(artifact)
                break
        else:
            raise FileNotFoundError(
                f"Expected workflow artifact not found for target {target}"
            )

    return selected_artifacts


def download_artifacts(
    github_repo: str,
    dest_dir: Path,
    artifacts: Sequence[WorkflowArtifact],
    max_workers: int | None = None,
) -> None:
    total_bytes = sum(artifact.size_in_bytes for artifact in artifacts)
    print(
        f"Downloading {len(artifacts)} artifacts ({format_bytes(total_bytes)})",
        flush=True,
    )
    if not artifacts:
        return

    worker_count = download_worker_count_for(len(artifacts), max_workers)
    with ThreadPoolExecutor(max_workers=worker_count) as executor:
        futures = [
            executor.submit(
                download_single_artifact, github_repo, dest_dir, artifact
            )
            for artifact in artifacts
        ]
        for future in as_completed(futures):
            future.result()


def _workflow_artifact_dir(
    dest_dir: Path, github_repo: str, artifact: WorkflowArtifact
) -> Path:
    # Concurrent runs can select different generations with the same name.
    # Only an identical, verified generation may be reused at this path.
    identity = [github_repo, artifact.artifact_id, artifact.name,
                artifact.size_in_bytes, artifact.archive_sha256]
    key = hashlib.sha256(json.dumps(identity, separators=(",", ":")).encode()).hexdigest()
    return dest_dir / ".workflow-artifacts" / key


def download_single_artifact(
    github_repo: str, dest_dir: Path, artifact: WorkflowArtifact
) -> None:
    if artifact.archive_sha256 is None:
        raise RuntimeError(
            f"workflow artifact {artifact.name!r} has no authoritative sha256 digest"
        )
    artifact_dir = _workflow_artifact_dir(dest_dir, github_repo, artifact)
    dest_dir = artifact_dir.parent
    dest_dir.mkdir(parents=True, exist_ok=True)
    cache_key = artifact_dir.name
    if artifact_is_complete(artifact_dir, artifact):
        print(
            f"  using cached {artifact.name} ({format_bytes(artifact.size_in_bytes)})",
            flush=True,
        )
        return

    lock_path = dest_dir / f".{cache_key}.lock"
    with exclusive_file_lock(lock_path):
        if artifact_is_complete(artifact_dir, artifact):
            print(
                f"  using cached {artifact.name} ({format_bytes(artifact.size_in_bytes)})",
                flush=True,
            )
            return

        temp_dir = (
            dest_dir / f".{cache_key}.tmp-{os.getpid()}-{threading.get_ident()}"
        )
        shutil.rmtree(temp_dir, ignore_errors=True)
        temp_dir.mkdir(parents=True, exist_ok=True)
        try:
            print(
                f"  downloading {artifact.name} ({format_bytes(artifact.size_in_bytes)})",
                flush=True,
            )
            archive_path = dest_dir / (
                f".{cache_key}."
                f"{os.getpid()}-{threading.get_ident()}.zip"
            )
            try:
                with archive_path.open("wb") as archive_handle:
                    run_owned(
                        [
                            "gh",
                            "api",
                            f"repos/{github_repo}/actions/artifacts/"
                            f"{artifact.artifact_id}/zip",
                        ],
                        cwd=REPO_ROOT,
                        stdout=archive_handle,
                        check=True,
                    )
                    archive_handle.flush()
                    os.fsync(archive_handle.fileno())
                if archive_path.stat().st_size != artifact.size_in_bytes:
                    raise RuntimeError(
                        f"workflow artifact {artifact.name!r} size mismatch: "
                        f"expected {artifact.size_in_bytes}, got {archive_path.stat().st_size}"
                    )
                actual_archive_sha256 = file_sha256(archive_path)
                if actual_archive_sha256 != artifact.archive_sha256:
                    raise RuntimeError(
                        f"workflow artifact {artifact.name!r} sha256 mismatch: "
                        f"expected {artifact.archive_sha256}, got {actual_archive_sha256}"
                    )
                extract_artifact_zip(archive_path, temp_dir)
            finally:
                archive_path.unlink(missing_ok=True)
            write_complete_marker(temp_dir, artifact)
            replace_directory(temp_dir, artifact_dir)
        except Exception:
            shutil.rmtree(temp_dir, ignore_errors=True)
            raise


def artifact_is_complete(artifact_dir: Path, artifact: WorkflowArtifact) -> bool:
    marker_path = artifact_dir / COMPLETE_MARKER
    if not marker_path.is_file():
        return False
    try:
        marker = marker_path.read_text(encoding="utf-8")
    except (OSError, UnicodeError):
        return False
    expected_digest = next(
        (
            line.removeprefix("tree_sha256=")
            for line in marker.splitlines()
            if line.startswith("tree_sha256=")
        ),
        None,
    )
    if expected_digest is None or not all(
        field in marker.splitlines()
        for field in (
            "version=3",
            f"name={artifact.name}",
            f"size_in_bytes={artifact.size_in_bytes}",
            f"artifact_id={artifact.artifact_id}",
            f"archive_sha256={artifact.archive_sha256}",
        )
    ):
        return False
    try:
        actual_digest = artifact_tree_digest(artifact_dir)
    except (OSError, RuntimeError):
        return False
    return actual_digest == expected_digest


def artifact_tree_digest(artifact_dir: Path) -> str:
    digest = hashlib.sha256()
    digest.update(b"codex-artifact-tree-v3\0")
    for path in sorted(
        artifact_dir.rglob("*"),
        key=lambda item: item.relative_to(artifact_dir).as_posix(),
    ):
        if path == artifact_dir / COMPLETE_MARKER:
            continue
        relative = path.relative_to(artifact_dir).as_posix().encode("utf-8")
        if path.is_symlink():
            raise RuntimeError(f"artifact cache contains a symlink: {path}")
        kind = b"d" if path.is_dir() else b"f" if path.is_file() else None
        if kind is None:
            raise RuntimeError(f"artifact cache contains a special entry: {path}")
        digest.update(kind)
        digest.update(len(relative).to_bytes(8, "big"))
        digest.update(relative)
        if kind == b"f":
            digest.update(bytes.fromhex(file_sha256(path)))
    return digest.hexdigest()


def write_complete_marker(artifact_dir: Path, artifact: WorkflowArtifact) -> None:
    marker_path = artifact_dir / COMPLETE_MARKER
    payload = (
        "version=3\n"
        f"name={artifact.name}\n"
        f"size_in_bytes={artifact.size_in_bytes}\n"
        f"artifact_id={artifact.artifact_id}\n"
        f"archive_sha256={artifact.archive_sha256}\n"
        f"tree_sha256={artifact_tree_digest(artifact_dir)}\n"
    )
    descriptor, temporary_name = tempfile.mkstemp(
        prefix=f".{COMPLETE_MARKER}.", suffix=".tmp", dir=artifact_dir, text=True
    )
    temporary = Path(temporary_name)
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        temporary.replace(marker_path)
    finally:
        temporary.unlink(missing_ok=True)


def extract_artifact_zip(archive_path: Path, dest_dir: Path) -> None:
    seen: set[str] = set()
    root = dest_dir.resolve()
    with zipfile.ZipFile(archive_path) as archive:
        for member in archive.infolist():
            normalized_name = member.filename.replace("\\", "/")
            raw_parts = normalized_name.removesuffix("/").split("/")
            candidate = PurePosixPath(normalized_name)
            identity = candidate.as_posix().casefold()
            if (
                not normalized_name
                or candidate.is_absolute()
                or any(
                    part in {"", ".", ".."}
                    or part.endswith((".", " "))
                    or any(char in '<>:"|?*' or ord(char) < 32 for char in part)
                    or re.fullmatch(
                        r"(?:CON|PRN|AUX|NUL|COM[1-9\u00b9\u00b2\u00b3]|LPT[1-9\u00b9\u00b2\u00b3])(?:\..*)?",
                        part,
                        re.IGNORECASE,
                    )
                    for part in raw_parts
                )
                or identity in seen
            ):
                raise RuntimeError(f"unsafe workflow artifact path: {member.filename}")
            seen.add(identity)
            mode = member.external_attr >> 16
            file_type = stat.S_IFMT(mode)
            if file_type not in {0, stat.S_IFREG, stat.S_IFDIR}:
                raise RuntimeError(
                    f"workflow artifact contains a link or special file: {member.filename}"
                )
            destination = dest_dir.joinpath(*candidate.parts)
            if not destination.resolve().is_relative_to(root):
                raise RuntimeError(f"unsafe workflow artifact path: {member.filename}")
            if member.is_dir():
                destination.mkdir(parents=True, exist_ok=True)
                continue
            destination.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(member) as source, destination.open("wb") as output:
                shutil.copyfileobj(source, output)


def replace_directory(source: Path, destination: Path) -> None:
    backup = destination.with_name(f".{destination.name}.{uuid.uuid4().hex}.old")
    had_destination = destination.exists()
    if had_destination:
        destination.rename(backup)
    activated = False
    try:
        source.rename(destination)
        activated = True
    except BaseException:
        if had_destination and backup.exists() and not destination.exists():
            backup.rename(destination)
        raise
    finally:
        if activated and backup.exists():
            shutil.rmtree(backup, ignore_errors=True)


def format_bytes(size_in_bytes: int) -> str:
    value = float(size_in_bytes)
    for unit in ["B", "KiB", "MiB"]:
        if value < 1024:
            return f"{value:.1f} {unit}"
        value /= 1024
    return f"{value:.1f} GiB"


def format_command(cmd: list[str]) -> str:
    return "+ " + " ".join(cmd)


def run_command(cmd: list[str]) -> None:
    print(format_command(cmd), flush=True)
    run_owned(cmd, cwd=REPO_ROOT, check=True)


def run_command_capture(cmd: list[str]) -> str:
    with tempfile.NamedTemporaryFile(
        prefix="npm-stage-", suffix=".log", delete=False
    ) as output:
        result = run_owned(cmd, cwd=REPO_ROOT, stdout=output, stderr=subprocess.STDOUT)
        size = output.tell()
        output.seek(0)
        if size <= MAX_CAPTURED_LOG_CHARS:
            captured = output.read().decode("utf-8", errors="replace")
        else:
            half = MAX_CAPTURED_LOG_CHARS // 2
            prefix = output.read(half).decode("utf-8", errors="replace")
            output.seek(-half, os.SEEK_END)
            tail = output.read(half).decode("utf-8", errors="replace")
            captured = f"{prefix}\n...[truncated {size - 2 * half} bytes]...\n{tail}"
    log = format_command(cmd) + "\n" + captured + f"\nFull log: {output.name}"
    if result.returncode != 0:
        raise RuntimeError(
            f"Command failed with exit code {result.returncode}:\n{log.rstrip()}"
        )
    return log


def tarball_name_for_package(package: str, version: str) -> str:
    if package in codex_platform_packages():
        platform = package.removeprefix("codex-")
        return f"codex-npm-{platform}-{version}.tgz"
    return f"{package}-npm-{version}.tgz"


def build_stage_command(
    package: str,
    release_version: str,
    output_dir: Path,
    staging_dir: Path,
    vendor_src_by_native_key: dict[tuple[tuple[str, ...], tuple[str, ...]], Path],
    *,
    sdk_smoke_tarballs: tuple[Path, Path] | None = None,
) -> tuple[Path, list[str]]:
    pack_output = output_dir / tarball_name_for_package(package, release_version)
    # Launch via the running interpreter: CreateProcess cannot exec a .py file
    # directly on Windows (WinError 193), so shebang-exec only works on POSIX.
    cmd = [
        sys.executable,
        str(BUILD_SCRIPT),
        "--package",
        package,
        "--release-version",
        release_version,
        "--staging-dir",
        str(staging_dir),
        "--pack-output",
        str(pack_output),
    ]

    vendor_src = vendor_src_by_native_key.get(native_component_key_for_package(package))
    if vendor_src is not None:
        cmd.extend(["--vendor-src", str(vendor_src)])

    if sdk_smoke_tarballs is not None:
        cli_tarball, native_tarball = sdk_smoke_tarballs
        cmd.extend(["--cli-tarball", str(cli_tarball), "--native-tarball", str(native_tarball)])

    return pack_output, cmd


def stage_package(
    package: str,
    release_version: str,
    output_dir: Path,
    runner_temp: Path,
    vendor_src_by_native_key: dict[tuple[tuple[str, ...], tuple[str, ...]], Path],
    keep_staging_dirs: bool,
    *,
    capture_output: bool,
    sdk_smoke_tarballs: tuple[Path, Path] | None = None,
) -> StagePackageResult:
    staging_dir = Path(
        tempfile.mkdtemp(prefix=f"npm-stage-{package}-", dir=runner_temp)
    )
    pack_output, cmd = build_stage_command(
        package,
        release_version,
        output_dir,
        staging_dir,
        vendor_src_by_native_key,
        sdk_smoke_tarballs=sdk_smoke_tarballs,
    )
    log = f"Staging {package} in {staging_dir}\n"

    try:
        if capture_output:
            log += run_command_capture(cmd)
        else:
            print(log, end="", flush=True)
            run_command(cmd)
            log = ""
    finally:
        if not keep_staging_dirs:
            shutil.rmtree(staging_dir, ignore_errors=True)

    return StagePackageResult(package=package, pack_output=pack_output, log=log)


def stage_packages(
    packages: Sequence[str],
    release_version: str,
    output_dir: Path,
    runner_temp: Path,
    vendor_src_by_native_key: dict[tuple[tuple[str, ...], tuple[str, ...]], Path],
    keep_staging_dirs: bool,
    max_stage_workers: int | None,
) -> list[StagePackageResult]:
    native_package = None
    if "codex-sdk" in packages and "codex" in packages:
        platform_key = check_output_owned(
            ["node", "-p", "process.platform + '-' + process.arch"],
            cwd=REPO_ROOT, text=True, timeout=30,
        ).strip()
        native_package = next(
            (
                name
                for name, config in codex_platform_packages().items()
                if config["platform_key"] == platform_key and name in packages
            ),
            None,
        )
        if native_package is None:
            raise RuntimeError(f"No staged native package for SDK smoke host {platform_key}")
    ready = [package for package in packages if not native_package or package != "codex-sdk"]
    worker_count = worker_count_for(len(ready), max_stage_workers)
    if worker_count == 1:
        results_by_package = {
            package: stage_package(
                package,
                release_version,
                output_dir,
                runner_temp,
                vendor_src_by_native_key,
                keep_staging_dirs,
                capture_output=False,
            )
            for package in ready
        }
    else:
        print(
            f"Staging {len(ready)} packages with {worker_count} workers",
            flush=True,
        )
        results_by_package = {}
        with ThreadPoolExecutor(max_workers=worker_count) as executor:
            futures = {
                executor.submit(
                    stage_package,
                    package,
                    release_version,
                    output_dir,
                    runner_temp,
                    vendor_src_by_native_key,
                    keep_staging_dirs,
                    capture_output=True,
                ): package
                for package in ready
            }
            for future in as_completed(futures):
                result = future.result()
                if result.log:
                    print(result.log, end="" if result.log.endswith("\n") else "\n", flush=True)
                results_by_package[result.package] = result

    if native_package is not None:
        # Consume only this run's validated tarballs, before activating any output.
        results_by_package["codex-sdk"] = stage_package(
            "codex-sdk",
            release_version,
            output_dir,
            runner_temp,
            vendor_src_by_native_key,
            keep_staging_dirs,
            capture_output=False,
            sdk_smoke_tarballs=(
                results_by_package["codex"].pack_output,
                results_by_package[native_package].pack_output,
            ),
        )

    return [results_by_package[package] for package in packages]


def replace_package_file(source: Path, destination: Path) -> None:
    try:
        source.replace(destination)
    except OSError as error:
        if error.errno != errno.EXDEV:
            raise
        descriptor, name = tempfile.mkstemp(
            prefix=f".{destination.name}.", suffix=".tmp", dir=destination.parent
        )
        os.close(descriptor)
        temporary = Path(name)
        try:
            shutil.copy2(source, temporary)
            temporary.replace(destination)
        finally:
            temporary.unlink(missing_ok=True)
        # The staging directory's owner removes this source after activation.


ACTIVATION_JOURNAL = ".npm-activation.json"


def activation_digest(path: Path) -> str | None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode) or getattr(info, "st_file_attributes", 0) & (
        stat.FILE_ATTRIBUTE_REPARSE_POINT
    ):
        raise ValueError(f"npm activation requires an ordinary file: {path}")
    return file_sha256(path)


def read_activation(output_dir: Path) -> dict | None:
    journal = output_dir / ACTIVATION_JOURNAL
    try:
        info = journal.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode) or getattr(info, "st_file_attributes", 0) & (
        stat.FILE_ATTRIBUTE_REPARSE_POINT
    ):
        raise ValueError(f"npm activation requires an ordinary journal: {journal}")
    state = json.loads(journal.read_text(encoding="utf-8"))
    if not isinstance(state, dict):
        raise ValueError(f"invalid npm activation journal: {journal}")
    return state


def activation_steps(state: dict, journal: Path) -> tuple[list[dict], int, str]:
    entries, index, phase = state.get("entries"), state.get("next"), state.get("phase")
    if (
        state.get("version") != 2
        or not isinstance(entries, list)
        or not entries
        or type(index) is not int
        or not 0 <= index <= len(entries)
        or phase not in ("ready", "writing", "committed", "complete", "reported")
        or (phase in ("committed", "complete", "reported")) != (index == len(entries))
        or ("request" in state and (
            not isinstance(state["request"], str)
            or not re.fullmatch(r"[0-9a-f]{64}", state["request"])
        ))
    ):
        raise ValueError(f"invalid resumable npm activation journal: {journal}")
    seen = set()
    for entry in entries:
        if not isinstance(entry, dict) or entry.keys() != {"name", "backup", "old", "new"}:
            raise ValueError(f"invalid npm activation entry: {journal}")
        name, backup, old, new = (entry[key] for key in ("name", "backup", "old", "new"))
        if (
            not isinstance(name, str)
            or not re.fullmatch(r"(?:codex|codex-sdk)-npm-[a-zA-Z0-9_.+-]+\.tgz", name)
            or name.casefold() in seen
            or not isinstance(backup, str)
            or not re.fullmatch(re.escape(f".{name}.") + r"[0-9a-f]{32}\.old", backup)
            or not isinstance(new, str)
            or not re.fullmatch(r"[0-9a-f]{64}", new)
            or (old is not None and (
                not isinstance(old, str) or not re.fullmatch(r"[0-9a-f]{64}", old)
            ))
        ):
            raise ValueError(f"invalid npm activation entry: {journal}")
        seen.add(name.casefold())
    return entries, index, phase


def activation_paths(output_dir: Path, entry: dict) -> tuple[Path, Path, Path]:
    backup = output_dir / entry["backup"]
    return output_dir / entry["name"], backup, backup.with_suffix(".new")


def continue_activation(output_dir: Path, state: dict, *, resumed: bool = False) -> list[Path]:
    # The caller holds the output lock. The receipt, not matching output bytes,
    # decides which declared steps committed.
    journal = output_dir / ACTIVATION_JOURNAL
    entries, index, phase = activation_steps(state, journal)
    if resumed:
        committed = ", ".join(entry["name"] for entry in entries[:index])
        print(f"Recovered committed npm activations: {committed or '(none)'}", flush=True)
    if phase == "writing":
        raise RuntimeError(
            f"Uncertain npm activation write: {entries[index]['name']}; "
            f"no writes replayed. Keep the outputs, backups, and receipt for "
            f"manual reconciliation: {journal}"
        )

    steps = [(entry, *activation_paths(output_dir, entry)) for entry in entries]
    # Reconcile the whole batch before mutating anything, including cleanup.
    for position, (entry, destination, backup, payload) in enumerate(steps):
        current = activation_digest(destination)
        saved = activation_digest(backup)
        staged = activation_digest(payload)
        if position < index:
            matches = current == entry["new"] and staged is None and (
                phase == "ready" and saved == entry["old"]
                or phase == "committed" and saved in (entry["old"], None)
                or phase == "complete" and saved is None
            )
        else:
            matches = current == entry["old"] and saved is None and staged == entry["new"]
        if not matches:
            raise RuntimeError(
                f"npm activation files disagree with the receipt at {destination}; "
                "no writes replayed. Keep the journal, tarballs, and hidden "
                f"backup/payload files for manual reconciliation: {journal}"
            )

    if resumed and index < len(steps):
        print(f"Resuming npm activation at {entries[index]['name']}", flush=True)
    for position in range(index, len(steps)):
        entry, destination, backup, payload = steps[position]
        # Neither a matching digest nor the lack of a reply proves that this
        # operation did not happen. Make the uncertainty durable before writing.
        state["phase"] = "writing"
        write_json_atomic(journal, state)
        if entry["old"] is not None:
            destination.replace(backup)
        payload.replace(destination)
        if activation_digest(destination) != entry["new"]:
            raise RuntimeError(f"npm output changed during activation: {destination}")
        state["next"] = position + 1
        state["phase"] = "committed" if state["next"] == len(steps) else "ready"
        write_json_atomic(journal, state)

    if phase != "complete":
        for _, _, backup, _ in steps:
            backup.unlink(missing_ok=True)
        # Keep the latest receipt even after cleanup, so a lost success reply
        # never leaves recovery unable to distinguish completion from no run.
        state["phase"] = "complete"
        write_json_atomic(journal, state)
    return [destination for _, destination, _, _ in steps]


def finish_activation(
    output_dir: Path, state: dict, packages: Sequence[str], *, resumed: bool = False
) -> None:
    destinations = continue_activation(output_dir, state, resumed=resumed)
    for package, destination in zip(packages, destinations, strict=True):
        print(f"Staged {package} at {destination}", flush=True)
    # Until success is reported, a restart can re-emit the report but never
    # replay a tarball write. A later staging invocation is a new transaction.
    state["phase"] = "reported"
    write_json_atomic(output_dir / ACTIVATION_JOURNAL, state)


def resume_activation(
    output_dir: Path,
    state: dict | None,
    packages: Sequence[str],
    names: Sequence[str],
    request: str,
    *,
    prepared: Sequence[Path] | None = None,
) -> bool:
    # The caller holds the output lock. Matching destinations alone are not an
    # operation identity, and a legacy rollback must not silently start a retry.
    if state is None:
        return False
    journal = output_dir / ACTIVATION_JOURNAL
    if state.get("version") == 1:
        raise RuntimeError(
            f"Legacy npm activation at {journal} has no verified request identity "
            "or per-write receipts; no writes replayed. Keep it for manual reconciliation."
        )
    entries, index, phase = activation_steps(state, journal)
    if phase == "reported":
        return False
    uncertain = (
        f" The outcome of the write to {entries[index]['name']} is uncertain."
        if phase == "writing" else ""
    )
    if "request" not in state:
        raise RuntimeError(
            f"Pending npm activation at {journal} has no verified request identity."
            f"{uncertain} No writes replayed. Keep it for manual reconciliation."
        )
    if state["request"] != request or [entry["name"] for entry in entries] != list(names):
        raise RuntimeError(
            f"Pending npm activation at {journal} belongs to a different staging request."
            f"{uncertain} No writes replayed. Rerun the original command with the same "
            "inputs and output directory."
        )
    if prepared is not None and phase != "writing":
        # Another command may have prepared a different generation before the
        # pending receipt appeared. Verify its actual inputs, not just its args.
        for entry, payload in zip(entries, prepared, strict=True):
            if file_sha256(payload) != entry["new"]:
                raise RuntimeError(
                    f"Prepared npm tarball {payload.name} differs from the pending "
                    f"activation at {journal}; no writes replayed."
                )
    finish_activation(output_dir, state, packages, resumed=True)
    return True


def resume_before_staging(
    output_dir: Path, packages: Sequence[str], names: Sequence[str], request: str
) -> bool:
    output_dir = output_dir.resolve()
    try:
        (output_dir / ACTIVATION_JOURNAL).lstat()
    except FileNotFoundError:
        return False
    with exclusive_file_lock(output_dir / ".npm-activation.lock"):
        return resume_activation(output_dir, read_activation(output_dir), packages, names, request)


def commit_staged_packages(
    results: Sequence[StagePackageResult], output_dir: Path, request: str
) -> None:
    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    with exclusive_file_lock(output_dir / ".npm-activation.lock"):
        prior = read_activation(output_dir)
        packages = [result.package for result in results]
        names = [result.pack_output.name for result in results]
        if resume_activation(
            output_dir, prior, packages, names, request,
            prepared=[result.pack_output for result in results],
        ):
            return

        entries = []
        for result in results:
            name = result.pack_output.name
            entries.append(
                {
                    "name": name,
                    "backup": f".{name}.{uuid.uuid4().hex}.old",
                    "old": activation_digest(output_dir / name),
                    "new": file_sha256(result.pack_output),
                }
            )
        journal = output_dir / ACTIVATION_JOURNAL
        state = {
            "version": 2, "phase": "ready", "next": 0, "entries": entries,
            "request": request,
        }
        activation_steps(state, journal)
        for result, entry in zip(results, entries):
            # Keep a receipt-owned payload beside the destination so a fresh
            # process never needs the old runner's staging directory.
            _, _, payload = activation_paths(output_dir, entry)
            replace_package_file(result.pack_output, payload)
        write_json_atomic(journal, state)
        finish_activation(output_dir, state, packages)


def main() -> int:
    with operation(float(os.environ.get("CODEX_NPM_STAGE_TIMEOUT_SECONDS", "3600"))):
        return _main()


def _main() -> int:
    args = parse_args()
    vendor_src_arg = getattr(args, "vendor_src", None)

    output_dir = args.output_dir or (REPO_ROOT / "dist" / "npm")
    if vendor_src_arg is not None and (args.workflow_url or args.workflow_name):
        raise ValueError(
            "--vendor-src cannot be combined with workflow artifact options"
        )
    workflow_repo = (
        github_repo_from_workflow_url(args.workflow_url) if args.workflow_url else None
    )
    if args.workflow_url and workflow_repo is None:
        raise ValueError(
            "could not derive a GitHub repository from --workflow-url; expected "
            "https://github.com/<owner>/<repo>/actions/runs/<run-id>"
        )
    if (
        workflow_repo is not None
        and args.github_repo is not None
        and workflow_repo.casefold() != args.github_repo.casefold()
    ):
        raise ValueError(
            f"--workflow-url belongs to {workflow_repo}, but --github-repo selects "
            f"{args.github_repo}"
        )
    github_repo = args.github_repo or workflow_repo

    packages = expand_packages(list(args.packages))
    names = [tarball_name_for_package(package, args.release_version) for package in packages]
    request = hashlib.sha256(json.dumps({
        "packages": packages,
        "release_version": args.release_version,
        "vendor_src": (
            os.path.normcase(str(vendor_src_arg.resolve())) if vendor_src_arg is not None else None
        ),
        "workflow_url": args.workflow_url,
        "workflow_name": args.workflow_name,
        "github_repo": github_repo,
    }, sort_keys=True).encode("utf-8")).hexdigest()
    if resume_before_staging(output_dir, packages, names, request):
        return 0

    runner_temp = Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir())).resolve()
    if runner_temp.is_relative_to(REPO_ROOT.resolve()):
        raise ValueError("RUNNER_TEMP must be outside the repository")
    native_component_sets = collect_native_component_sets(packages)
    print("Expanded packages: " + ", ".join(packages), flush=True)
    if native_component_sets:
        component_sets = [
            "(" + ", ".join(components) + ") -> " + ", ".join(targets)
            for components, targets in native_component_sets
        ]
        print(
            "Native component sets: " + ", ".join(component_sets),
            flush=True,
        )
    vendor_src_by_native_key: dict[tuple[tuple[str, ...], tuple[str, ...]], Path] = {}
    vendor_temp_roots: list[Path] = []
    artifacts_temp_root: Path | None = None
    staged_output_root: Path | None = None
    cleanup_artifacts_root = False
    resolved_head_sha: str | None = None

    try:
        if native_component_sets:
            if vendor_src_arg is not None:
                vendor_src = vendor_src_arg.resolve(strict=True)
                if not vendor_src.is_dir():
                    raise RuntimeError(f"--vendor-src is not a directory: {vendor_src}")
                for components, targets in native_component_sets:
                    missing_targets = [
                        target
                        for target in targets
                        if not (vendor_src / target).is_dir()
                    ]
                    if missing_targets:
                        raise RuntimeError(
                            "--vendor-src is missing canonical targets: "
                            + ", ".join(missing_targets)
                        )
                    vendor_src_by_native_key[(components, targets)] = vendor_src
            else:
                workflow_url, resolved_head_sha, github_repo = resolve_workflow_url(
                    args.release_version,
                    args.workflow_url,
                    github_repo,
                    args.workflow_name,
                )
                if not resolved_head_sha:
                    raise RuntimeError(
                        "native artifact workflow did not report a head SHA"
                    )
                workflow_id = workflow_id_from_url(workflow_url)
                if args.cache_dir is not None:
                    artifacts_temp_root = (
                        args.cache_dir
                        / github_repo_cache_key(github_repo)
                        / workflow_id
                    ).resolve()
                ensure_source_matches_workflow(
                    resolved_head_sha,
                    owned_paths=[artifacts_temp_root]
                    if artifacts_temp_root is not None
                    else (),
                )
                print(f"Using native artifacts from {workflow_url}", flush=True)
                if args.cache_dir is None:
                    artifacts_temp_root = Path(
                        tempfile.mkdtemp(
                            prefix="npm-native-artifacts-", dir=runner_temp
                        )
                    )
                    cleanup_artifacts_root = True
                    print(
                        f"Caching downloaded artifacts in {artifacts_temp_root}",
                        flush=True,
                    )
                else:
                    assert artifacts_temp_root is not None
                    artifacts_temp_root.mkdir(parents=True, exist_ok=True)
                    print(
                        f"Using persistent native artifact cache {artifacts_temp_root}",
                        flush=True,
                    )
                extracted_cache_dir = artifacts_temp_root / "_extracted-codex-packages"
                # Submit independent targets together to the existing bounded
                # download/extraction pools, rather than serial singleton pools.
                grouped_targets: dict[tuple[str, ...], set[str]] = {}
                for components, targets in native_component_sets:
                    grouped_targets.setdefault(components, set()).update(targets)
                for components, selected_targets in grouped_targets.items():
                    targets = tuple(t for t in BINARY_TARGETS if t in selected_targets)
                    vendor_temp_root = Path(
                        tempfile.mkdtemp(prefix="npm-native-", dir=runner_temp)
                    )
                    vendor_temp_roots.append(vendor_temp_root)
                    print(
                        "Installing native components "
                        + ", ".join(components)
                        + " for targets "
                        + ", ".join(targets)
                        + f" into {vendor_temp_root}",
                        flush=True,
                    )
                    install_native_components(
                        workflow_url,
                        github_repo,
                        set(components),
                        targets,
                        vendor_temp_root,
                        artifacts_temp_root,
                        extracted_cache_dir=extracted_cache_dir,
                        max_download_workers=args.max_download_workers,
                        vendor_copy_mode=args.vendor_copy_mode,
                    )
                    for key in native_component_sets:
                        if key[0] == components:
                            vendor_src_by_native_key[key] = vendor_temp_root / "vendor"

        staged_output_root = Path(
            tempfile.mkdtemp(prefix="npm-output-", dir=runner_temp)
        )
        staged_results = stage_packages(
            packages,
            args.release_version,
            staged_output_root,
            runner_temp,
            vendor_src_by_native_key,
            args.keep_staging_dirs,
            args.max_stage_workers,
        )

        if resolved_head_sha:
            owned_paths = []
            if artifacts_temp_root is not None:
                owned_paths.append(artifacts_temp_root)
            ensure_source_matches_workflow(
                resolved_head_sha,
                owned_paths=owned_paths,
            )

        commit_staged_packages(staged_results, output_dir, request)
    finally:
        if not args.keep_staging_dirs:
            for vendor_temp_root in vendor_temp_roots:
                shutil.rmtree(vendor_temp_root, ignore_errors=True)
        if cleanup_artifacts_root and artifacts_temp_root is not None:
            shutil.rmtree(artifacts_temp_root, ignore_errors=True)
        if staged_output_root is not None:
            shutil.rmtree(staged_output_root, ignore_errors=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
