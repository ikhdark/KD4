#!/usr/bin/env python3
"""Stage one or more Codex npm packages for release."""

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import argparse
import ctypes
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
import time
import uuid
from pathlib import Path, PurePosixPath
from typing import Sequence
from urllib.parse import urlparse
import zipfile


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.build.rust_tool_env import batch_creation_flags, lower_batch_process_priority  # noqa: E402
from scripts.common.generated_output_lock import exclusive_file_lock  # noqa: E402
from scripts.common.process_owner import (  # noqa: E402
    run_owned,
    check_output_owned,
    OwnedThreadPoolExecutor as ThreadPoolExecutor,
    operation,
)
from scripts.codex_package.targets import BINARY_TARGETS  # noqa: E402
from scripts.common.file_digest import sha256_file as file_sha256  # noqa: E402

from scripts.codex_package.stage_npm_archives import (  # noqa: E402
    DEFAULT_GHA_DOWNLOAD_WORKERS,
    archive_tree_digest,
    download_worker_count_for,
    gha_enabled as _gha_enabled,
    install_codex_package_archives,
    worker_count_for,
)

BUILD_SCRIPT = REPO_ROOT / "codex-cli" / "scripts" / "build_npm_package.py"
DEFAULT_GITHUB_REPO = "ikhdark/KD4"
COMPLETE_MARKER = ".complete"
VENDOR_COPY_MODES = ("auto", "copy", "hardlink")
MAX_FAILURE_LOG_BYTES = 8_192
NPM_TARBALL_NAME = re.compile(r"(?:codex|codex-sdk)-npm-[a-zA-Z0-9_.+-]+\.tgz")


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
    vendor_manifests: dict[str, str]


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
            f"directory. A pending {ACTIVATION_JOURNAL} resumes the recorded generation,\n"
            "not a fresh source or workflow selection, without downloading, building, or\n"
            "packing again. Before the journal exists, staging starts over. After reported\n"
            "success, the next run is new. If recovery refuses, keep the journal, tarballs,\n"
            "and hidden files. Package command logs are retained on failure or with\n"
            "--keep-staging-dirs; child command output is captured rather than streamed."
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
) -> list[WorkflowArtifact]:
    if not components:
        return []

    vendor_dir = vendor_root / "vendor"
    vendor_dir.mkdir(parents=True, exist_ok=True)

    workflow_id = workflow_id_from_url(workflow_url)
    print(f"Preparing native artifacts from workflow {workflow_id}...", flush=True)
    with _gha_group(f"Prepare native artifacts from workflow {workflow_id}"):
        artifacts_dir.mkdir(parents=True, exist_ok=True)
        artifacts = install_from_workflow_artifacts(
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
    return artifacts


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
) -> list[WorkflowArtifact]:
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
    return artifacts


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
        f"Selected {len(artifacts)} artifacts ({format_bytes(total_bytes)} total archive size)",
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
    return archive_tree_digest(
        artifact_dir,
        marker=COMPLETE_MARKER,
        domain=b"codex-artifact-tree-v3\0",
        label="artifact cache",
        include_mode=False,
    )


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


def run_command_capture(cmd: list[str], log_path: Path) -> None:
    command = format_command(cmd)
    with log_path.open("x+b") as output:
        output.write((command + "\n").encode("utf-8"))
        output.flush()
        header_end = output.tell()
        result = run_owned(
            cmd, cwd=REPO_ROOT, stdout=output, stderr=subprocess.STDOUT,
            creationflags=batch_creation_flags(),
        )
        if result.returncode == 0:
            return
        size = output.seek(0, os.SEEK_END)
        output.seek(max(header_end, size - MAX_FAILURE_LOG_BYTES))
        tail = output.read(MAX_FAILURE_LOG_BYTES).decode("utf-8", errors="replace").rstrip()
    detail = f"\n{tail}" if tail else ""
    raise RuntimeError(
        f"Command failed with exit code {result.returncode}: {command}\n"
        f"Full log: {log_path}{detail}"
    )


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
    log_root: Path,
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
    started = time.perf_counter()
    try:
        run_command_capture(cmd, log_root / f"{package}.log")
        components, targets = native_component_key_for_package(package)
        vendor_manifests = (
            vendor_manifest_digests(staging_dir / "vendor", targets)
            if codex_package_component() in components else {}
        )
    finally:
        if not keep_staging_dirs:
            shutil.rmtree(staging_dir, ignore_errors=True)

    elapsed = time.perf_counter() - started
    summary = f"Packed {package}: {pack_output.name} ({elapsed:.1f}s)"
    return StagePackageResult(
        package=package, pack_output=pack_output, log=summary,
        vendor_manifests=vendor_manifests,
    )


def select_sdk_smoke_native_package(packages: Sequence[str]) -> str | None:
    if "codex-sdk" not in packages or "codex" not in packages:
        return None
    try:
        platform_key = check_output_owned(
            ["node", "-p", "process.platform + '-' + process.arch"],
            cwd=REPO_ROOT, text=True, timeout=30,
        ).strip()
    except FileNotFoundError as error:
        raise RuntimeError(
            "Staging codex and codex-sdk together requires Node.js on PATH for the SDK smoke install."
        ) from error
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
    return native_package


def stage_packages(
    packages: Sequence[str],
    release_version: str,
    output_dir: Path,
    runner_temp: Path,
    vendor_src_by_native_key: dict[tuple[tuple[str, ...], tuple[str, ...]], Path],
    keep_staging_dirs: bool,
    max_stage_workers: int | None,
    log_root: Path,
    *,
    sdk_native_package: str | None = None,
) -> list[StagePackageResult]:
    native_package = (
        sdk_native_package
        if sdk_native_package is not None
        else select_sdk_smoke_native_package(packages)
    )
    ready = [package for package in packages if not native_package or package != "codex-sdk"]
    worker_count = worker_count_for(len(ready), max_stage_workers)
    if worker_count == 1:
        results_by_package = {}
        for package in ready:
            result = stage_package(
                package,
                release_version,
                output_dir,
                runner_temp,
                vendor_src_by_native_key,
                keep_staging_dirs,
                log_root=log_root,
            )
            print(result.log, flush=True)
            results_by_package[package] = result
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
                    log_root=log_root,
                ): package
                for package in ready
            }
            for future in as_completed(futures):
                result = future.result()
                print(result.log, flush=True)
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
            log_root=log_root,
            sdk_smoke_tarballs=(
                results_by_package["codex"].pack_output,
                results_by_package[native_package].pack_output,
            ),
        )
        print(results_by_package["codex-sdk"].log, flush=True)

    return [results_by_package[package] for package in packages]


ACTIVATION_JOURNAL = ".npm-activation.json"


@cache
def activation_move_api():
    move = ctypes.WinDLL("kernel32", use_last_error=True).MoveFileExW
    move.argtypes = (ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint32)
    move.restype = ctypes.c_int
    return move


def move_activation_path(source: Path, destination: Path, *, replace: bool = False) -> None:
    # This protocol only moves within the output volume. Do not request a
    # cross-volume copy, and only permit replacing the journal itself.
    flags = 0x8 | (0x1 if replace else 0)  # WRITE_THROUGH | REPLACE_EXISTING
    if not activation_move_api()(str(source), str(destination), flags):
        raise ctypes.WinError(ctypes.get_last_error())


def write_activation(journal: Path, state: dict) -> None:
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="wb", dir=journal.parent, prefix=f".{journal.name}.", suffix=".tmp",
            delete=False,
        ) as output:
            temporary = Path(output.name)
            output.write((json.dumps(state, indent=2, sort_keys=True) + "\n").encode("utf-8"))
            output.flush()
            os.fsync(output.fileno())
        # Preserve the existing short publication-only retry for Windows readers.
        delays = (0.01, 0.02, 0.04, 0.08, 0.1)
        for attempt in range(len(delays) + 1):
            try:
                move_activation_path(temporary, journal, replace=True)
                temporary = None
                return
            except OSError as error:
                if getattr(error, "winerror", None) not in (5, 32, 33) or attempt == len(delays):
                    raise
                time.sleep(delays[attempt])
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def activation_roots(output_dir: Path, generation: str) -> tuple[Path, Path]:
    return output_dir / f".npm-build-{generation}", output_dir / f".npm-prepared-{generation}"


def ordinary_activation_directory(path: Path) -> bool:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    if not stat.S_ISDIR(info.st_mode) or getattr(info, "st_file_attributes", 0) & (
        stat.FILE_ATTRIBUTE_REPARSE_POINT
    ):
        raise ValueError(f"npm activation requires an ordinary directory: {path}")
    return True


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


def flush_activation_payload(path: Path) -> None:
    # Windows needs a write-capable handle to flush generated output bytes.
    with path.open("r+b") as payload:
        os.fsync(payload.fileno())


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
    version = state.get("version")
    phases = ("ready", "writing", "committed", "complete", "reported")
    if version == 3:
        phases += ("preparing",)
        generation, provenance = state.get("generation"), state.get("provenance")
        if (
            not isinstance(generation, str)
            or not re.fullmatch(r"[0-9a-f]{32}", generation)
            or not isinstance(provenance, dict)
            or phase == "preparing" and index != 0
            or "request" not in state
        ):
            raise ValueError(f"invalid npm activation generation: {journal}")
    if (
        version not in (2, 3)
        or not isinstance(entries, list)
        or not entries
        or type(index) is not int
        or not 0 <= index <= len(entries)
        or phase not in phases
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
            or not NPM_TARBALL_NAME.fullmatch(name)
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


def activation_paths(
    output_dir: Path, entry: dict, payload_root: Path | None = None,
) -> tuple[Path, Path, Path]:
    backup = output_dir / entry["backup"]
    payload = backup.with_suffix(".new") if payload_root is None else payload_root / entry["name"]
    return output_dir / entry["name"], backup, payload


def activation_disagreement(journal: Path, path: Path) -> RuntimeError:
    return RuntimeError(
        f"npm activation files disagree with the receipt at {path}; "
        "no writes replayed. Keep the journal, tarballs, and hidden "
        f"backup/payload files for manual reconciliation: {journal}"
    )


def continue_activation(output_dir: Path, state: dict, *, resumed: bool = False) -> list[Path]:
    # The caller holds the output lock. Only the current writing step may have
    # crossed a rename without advancing the receipt.
    journal = output_dir / ACTIVATION_JOURNAL
    entries, index, phase = activation_steps(state, journal)
    if resumed:
        provenance = (
            json.dumps(state["provenance"], sort_keys=True)
            if state["version"] == 3 else "unavailable in the legacy receipt"
        )
        generation = state.get("generation", "legacy")
        print(
            f"Resuming recorded npm generation {generation} (not reselecting inputs): {provenance}",
            flush=True,
        )
        committed = ", ".join(entry["name"] for entry in entries[:index])
        print(f"Recovered committed npm activations: {committed or '(none)'}", flush=True)

    payload_root = prepared_root = None
    if state["version"] == 3:
        building_root, prepared_root = activation_roots(output_dir, state["generation"])
        building = ordinary_activation_directory(building_root)
        prepared = ordinary_activation_directory(prepared_root)
        if phase == "preparing":
            if building == prepared:
                raise activation_disagreement(journal, prepared_root)
            payload_root = building_root if building else prepared_root
        else:
            if building:
                raise activation_disagreement(journal, building_root)
            payload_root = prepared_root
        expected_names = {entry["name"] for entry in entries}
        if (building or prepared) and any(
            child.name not in expected_names for child in payload_root.iterdir()
        ):
            raise activation_disagreement(journal, payload_root)

    steps = [(entry, *activation_paths(output_dir, entry, payload_root)) for entry in entries]
    # Reconcile the whole batch before mutating anything, including cleanup.
    write_progress = 0
    legacy_payloads = []
    for position, (entry, destination, backup, payload) in enumerate(steps):
        observed = (
            activation_digest(destination), activation_digest(backup), activation_digest(payload)
        )
        old, new = entry["old"], entry["new"]
        before_write = (old, None, new)
        after_backup = (None, old, new)
        after_write = (new, old, None)
        if position < index:
            allowed = [after_write]
            if phase in ("committed", "complete"):
                allowed.append((new, None, None))
                if phase == "complete" and state["version"] == 2:
                    allowed.remove(after_write)
        elif position == index and phase == "writing":
            # For a new destination there is no backup move. The stage name's
            # presence distinguishes even old == new from a completed swap.
            allowed = [before_write, after_write]
            if old is not None:
                allowed.insert(1, after_backup)
            if observed in allowed:
                write_progress = allowed.index(observed) if old is not None else (
                    2 if observed == after_write else 0
                )
        else:
            allowed = [before_write]
        if observed not in allowed:
            raise activation_disagreement(journal, destination)
        if state["version"] == 2:
            legacy_payloads.append(destination if position < index or observed == after_write else payload)

    # Version 2 did not flush generated bytes before receipt publication.
    # Validate every entry first; then make any adopted payload durable before
    # doing more renames or removing backups.
    for path in legacy_payloads:
        flush_activation_payload(path)

    if phase == "preparing":
        if payload_root != prepared_root:
            move_activation_path(payload_root, prepared_root)
            steps = [
                (entry, *activation_paths(output_dir, entry, prepared_root)) for entry in entries
            ]
        state["phase"] = phase = "ready"
        write_activation(journal, state)

    if resumed and index < len(steps):
        print(f"Resuming npm activation at {entries[index]['name']}", flush=True)
    for position in range(index, len(steps)):
        entry, destination, backup, payload = steps[position]
        progress = 0
        if position == index and phase == "writing":
            progress = write_progress
        else:
            state["phase"] = "writing"
            write_activation(journal, state)
        if progress == 0 and entry["old"] is not None:
            move_activation_path(destination, backup)
        if progress < 2:
            move_activation_path(payload, destination)
            if activation_digest(destination) != entry["new"]:
                raise RuntimeError(f"npm output changed during activation: {destination}")
        state["next"] = position + 1
        state["phase"] = "committed" if state["next"] == len(steps) else "ready"
        write_activation(journal, state)

    for _, _, backup, _ in steps:
        backup.unlink(missing_ok=True)
    if prepared_root is not None:
        try:
            prepared_root.rmdir()
        except FileNotFoundError:
            pass
    if phase != "complete":
        # A lost success reply can be re-emitted without replaying tarball writes.
        state["phase"] = "complete"
        write_activation(journal, state)
    return [destination for _, destination, _, _ in steps]


def clean_reported_activation(output_dir: Path, state: dict, entries: Sequence[dict]) -> None:
    # A power loss may leave cleanup metadata behind. Do not lose custody by
    # superseding the receipt until any remnants agree with this generation.
    journal = output_dir / ACTIVATION_JOURNAL
    prepared = None
    if state["version"] == 3:
        building, prepared = activation_roots(output_dir, state["generation"])
        if ordinary_activation_directory(building):
            raise activation_disagreement(journal, building)
        if not ordinary_activation_directory(prepared):
            prepared = None
        elif any(prepared.iterdir()):
            raise activation_disagreement(journal, prepared)
    backups = []
    for entry in entries:
        _, backup, payload = activation_paths(output_dir, entry)
        if state["version"] == 2 and activation_digest(payload) is not None:
            raise activation_disagreement(journal, payload)
        actual = activation_digest(backup)
        if actual is not None:
            if actual != entry["old"]:
                raise activation_disagreement(journal, backup)
            backups.append(backup)
    for backup in backups:
        backup.unlink()
    if prepared is not None:
        prepared.rmdir()


def finish_activation(
    output_dir: Path, state: dict, packages: Sequence[str], *, resumed: bool = False
) -> None:
    destinations = continue_activation(output_dir, state, resumed=resumed)
    for package, destination in zip(packages, destinations, strict=True):
        print(f"Staged {package} at {destination}", flush=True)
    # Until success is reported, a restart can re-emit the report but never
    # replay a tarball write. A later staging invocation is a new transaction.
    state["phase"] = "reported"
    write_activation(output_dir / ACTIVATION_JOURNAL, state)


def resume_activation(
    output_dir: Path,
    state: dict | None,
    packages: Sequence[str],
    names: Sequence[str],
    request: str,
    *,
    prepared: Sequence[Path] | None = None,
    provenance: dict | None = None,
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
        clean_reported_activation(output_dir, state, entries)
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
    if prepared is not None:
        # Another command may have prepared a different generation before the
        # pending receipt appeared. Verify its actual inputs, not just its args.
        if state["version"] == 3 and provenance != state["provenance"]:
            raise RuntimeError(
                f"Prepared npm inputs differ from the pending generation at {journal}; "
                "no writes replayed. Rerun the original command to resume it."
            )
        for entry, payload in zip(entries, prepared, strict=True):
            if activation_digest(payload) != entry["new"]:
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
    results: Sequence[StagePackageResult],
    output_dir: Path,
    request: str,
    generation: str,
    building_root: Path,
    provenance: dict,
) -> None:
    journal = output_dir / ACTIVATION_JOURNAL
    handed_off = False
    try:
        with exclusive_file_lock(output_dir / ".npm-activation.lock"):
            prior = read_activation(output_dir)
            packages = [result.package for result in results]
            names = [result.pack_output.name for result in results]
            if resume_activation(
                output_dir, prior, packages, names, request,
                prepared=[result.pack_output for result in results], provenance=provenance,
            ):
                return

            expected_root, _ = activation_roots(output_dir, generation)
            if building_root != expected_root or not ordinary_activation_directory(building_root):
                raise ValueError(f"Missing or invalid npm generation directory: {building_root}")
            if {child.name for child in building_root.iterdir()} != set(names):
                raise ValueError(f"Unexpected entries in npm generation directory: {building_root}")
            entries = []
            for result in results:
                name = result.pack_output.name
                if result.pack_output.parent != building_root:
                    raise ValueError(f"npm payload is outside its generation: {result.pack_output}")
                digest = activation_digest(result.pack_output)
                if digest is None:
                    raise FileNotFoundError(f"Missing prepared npm payload: {result.pack_output}")
                # Builders close their outputs before returning, but closure
                # alone does not flush packed bytes through a power loss.
                flush_activation_payload(result.pack_output)
                entries.append(
                    {
                        "name": name,
                        "backup": f".{name}.{uuid.uuid4().hex}.old",
                        "old": activation_digest(output_dir / name),
                        "new": digest,
                    }
                )
            state = {
                "version": 3, "phase": "preparing", "next": 0, "entries": entries,
                "request": request, "generation": generation, "provenance": provenance,
            }
            activation_steps(state, journal)
            # From the first publication attempt onward, leave this generation
            # in place on failure; the receipt may already have reached disk.
            handed_off = True
            write_activation(journal, state)
            finish_activation(output_dir, state, packages)
    finally:
        if not handed_off:
            shutil.rmtree(building_root, ignore_errors=True)


def local_checkout_head() -> str | None:
    try:
        return check_output_owned(
            ["git", "rev-parse", "HEAD"], cwd=REPO_ROOT, text=True,
            stderr=subprocess.DEVNULL,
        ).strip() or None
    except (OSError, subprocess.CalledProcessError):
        # A local vendor build may use a source distribution rather than Git.
        return None


def vendor_manifest_digests(vendor_src: Path, targets: Sequence[str]) -> dict[str, str]:
    # The native builder validates each canonical manifest's inventory before
    # copying and revalidates the copy. Use its identity rather than reading
    # all of the native binaries again merely to describe the selection.
    return {
        target: file_sha256(vendor_src / target / "codex-package.json")
        for target in sorted(set(targets))
    }


def main() -> int:
    with operation(float(os.environ.get("CODEX_NPM_STAGE_TIMEOUT_SECONDS", "3600"))):
        return _main()


def _main() -> int:
    args = parse_args()
    vendor_src_arg = getattr(args, "vendor_src", None)

    output_dir = (args.output_dir or (REPO_ROOT / "dist" / "npm")).resolve()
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
    if any(package not in package_native_components() for package in packages):
        raise ValueError(f"Unsupported npm package selection: {packages}")
    names = [tarball_name_for_package(package, args.release_version) for package in packages]
    if any(not NPM_TARBALL_NAME.fullmatch(name) for name in names):
        raise ValueError(f"Invalid npm tarball name for release version {args.release_version!r}")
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
    sdk_native_package = select_sdk_smoke_native_package(packages)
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
    log_root: Path | None = None
    completed = False
    cleanup_artifacts_root = False
    resolved_head_sha: str | None = None
    vendor_src: Path | None = None
    vendor_digests: dict[str, str] = {}
    provenance: dict = {"checkout_head": None, "checkout_verified_clean": False, "native": None}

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
                vendor_digests = vendor_manifest_digests(
                    vendor_src, [target for _, targets in native_component_sets for target in targets],
                )
                provenance["native"] = {
                    "vendor": str(vendor_src), "manifest_sha256": vendor_digests,
                }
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
                artifact_selection: dict[str, dict] = {}
                provenance = {
                    "checkout_head": resolved_head_sha, "checkout_verified_clean": True,
                    "native": {
                        "github_repo": github_repo, "run_id": workflow_id,
                        "url": workflow_url, "artifacts": artifact_selection,
                    },
                }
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
                        f"Using temporary native artifact cache {artifacts_temp_root}",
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
                    artifacts = install_native_components(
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
                    for target, artifact in zip(targets, artifacts, strict=True):
                        artifact_selection[target] = {
                            "id": artifact.artifact_id, "name": artifact.name,
                            "size": artifact.size_in_bytes, "sha256": artifact.archive_sha256,
                        }
                    for key in native_component_sets:
                        if key[0] == components:
                            vendor_src_by_native_key[key] = vendor_temp_root / "vendor"

        if resolved_head_sha is None:
            provenance["checkout_head"] = local_checkout_head()
        output_dir.mkdir(parents=True, exist_ok=True)
        generation = uuid.uuid4().hex
        building_root, _ = activation_roots(output_dir, generation)
        building_root.mkdir()
        staged_output_root = building_root
        log_root = Path(tempfile.mkdtemp(prefix="npm-stage-logs-", dir=runner_temp))
        retention = "kept" if args.keep_staging_dirs else "kept on failure"
        print(f"Package command logs ({retention}): {log_root}", flush=True)
        staged_results = stage_packages(
            packages,
            args.release_version,
            staged_output_root,
            runner_temp,
            vendor_src_by_native_key,
            args.keep_staging_dirs,
            args.max_stage_workers,
            log_root,
            sdk_native_package=sdk_native_package,
        )

        if resolved_head_sha:
            owned_paths = [building_root]
            if artifacts_temp_root is not None:
                owned_paths.append(artifacts_temp_root)
            ensure_source_matches_workflow(
                resolved_head_sha,
                owned_paths=owned_paths,
            )

        else:
            if provenance["checkout_head"] is not None and (
                local_checkout_head() != provenance["checkout_head"]
            ):
                raise RuntimeError("Checkout HEAD changed during npm staging")
            if vendor_src is not None:
                staged_manifests = {
                    target: digest for result in staged_results
                    for target, digest in result.vendor_manifests.items()
                }
                if staged_manifests != vendor_digests or (
                    vendor_manifest_digests(vendor_src, tuple(vendor_digests)) != vendor_digests
                ):
                    raise RuntimeError("Local vendor manifests changed during npm staging")

        # Commit owns the work directory from this point, preserving it if
        # receipt publication might have succeeded.
        staged_output_root = None
        commit_staged_packages(
            staged_results, output_dir, request, generation, building_root, provenance,
        )
        completed = True
    finally:
        if completed and log_root is not None and not args.keep_staging_dirs:
            try:
                shutil.rmtree(log_root)
            except OSError as error:
                print(
                    f"warning: could not remove successful npm logs at {log_root}: {error}",
                    file=sys.stderr,
                )
        if not args.keep_staging_dirs:
            for vendor_temp_root in vendor_temp_roots:
                shutil.rmtree(vendor_temp_root, ignore_errors=True)
        if cleanup_artifacts_root and artifacts_temp_root is not None:
            shutil.rmtree(artifacts_temp_root, ignore_errors=True)
        if staged_output_root is not None:
            shutil.rmtree(staged_output_root, ignore_errors=True)

    return 0


if __name__ == "__main__":
    lower_batch_process_priority()
    raise SystemExit(main())
