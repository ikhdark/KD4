from __future__ import annotations

import hashlib
import http.client
import importlib
import importlib.metadata
import importlib.util
import json
import locale
import os
import re
import shutil
import subprocess
import sys
import sysconfig
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from types import ModuleType

PACKAGE_NAME = "openai-codex-cli-bin"
SDK_PACKAGE_NAME = "openai-codex"
REPO_SLUG = "ikhdark/KD4"
_RUNTIME_ASSETS = {
    "win_amd64": "codex-package-x86_64-pc-windows-msvc.tar.gz",
    "win_arm64": "codex-package-aarch64-pc-windows-msvc.tar.gz",
}


_PROBE_TIMEOUT = 20
_HTTP_IDLE_TIMEOUT = 30
_METADATA_TIMEOUT = 45
_DOWNLOAD_TIMEOUT = 300
_INSTALL_TIMEOUT = 300
_SETUP_TIMEOUT = 1200
# Python 3.10 has no -P. Keep normal site directories, including user site
# when enabled, but remove the implicit cwd from -c's import search.
_SAFE_COMMAND_PATH = "import sys\nif sys.path[:1] == ['']: sys.path.pop(0)\n"
_HTTP_UNAUTHORIZED = 2


class RuntimeSetupError(RuntimeError):
    pass


def pinned_runtime_version() -> str:
    """Return the exact runtime version pinned by the SDK package dependency."""
    source_pin = _source_tree_runtime_dependency_version()
    if source_pin is not None:
        return _normalized_package_version(source_pin)

    try:
        installed_pin = _installed_sdk_runtime_dependency_version()
    except importlib.metadata.PackageNotFoundError as exc:
        raise RuntimeSetupError(
            f"Unable to resolve {SDK_PACKAGE_NAME} metadata for runtime pinning."
        ) from exc
    if installed_pin is None:
        raise RuntimeSetupError(
            f"Unable to resolve {PACKAGE_NAME} dependency pin from {SDK_PACKAGE_NAME}."
        )
    return _normalized_package_version(installed_pin)


def ensure_runtime_package_installed(
    python_executable: str | Path,
    sdk_python_dir: Path,
    install_target: Path | None = None,
) -> str:
    deadline = time.monotonic() + _SETUP_TIMEOUT
    if install_target is not None:
        _require_unoccupied_target(install_target)

    requested_version = pinned_runtime_version()
    normalized_requested = _normalized_package_version(requested_version)
    same_interpreter = _is_current_interpreter(python_executable)
    platform_tag = platform_wheel_tag(python_executable, deadline=deadline)
    integrity = _runtime_integrity(sdk_python_dir)
    try:
        expected = integrity.read_pin(
            _runtime_pin_path(sdk_python_dir, integrity.PIN_FILENAME),
            platform_tag, version=normalized_requested,
        )
    except (ValueError, OSError) as exc:
        raise RuntimeSetupError(str(exc)) from exc
    installed = (
        _installed_runtime(python_executable, deadline, same_interpreter)
        if install_target is None else None
    )
    matches_version = (
        installed is not None and _normalized_package_version(installed[0]) == normalized_requested
    )
    if installed is not None and matches_version and expected is not None:
        _verify_installed_runtime(integrity, installed[1], expected, same_interpreter)
        return requested_version

    with tempfile.TemporaryDirectory(prefix="codex-python-runtime-") as temp_root_str:
        temp_root = Path(temp_root_str)
        package = None
        if expected is not None:
            package = _locked_runtime_wheel(
                sdk_python_dir, normalized_requested, platform_tag, temp_root
            )
        if package is None:
            archive_path = _download_release_archive(
                requested_version, temp_root, _RUNTIME_ASSETS[platform_tag], deadline, sdk_python_dir
            )
            package = _stage_runtime_package(
                sdk_python_dir,
                requested_version,
                archive_path,
                temp_root / "runtime-stage",
                platform_tag=platform_tag,
            )
            staged_payload = package / "src" / "codex_cli_bin"
        else:
            # Verify the locked wheel's native inventory before replacing an installation.
            with zipfile.ZipFile(package) as wheel:
                wheel.extractall(temp_root / "payload")
            staged_payload = temp_root / "payload" / "codex_cli_bin"
        if expected is None:
            # An older SDK cannot prove a same-version installation by metadata.
            # Derive a temporary pin from the verified official release instead.
            expected = integrity.runtime_inventory(staged_payload)
        else:
            _verify_installed_runtime(integrity, staged_payload / "__init__.py", expected, False)
        if installed is not None and matches_version:
            _verify_installed_runtime(integrity, installed[1], expected, same_interpreter)
            return requested_version
        _install_runtime_package(
            python_executable,
            package,
            install_target,
            deadline,
            same_interpreter,
            sdk_python_dir,
        )

    if install_target is not None:
        distributions = tuple(
            importlib.metadata.distributions(name=PACKAGE_NAME, path=[str(install_target)])
        )
        version = distributions[0].version if len(distributions) == 1 else None
        origin = install_target / "codex_cli_bin" / "__init__.py"
        installed = (version, origin) if version and origin.is_file() else None
        install_location = str(install_target)
    else:
        if same_interpreter:
            importlib.invalidate_caches()
        installed = _installed_runtime(
            python_executable, deadline, same_interpreter, post_install=True
        )
        install_location = str(python_executable)
    if installed is None or _normalized_package_version(installed[0]) != normalized_requested:
        installed_version = installed[0] if installed else None
        raise RuntimeSetupError(
            f"Expected {PACKAGE_NAME} {requested_version} in {install_location}, "
            f"but found {installed_version!r} after installation."
        )
    _verify_installed_runtime(
        integrity, installed[1], expected, same_interpreter and install_target is None
    )
    return requested_version


def _runtime_integrity(sdk_python_dir: Path) -> ModuleType:
    path = sdk_python_dir / "src" / "openai_codex" / "_runtime_integrity.py"
    if not path.is_file():
        path = Path(importlib.metadata.distribution(SDK_PACKAGE_NAME).locate_file(
            "openai_codex/_runtime_integrity.py"
        ))
    spec = importlib.util.spec_from_file_location("_runtime_integrity", path)
    if spec is None or spec.loader is None:
        raise RuntimeSetupError(f"Cannot load runtime digest verifier at {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _runtime_pin_path(sdk_python_dir: Path, name: str) -> Path:
    source = sdk_python_dir / "src" / "openai_codex"
    if source.is_dir():
        return source / name
    return Path(importlib.metadata.distribution(SDK_PACKAGE_NAME).locate_file(f"openai_codex/{name}"))


def _verify_installed_runtime(
    integrity: ModuleType, origin: Path, expected: dict[str, str], same_interpreter: bool,
) -> None:
    try:
        integrity.verify_runtime(origin.parent, expected)
    except (ValueError, OSError) as exc:
        raise RuntimeSetupError(
            f"{exc}. Reinstall the matching KD4 runtime in the selected environment."
        ) from exc
    if same_interpreter:
        _require_current_runtime_origin(origin)


def platform_asset_name() -> str:
    return _RUNTIME_ASSETS[platform_wheel_tag()]


def platform_wheel_tag(
    python_executable: str | Path | None = None, *, deadline: float | None = None
) -> str:
    """Return the Windows wheel platform for the selected Python interpreter."""
    if python_executable is None:
        python_executable = sys.executable
        wheel_platform = sysconfig.get_platform()
    else:
        # Windows wheel tags use the interpreter build platform, not the host CPU.
        result = _run_bounded(
            [
                str(python_executable),
                "-I",
                "-S",
                "-B",
                "-c",
                "import sysconfig; print(sysconfig.get_platform())",
            ],
            f"determine the wheel platform for {python_executable}",
            _PROBE_TIMEOUT,
            deadline,
        )
        wheel_platform = result.stdout.strip()

    platform_tag = wheel_platform.replace("-", "_")
    if platform_tag not in _RUNTIME_ASSETS:
        raise RuntimeSetupError(
            f"Unsupported runtime wheel platform {wheel_platform!r} for {python_executable}; "
            "Windows x64 or ARM64 is required."
        )
    return platform_tag


def _is_current_interpreter(python_executable: str | Path) -> bool:
    executable = shutil.which(str(python_executable)) or python_executable
    # Do not resolve symlinks: a distinct venv may link to this interpreter.
    return Path(executable).absolute() == Path(sys.executable).absolute()


def _interpreter_args(python_executable: str | Path, same_interpreter: bool) -> list[str]:
    args = [str(python_executable), "-E", "-B"]
    if os.environ.get("PYTHONNOUSERSITE") or (same_interpreter and sys.flags.no_user_site):
        args.append("-s")
    return args


def _installed_runtime(
    python_executable: str | Path, deadline: float, same_interpreter: bool,
    *, post_install: bool = False,
) -> tuple[str, Path] | None:
    # Absence or incompleteness must be reported explicitly by a successful
    # child. Let unexpected exceptions retain their tracebacks.
    snippet = _SAFE_COMMAND_PATH + """
import importlib.metadata
import importlib.util
import json
import stat
from pathlib import Path


def is_file(path):
    # Path.is_file() can suppress filesystem errors, depending on Python's
    # version. An inaccessible payload is not evidence of a missing file.
    try:
        return stat.S_ISREG(path.stat().st_mode)
    except (FileNotFoundError, NotADirectoryError):
        return False


def probe(package):
    try:
        dist = importlib.metadata.distribution(package)
    except importlib.metadata.PackageNotFoundError:
        dist = None
    spec = importlib.util.find_spec('codex_cli_bin')
    if dist is None:
        if spec is None:
            return {'status': 'missing'}
        location = spec.origin or spec.submodule_search_locations
        return {'status': 'wrong_origin', 'detail': (
            f'codex_cli_bin resolves to {location}, but {package} metadata was not found'
        )}

    expected = Path(dist.locate_file('codex_cli_bin/__init__.py')).resolve()
    if spec is not None and spec.origin is not None:
        origin = Path(spec.origin).absolute()
        if origin.resolve() != expected:
            return {'status': 'wrong_origin', 'detail': (
                f'codex_cli_bin resolves to {origin}; expected {expected}'
            )}
        origin_present = is_file(origin)
    else:
        if spec is not None:
            locations = {Path(p).resolve() for p in spec.submodule_search_locations or ()}
            if locations != {expected.parent}:
                return {'status': 'wrong_origin', 'detail': (
                    f'codex_cli_bin resolves to a namespace at {spec.submodule_search_locations}; '
                    f'expected {expected}'
                )}
        if is_file(expected):
            raise RuntimeError(f'codex_cli_bin cannot be resolved to its initializer at {expected}')
        origin = expected
        origin_present = False

    required = (origin.parent / 'bin/codex.exe', origin.parent / 'codex-package.json')
    missing = [] if origin_present else [str(origin)]
    missing.extend(str(path) for path in required if not is_file(path))
    version = dist.version
    if missing:
        return {'status': 'incomplete', 'version': version, 'detail': (
            'incomplete runtime payload: missing regular files ' + ', '.join(missing)
        )}
    return {'status': 'installed', 'version': version, 'origin': str(origin)}


print(json.dumps(probe(sys.argv[1])))
"""
    phase = "after installation" if post_install else "before installation"
    action = f"probe {PACKAGE_NAME} in {python_executable} {phase}"
    result = _run_bounded(
        [*_interpreter_args(python_executable, same_interpreter), "-c", snippet, PACKAGE_NAME],
        action,
        _PROBE_TIMEOUT,
        deadline,
        check=False,
    )
    _require_command_success(result, action)
    invalid = f"Invalid runtime probe output when attempting to {action}."
    try:
        report = json.loads(result.stdout)
    except (ValueError, RecursionError) as exc:
        raise RuntimeSetupError(invalid) from exc
    if report == {"status": "missing"}:
        if post_install:
            raise RuntimeSetupError(f"Failed to {action}: package distribution is missing.")
        return None
    if not isinstance(report, dict):
        raise RuntimeSetupError(invalid)
    status = report.get("status")
    detail = report.get("detail")
    if status == "wrong_origin" and isinstance(detail, str) and detail:
        raise RuntimeSetupError(f"Failed to {action}: {detail}.")
    if status not in ("installed", "incomplete"):
        raise RuntimeSetupError(f"{invalid} Unrecognized outcome {status!r}.")

    # A malformed metadata version is not evidence of a version mismatch.
    from packaging.version import InvalidVersion, Version

    version = report.get("version")
    if not isinstance(version, str):
        raise RuntimeSetupError(f"Failed to {action}: runtime metadata has no version.")
    try:
        Version(_normalized_package_version(version))
    except InvalidVersion as exc:
        raise RuntimeSetupError(f"Failed to {action}: invalid installed version {version!r}.") from exc
    if status == "incomplete":
        if report.keys() != {"status", "version", "detail"} or not isinstance(detail, str) or not detail:
            raise RuntimeSetupError(invalid)
        if post_install:
            raise RuntimeSetupError(f"Failed to {action}: {detail}.")
        return None

    origin = report.get("origin")
    if not isinstance(origin, str) or not Path(origin).is_absolute():
        raise RuntimeSetupError(f"{invalid} Expected an absolute installed origin.")
    return version, Path(origin)


def _require_current_runtime_origin(expected: Path) -> None:
    # Examples and notebooks import the runtime from this process, whose
    # sys.path (and already-loaded modules) may differ from the child probe.
    try:
        spec = importlib.util.find_spec("codex_cli_bin")
    except ValueError:
        spec = None
    if spec is None or spec.origin is None or Path(spec.origin).resolve() != expected.resolve():
        raise RuntimeSetupError(
            f"This process does not resolve {PACKAGE_NAME} from {expected}. "
            "Remove the conflicting import path or restart in the selected Python environment."
        )


def _release_metadata(version: str, destination: Path, deadline: float) -> dict[str, object]:
    release_tag = _release_tag(version)
    url = f"https://api.github.com/repos/{REPO_SLUG}/releases/tags/{release_tag}"
    action = f"resolve release metadata for {release_tag} from {REPO_SLUG}"
    use_token = _github_token() is not None
    result = _fetch_release_url(
        url, destination, "application/vnd.github+json", use_token, action, _METADATA_TIMEOUT, deadline
    )
    if use_token and result.returncode == _HTTP_UNAUTHORIZED:
        result = _fetch_release_url(
            url, destination, "application/vnd.github+json", False, action, _METADATA_TIMEOUT, deadline
        )
    _require_command_success(result, action)
    try:
        with destination.open("rb") as response:
            metadata = json.load(response)
    except (OSError, ValueError) as exc:
        raise RuntimeSetupError(f"GitHub returned unreadable metadata for {release_tag}.") from exc
    if not isinstance(metadata, dict):
        raise RuntimeSetupError(f"GitHub returned malformed metadata for {release_tag}.")
    return metadata


def _required_release_asset(
    version: str, temp_root: Path, asset_name: str, deadline: float, sdk_python_dir: Path
) -> tuple[dict[str, object], str]:
    release_tag = _release_tag(version)
    try:
        metadata = _release_metadata(version, temp_root / "release.json", deadline)
    except RuntimeSetupError:
        gh = shutil.which("gh")
        if gh is None:
            raise
        result = _run_bounded(
            [
                gh,
                "api",
                "--hostname",
                "github.com",
                f"repos/{REPO_SLUG}/releases/tags/{release_tag}",
            ],
            f"resolve release metadata for {release_tag} with gh",
            _METADATA_TIMEOUT,
            deadline,
            env={**os.environ, "GH_PROMPT_DISABLED": "1"},
            owner=_checkout_process_owner(sdk_python_dir),
        )
        try:
            metadata = json.loads(result.stdout)
        except ValueError as exc:
            raise RuntimeSetupError(f"gh returned unreadable metadata for {release_tag}.") from exc
    assets = metadata.get("assets") if isinstance(metadata, dict) else None
    if not isinstance(assets, list):
        raise RuntimeSetupError(f"Release {release_tag} returned malformed assets metadata.")
    candidates = [
        asset for asset in assets if isinstance(asset, dict) and asset.get("name") == asset_name
    ]
    if len(candidates) != 1:
        raise RuntimeSetupError(f"Expected one asset named {asset_name} in release {release_tag}.")
    asset = candidates[0]
    digest = asset.get("digest")
    match = re.fullmatch(r"sha256:([0-9a-fA-F]{64})", digest) if isinstance(digest, str) else None
    if match is None:
        raise RuntimeSetupError(f"Could not find SHA-256 digest for release asset {asset_name}.")
    return asset, match[1].lower()


def _verify_archive_digest(path: Path, expected: str) -> None:
    try:
        with path.open("rb") as stream:
            digest = hashlib.sha256()
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
    except OSError as exc:
        raise RuntimeSetupError(f"Unable to read runtime archive {path.name}.") from exc
    if digest.hexdigest() != expected:
        raise RuntimeSetupError(f"SHA-256 mismatch for runtime archive {path.name}.")


def _download_release_archive(
    version: str, temp_root: Path, asset_name: str, deadline: float, sdk_python_dir: Path
) -> Path:
    archive_path = temp_root / asset_name
    partial_path = temp_root / f"{asset_name}.part"
    release_tag = _release_tag(version)
    asset, expected = _required_release_asset(version, temp_root, asset_name, deadline, sdk_python_dir)
    failures = []

    def fetch(url: str, accept: str, token: bool, action: str) -> Path:
        result = _fetch_release_url(
            url, partial_path, accept, token, action, _DOWNLOAD_TIMEOUT, deadline
        )
        _require_command_success(result, action)
        _verify_archive_digest(partial_path, expected)
        partial_path.replace(archive_path)
        return archive_path

    browser_download_url = (
        f"https://github.com/{REPO_SLUG}/releases/download/{release_tag}/{asset_name}"
    )
    try:
        return fetch(
            browser_download_url, "", False, f"download {release_tag} asset {asset_name} from GitHub"
        )
    except RuntimeSetupError as exc:
        failures.append(str(exc))

    if _github_token() is not None:
        try:
            asset_id = asset.get("id")
            if type(asset_id) is not int or asset_id <= 0:
                raise RuntimeSetupError(f"Release {release_tag} returned an invalid asset ID.")
            # Construct the API URL; never send a token to a URL from metadata.
            api_url = f"https://api.github.com/repos/{REPO_SLUG}/releases/assets/{asset_id}"
            return fetch(
                api_url, "application/octet-stream", True,
                f"download {release_tag} asset {asset_name} through the GitHub API",
            )
        except RuntimeSetupError as exc:
            failures.append(str(exc))

    gh = shutil.which("gh")
    if gh is None:
        failures.append("Provide GH_TOKEN/GITHUB_TOKEN or install/authenticate GitHub CLI.")
    else:
        try:
            _run_bounded(
                [
                    gh,
                    "release",
                    "download",
                    release_tag,
                    "--repo",
                    f"github.com/{REPO_SLUG}",
                    "--pattern",
                    asset_name,
                    "--dir",
                    str(temp_root),
                ],
                f"download {release_tag} asset {asset_name} with gh",
                _DOWNLOAD_TIMEOUT,
                deadline,
                env={**os.environ, "GH_PROMPT_DISABLED": "1"},
                owner=_checkout_process_owner(sdk_python_dir),
            )
            _verify_archive_digest(archive_path, expected)
            return archive_path
        except RuntimeSetupError as exc:
            failures.append(str(exc))

    details = "\n".join(failures)
    raise RuntimeSetupError(f"Unable to download {asset_name} for {release_tag}.\n{details}")


def _fetch_release_url(
    url: str,
    destination: Path,
    accept: str,
    use_token: bool,
    action: str,
    timeout: float,
    deadline: float,
) -> subprocess.CompletedProcess[str]:
    # urllib's timeout bounds socket inactivity, not DNS, header trickle or
    # total transfer time. A disposable child lets us stop the whole request.
    return _run_bounded(
        [
            sys.executable,
            "-I",
            "-S",
            "-B",
            "-c",
            "import runpy, sys; "
            "runpy.run_path(sys.argv[1])['_write_release_response'](*sys.argv[2:])",
            str(Path(__file__).resolve()),
            url,
            str(destination),
            accept,
            str(int(use_token)),
        ],
        action,
        timeout,
        deadline,
        check=False,
    )


class _HTTPSRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, msg, headers, new_url):
        if urllib.parse.urlsplit(new_url).scheme != "https":
            raise urllib.error.URLError("GitHub release download redirected outside HTTPS.")
        return super().redirect_request(request, fp, code, msg, headers, new_url)


def _write_release_response(url: str, destination: str, accept: str, use_token: str) -> None:
    request = urllib.request.Request(url, headers={"User-Agent": "codex-python-runtime-setup"})
    if accept:
        request.add_header("Accept", accept)
    if use_token == "1":
        parsed = urllib.parse.urlsplit(url)
        if (parsed.scheme, parsed.netloc) != ("https", "api.github.com"):
            raise SystemExit("Refusing to send GitHub credentials outside https://api.github.com.")
        token = _github_token()
        if token:
            # GitHub's asset API may redirect to a signed CDN URL. Do not
            # copy the bearer token into that (or any other) redirect.
            request.add_unredirected_header("Authorization", f"Bearer {token}")
    try:
        opener = urllib.request.build_opener(_HTTPSRedirectHandler())
        with (
            opener.open(request, timeout=_HTTP_IDLE_TIMEOUT) as response,
            open(destination, "wb") as output,
        ):
            # Sized HTTPResponse reads may reach EOF without detecting a
            # short Content-Length body. Do not publish that asset.
            expected_size = response.length
            shutil.copyfileobj(response, output)
            if expected_size is not None and output.tell() != expected_size:
                raise OSError("incomplete HTTP response")
    except urllib.error.HTTPError as exc:
        print(f"HTTP {exc.code}", file=sys.stderr)
        raise SystemExit(_HTTP_UNAUTHORIZED if exc.code == 401 else 1) from None
    except (OSError, ValueError, http.client.HTTPException) as exc:
        # Report the failure class without leaking a signed redirect URL.
        reason = exc.reason if isinstance(exc, urllib.error.URLError) else exc
        detail = (
            "socket inactivity timeout" if isinstance(reason, TimeoutError) else type(exc).__name__
        )
        print(f"HTTP transfer failed ({detail}).", file=sys.stderr)
        raise SystemExit(1) from None


def _locked_runtime_wheel(
    sdk_python_dir: Path, version: str, platform_tag: str, temp_root: Path,
) -> Path | None:
    """Snapshot the exact local KD4 wheel from the checkout lock, never a registry candidate."""
    lock = sdk_python_dir / "uv.lock"
    if not lock.is_file():
        return None
    filename = f"{PACKAGE_NAME.replace('-', '_')}-{version}-py3-none-{platform_tag}.whl"
    packages = _read_toml(lock).get("package")
    if not isinstance(packages, list):
        raise RuntimeSetupError(f"Invalid package list in {lock}.")
    for package in packages:
        match package:
            case {"name": name, "version": pinned, "source": {"path": str(path)}}:
                if name != PACKAGE_NAME or pinned != version or Path(path).name != filename:
                    continue
            case _:
                continue
        match package.get("wheels"):
            case [{"filename": wheel, "hash": str(checksum)}] if wheel == filename:
                digest = re.fullmatch(r"sha256:([0-9a-f]{64})", checksum)
            case _:
                raise RuntimeSetupError(f"Invalid wheel entry for {filename} in {lock}.")
        if digest is None:
            raise RuntimeSetupError(f"Missing SHA-256 for {filename} in {lock}.")
        source = sdk_python_dir / path
        if not source.is_file():
            return None
        snapshot = temp_root / filename
        shutil.copyfile(source, snapshot)
        _verify_archive_digest(snapshot, digest[1])
        return snapshot
    return None


def _stage_runtime_package(
    sdk_python_dir: Path,
    runtime_version: str,
    runtime_package_archive: Path,
    staging_dir: Path,
    *,
    platform_tag: str,
) -> Path:
    script_module = _load_update_script_module(sdk_python_dir)
    return script_module.stage_python_runtime_package(  # type: ignore[no-any-return]
        staging_dir,
        runtime_version,
        runtime_package_archive.resolve(),
        platform_tag=platform_tag,
    )


def _require_unoccupied_target(install_target: Path) -> None:
    if os.path.lexists(install_target) and not install_target.is_dir():
        raise RuntimeSetupError(f"Runtime install target is not a directory: {install_target}")
    distribution = PACKAGE_NAME.replace("-", "_")
    if os.path.lexists(install_target / "codex_cli_bin") or any(
        install_target.glob(f"{distribution}-*.dist-info")
    ):
        raise RuntimeSetupError(f"{PACKAGE_NAME} already occupies {install_target}")


def _install_runtime_package(
    python_executable: str | Path,
    package: Path,
    install_target: Path | None,
    deadline: float,
    same_interpreter: bool,
    sdk_python_dir: Path,
) -> None:
    owner = _checkout_process_owner(sdk_python_dir)
    # uv-managed project environments need not contain pip. Only install the
    # verified local wheel this way; native release stages still need a build.
    uv = shutil.which("uv") if package.suffix == ".whl" else None
    if uv:
        args = [
            uv, "pip", "install", "--python", str(python_executable), "--offline",
            "--no-index", "--no-deps", "--reinstall",
        ]
    else:
        args = [
            *_interpreter_args(python_executable, same_interpreter),
            "-c",
            _SAFE_COMMAND_PATH
            + "import runpy; runpy.run_module('pip', run_name='__main__', alter_sys=True)",
            "install",
            "--force-reinstall",
            "--no-deps",
        ]
    if install_target is not None:
        install_target.mkdir(parents=True, exist_ok=True)
        # Retain the late guard: the path may have become occupied during staging.
        _require_unoccupied_target(install_target)
        args.extend(["--target", str(install_target)])
    args.append(str(package))
    env = {
        key: value for key, value in os.environ.items() if key not in {"PYTHONPATH", "PYTHONHOME"}
    }
    _run_bounded(
        args,
        f"install {PACKAGE_NAME} into {python_executable} from {package}",
        _INSTALL_TIMEOUT,
        deadline,
        env=env,
        owner=owner,
    )


def _checkout_process_owner(sdk_python_dir: Path) -> ModuleType:
    # This bootstrap lives beside, not inside, the SDK wheel. The source tree
    # already supplies the staging code; use its process owner for gh and pip.
    root = sdk_python_dir.resolve().parents[1]
    expected = root / "scripts" / "common" / "process_owner.py"
    name = "scripts.common.process_owner"
    root_entry = str(root)
    sys.path.insert(0, root_entry)
    try:
        spec = importlib.util.find_spec(name)
        if spec is None or spec.origin is None or Path(spec.origin).resolve() != expected:
            raise ImportError(f"Expected {name} at {expected}")
        return importlib.import_module(name)
    except (ImportError, ValueError) as exc:
        raise RuntimeSetupError(f"Unable to load the checkout process owner at {expected}.") from exc
    finally:
        sys.path.remove(root_entry)


def _run_bounded(
    args: list[str],
    action: str,
    limit: float,
    deadline: float | None,
    *,
    check: bool = True,
    env: dict[str, str] | None = None,
    owner: ModuleType | None = None,
) -> subprocess.CompletedProcess[str]:
    remaining = limit if deadline is None else min(limit, deadline - time.monotonic())
    if remaining <= 0:
        raise RuntimeSetupError(f"Runtime setup deadline reached before attempting to {action}.")
    # Do not depend on pipe EOF to settle or cancel a child. The checkout
    # owner also contains gh/pip and their descendants before cleanup.
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        try:
            if owner is None:
                finished = subprocess.run(
                    args, stdout=stdout, stderr=stderr, timeout=remaining, env=env
                )
            else:
                try:
                    finished = owner.run_owned(
                        args,
                        stdout=stdout,
                        stderr=stderr,
                        timeout=remaining,
                        env=env,
                        require_descendant_containment=True,
                    )
                except owner.CleanupFailed as exc:
                    raise RuntimeSetupError(
                        f"Could not confirm process cleanup after attempting to {action}."
                    ) from exc
        except subprocess.TimeoutExpired as exc:
            raise RuntimeSetupError(f"Timed out after {remaining:.1f}s trying to {action}.") from exc
        except OSError as exc:
            raise RuntimeSetupError(f"Unable to {action}: {exc}") from exc
        encoding = locale.getpreferredencoding(False)
        stdout.seek(0)
        stderr.seek(0)
        result = subprocess.CompletedProcess(
            finished.args,
            finished.returncode,
            stdout.read().decode(encoding, errors="replace"),
            stderr.read().decode(encoding, errors="replace"),
        )
    if check:
        _require_command_success(result, action)
    return result


def _require_command_success(result: subprocess.CompletedProcess[str], action: str) -> None:
    if result.returncode:
        raise RuntimeSetupError(
            f"Failed to {action} (exit code {result.returncode}).\n"
            f"STDOUT:\n{result.stdout}\nSTDERR:\n{result.stderr}"
        )


def _load_update_script_module(sdk_python_dir: Path):
    script_path = sdk_python_dir / "scripts" / "update_sdk_artifacts.py"
    spec = importlib.util.spec_from_file_location("update_sdk_artifacts", script_path)
    if spec is None or spec.loader is None:
        raise RuntimeSetupError(f"Failed to load {script_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _github_token() -> str | None:
    for env_name in ("GH_TOKEN", "GITHUB_TOKEN"):
        token = os.environ.get(env_name)
        if token:
            return token
    return None


def _normalized_package_version(version: str) -> str:
    normalized = version.strip()
    if normalized.startswith("rust-v"):
        normalized = normalized.removeprefix("rust-v")
    elif normalized.startswith("v"):
        normalized = normalized.removeprefix("v")

    normalized = re.sub(r"-alpha\.?([0-9]+)$", r"a\1", normalized)
    normalized = re.sub(r"-beta\.?([0-9]+)$", r"b\1", normalized)
    normalized = re.sub(r"-rc\.?([0-9]+)$", r"rc\1", normalized)
    return normalized


def _codex_release_version(version: str) -> str:
    normalized = _normalized_package_version(version)
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)*)(a|b|rc)([0-9]+)", normalized)
    if match is None:
        return normalized

    base, prerelease, number = match.groups()
    prerelease_name = {"a": "alpha", "b": "beta", "rc": "rc"}[prerelease]
    return f"{base}-{prerelease_name}.{number}"


def _release_tag(version: str) -> str:
    return f"rust-v{_codex_release_version(version)}"


def _read_toml(path: Path) -> dict[str, object]:
    if sys.version_info >= (3, 11):
        import tomllib
    else:
        try:
            import tomli as tomllib
        except ModuleNotFoundError as exc:
            raise _missing_parser_dependency("tomli") from exc
    try:
        with path.open("rb") as source:
            return tomllib.load(source)
    except (OSError, ValueError) as exc:
        raise RuntimeSetupError(f"Unable to read project metadata in {path}.") from exc


def _source_tree_runtime_dependency_version() -> str | None:
    """Read the runtime dependency pin when the SDK is running from a checkout."""
    pyproject_path = Path(__file__).resolve().parent / "pyproject.toml"
    if not pyproject_path.exists():
        return None

    metadata = _read_toml(pyproject_path)
    project = metadata.get("project")
    dependencies = project.get("dependencies") if isinstance(project, dict) else None
    if not isinstance(dependencies, list) or not all(isinstance(dep, str) for dep in dependencies):
        raise RuntimeSetupError(f"Invalid project.dependencies in {pyproject_path}.")
    pin = _runtime_pin_from_requirements(dependencies, str(pyproject_path))
    if pin is None:
        raise RuntimeSetupError(f"No active {PACKAGE_NAME} dependency in {pyproject_path}.")
    return pin


def _installed_sdk_runtime_dependency_version() -> str | None:
    """Read the runtime dependency pin from installed package metadata."""
    return _runtime_pin_from_requirements(
        importlib.metadata.requires(SDK_PACKAGE_NAME) or [], f"{SDK_PACKAGE_NAME} metadata"
    )


def _missing_parser_dependency(name: str) -> RuntimeSetupError:
    return RuntimeSetupError(
        f"Missing runtime-setup dependency {name!r} in {sys.executable}. "
        "Use the SDK project environment with its declared dependencies installed."
    )


def _runtime_pin_from_requirements(requirements: list[str], origin: str) -> str | None:
    try:
        from packaging.requirements import InvalidRequirement, Requirement
        from packaging.utils import canonicalize_name
        from packaging.version import Version
    except ModuleNotFoundError as exc:
        raise _missing_parser_dependency("packaging") from exc

    pins: set[str] = set()
    for value in requirements:
        try:
            requirement = Requirement(value)
        except InvalidRequirement as exc:
            raise RuntimeSetupError(f"Invalid dependency {value!r} in {origin}.") from exc
        if canonicalize_name(requirement.name) != PACKAGE_NAME:
            continue
        if requirement.marker is not None and not requirement.marker.evaluate({"extra": ""}):
            continue
        specifiers = tuple(requirement.specifier)
        if (
            requirement.url is not None
            or len(specifiers) != 1
            or specifiers[0].operator != "=="
            or "*" in specifiers[0].version
        ):
            raise RuntimeSetupError(f"{PACKAGE_NAME} in {origin} must have one exact version pin.")
        pins.add(str(Version(specifiers[0].version)))

    if len(pins) > 1:
        raise RuntimeSetupError(f"Conflicting {PACKAGE_NAME} pins in {origin}.")
    return next(iter(pins), None)


__all__ = [
    "PACKAGE_NAME",
    "SDK_PACKAGE_NAME",
    "RuntimeSetupError",
    "ensure_runtime_package_installed",
    "pinned_runtime_version",
    "platform_asset_name",
]
