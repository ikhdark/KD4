#!/usr/bin/env python3

import argparse
import ast
import importlib.util
import io
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tokenize
import types
import typing
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence, get_args, get_origin
from uuid import uuid4

SDK_DISTRIBUTION_NAME = "openai-codex"
RUNTIME_DISTRIBUTION_NAME = "openai-codex-cli-bin"
RUNTIME_PACKAGE_ROOT = Path("src") / "codex_cli_bin"
STAGE_MARKER = ".codex-python-stage"
CODEX_PACKAGE_METADATA = "codex-package.json"
GENERATED_PACKAGE_INIT = '"""Auto-generated Python types derived from the app-server schemas."""\n'
_generation_root: ContextVar[Path | None] = ContextVar("generation_root", default=None)
_generation_inputs: ContextVar[dict[Path, bytes] | None] = ContextVar(
    "generation_inputs", default=None
)
_COMPATIBILITY = Path(__file__).with_name("compatibility")
_LEGACY_GOALS = _COMPATIBILITY / "thread_goals.cli-0.149.0.json"
_EXPERIMENTAL_NOTIFICATIONS = _COMPATIBILITY / "experimental_notifications.json"
_EXPERIMENTAL_OUTPUT_FIELDS = _COMPATIBILITY / "experimental_output_fields.json"
_EXPERIMENTAL_REQUEST_VARIANTS = _COMPATIBILITY / "experimental_request_variants.json"


def _read_generation_json(path: Path) -> Any:
    inputs = _generation_inputs.get()
    # Normalization mutates these objects. Parse a fresh value from the same
    # bytes for each consumer, including the raw error enum postprocessor.
    return json.loads(path.read_bytes() if inputs is None else inputs[path])


def repo_root() -> Path:
    return Path(__file__).resolve().parents[3]


def sdk_root() -> Path:
    return _generation_root.get() or repo_root() / "sdk" / "python"


def _repository_lock(path: Path, resource: str):
    root = str(repo_root())
    if root not in sys.path:
        sys.path.insert(0, root)
    from scripts.common.generated_output_lock import repository_lock

    # A distinct resource from the Rust schema lock: schema publication may
    # invoke this generator while retaining its own lock. Neither waits.
    return repository_lock(path, "Python artifact generator", resource)


def _remove_owned_path(path: Path) -> None:
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path)
    else:
        path.unlink(missing_ok=True)


def _report_rollback_error(error: BaseException, detail: str) -> None:
    add_note = getattr(error, "add_note", None)
    if add_note is not None:
        add_note(detail)
    else:
        try:
            print(detail, file=sys.stderr)
        except (OSError, ValueError):
            # Secondary reporting must not prevent the remaining restores.
            pass


def _publish_staged_paths(pairs: list[tuple[Path, Path]]) -> None:
    """Publish one owned set, restoring all prior paths on errors/cancellation."""
    backups: list[tuple[Path, Path, bool]] = []
    installed: list[Path] = []
    try:
        for staged, destination in pairs:
            destination.parent.mkdir(parents=True, exist_ok=True)
            # Backups survive a failed rollback, independently of stage cleanup.
            backup = Path(
                tempfile.mkdtemp(prefix=f".{destination.name}.backup-", dir=destination.parent)
            )
            existed = destination.exists() or destination.is_symlink()
            backups.append((destination, backup, existed))
            if existed:
                os.replace(destination, backup / "old")
            installed.append(destination)
            os.replace(staged, destination)
    except BaseException as error:
        for destination, backup, existed in reversed(backups):
            try:
                if destination in installed and (os.path.lexists(backup / "old") or not existed):
                    _remove_owned_path(destination)
                if os.path.lexists(backup / "old"):
                    os.replace(backup / "old", destination)
            except OSError as restore_error:
                _report_rollback_error(error, f"Could not restore {destination}; backup directory {backup}: {restore_error}")
            try:
                if not os.path.lexists(backup / "old"):
                    shutil.rmtree(backup)
            except OSError as cleanup_error:
                _report_rollback_error(error, f"Could not clean backup directory {backup}: {cleanup_error}")
        raise
    else:
        for _, backup, _ in backups:
            shutil.rmtree(backup)


def app_server_schema_dir() -> Path:
    """Return the fork-local app-server schema directory owned by the Rust generator."""
    return repo_root() / "codex-rs" / "app-server-protocol" / "schema" / "json"


def python_runtime_root() -> Path:
    return repo_root() / "sdk" / "python-runtime"


def schema_bundle_path(schema_dir: Path) -> Path:
    """Return the aggregate v2 schema bundle emitted by the app-server generator."""
    return schema_dir / "codex_app_server_protocol.v2.schemas.json"


def staged_runtime_package_root(root: Path) -> Path:
    return root / RUNTIME_PACKAGE_ROOT


def run(cmd: list[str], cwd: Path) -> None:
    subprocess.run(cmd, cwd=str(cwd), check=True)


def run_python_module(module: str, args: list[str], cwd: Path) -> None:
    run([sys.executable, "-m", module, *args], cwd)


def normalize_codex_version(version: str) -> str:
    normalized = version.strip()
    if normalized.startswith("rust-v"):
        normalized = normalized.removeprefix("rust-v")
    elif normalized.startswith("v"):
        normalized = normalized.removeprefix("v")

    normalized = re.sub(r"-alpha\.?([0-9]+)$", r"a\1", normalized)
    normalized = re.sub(r"-beta\.?([0-9]+)$", r"b\1", normalized)
    normalized = re.sub(r"-rc\.?([0-9]+)$", r"rc\1", normalized)

    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+)*(?:(?:a|b|rc)[0-9]+)?", normalized):
        raise RuntimeError(f"Could not normalize Codex version {version!r} to a PEP 440 version")
    return normalized


def _validate_staging_destination(src: Path, dst: Path) -> None:
    source = src.resolve(strict=True)
    destination = dst.resolve()
    if source == destination or source in destination.parents or destination in source.parents:
        raise ValueError(f"staging source and destination overlap: {src} -> {dst}")


def _require_owned_stage(destination: Path, distribution: str) -> None:
    if not os.path.lexists(destination):
        return
    info = destination.lstat()
    indirect = stat.S_ISLNK(info.st_mode) or (
        getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    )
    if stat.S_ISDIR(info.st_mode) and not indirect:
        if not any(destination.iterdir()):
            return
        marker = destination / STAGE_MARKER
        if not marker.is_symlink() and marker.is_file():
            if marker.read_text(encoding="utf-8").strip() == distribution:
                return
    raise ValueError(f"refusing to replace an unowned Python package stage: {destination}")


def _copy_package_tree(src: Path, dst: Path) -> None:
    _validate_staging_destination(src, dst)
    if dst.exists():
        if dst.is_dir():
            shutil.rmtree(dst)
        else:
            dst.unlink()
    shutil.copytree(
        src,
        dst,
        ignore=shutil.ignore_patterns(
            ".venv",
            ".venv2",
            ".pytest_cache",
            "__pycache__",
            "build",
            "dist",
            "*.pyc",
        ),
    )
    # Release stages rewrite project metadata; the checkout lock describes the
    # development project, not the staged wheel build.
    development_lock = dst / "uv.lock"
    if development_lock.is_file():
        development_lock.unlink()


def _rewrite_project_version(pyproject_text: str, version: str) -> str:
    updated, count = re.subn(
        r'^version = "[^"]+"$',
        f'version = "{version}"',
        pyproject_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise RuntimeError("Could not rewrite project version in pyproject.toml")
    return updated


def _rewrite_runtime_dependency(pyproject_text: str, runtime_version: str) -> str:
    package_version = normalize_codex_version(runtime_version)
    updated, count = re.subn(
        rf'"{re.escape(RUNTIME_DISTRIBUTION_NAME)}==[^"]+"',
        f'"{RUNTIME_DISTRIBUTION_NAME}=={package_version}"',
        pyproject_text,
        count=1,
    )
    if count != 1:
        raise RuntimeError(
            f"Could not rewrite {RUNTIME_DISTRIBUTION_NAME} dependency in pyproject.toml"
        )
    return updated


def _rewrite_runtime_platform_tag(pyproject_text: str, platform_tag: str) -> str:
    section = "[tool.hatch.build.targets.wheel.hooks.custom]"
    section_index = pyproject_text.find(section)
    if section_index == -1:
        raise RuntimeError("Could not find runtime wheel custom hook config")

    next_section_index = pyproject_text.find("\n[", section_index + len(section))
    if next_section_index == -1:
        section_text = pyproject_text[section_index:]
        tail = ""
    else:
        section_text = pyproject_text[section_index:next_section_index]
        tail = pyproject_text[next_section_index:]

    updated_section, count = re.subn(
        r'^platform-tag = "[^"]*"$',
        f'platform-tag = "{platform_tag}"',
        section_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count == 0:
        updated_section = section_text.rstrip() + f'\nplatform-tag = "{platform_tag}"\n'

    return pyproject_text[:section_index] + updated_section + tail


def _rewrite_project_name(pyproject_text: str, name: str) -> str:
    updated, count = re.subn(
        r'^name = "[^"]+"$',
        f'name = "{name}"',
        pyproject_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise RuntimeError("Could not rewrite project name in pyproject.toml")
    return updated


def stage_python_sdk_package(
    staging_dir: Path,
    sdk_version: str,
    runtime_version: str,
    *,
    runtime_archives: dict[str, Path],
    regenerate: bool = False,
) -> Path:
    source = sdk_root()
    _validate_staging_destination(source, staging_dir)
    package_version = normalize_codex_version(sdk_version)
    runtime_version = normalize_codex_version(runtime_version)
    destination = staging_dir.absolute()
    with (
        _repository_lock(destination.with_name(f".{destination.name}.lock"), "Python SDK stage"),
        tempfile.TemporaryDirectory(dir=destination.parent) as td,
    ):
        _require_owned_stage(destination, SDK_DISTRIBUTION_NAME)
        private_stage = Path(td) / "sdk"
        _copy_package_tree(source, private_stage)
        sdk_bin_dir = private_stage / "src" / "openai_codex" / "bin"
        if sdk_bin_dir.exists():
            shutil.rmtree(sdk_bin_dir)

        pyproject_path = private_stage / "pyproject.toml"
        pyproject_text = pyproject_path.read_text(encoding="utf-8")
        pyproject_text = _rewrite_project_name(pyproject_text, SDK_DISTRIBUTION_NAME)
        pyproject_text = _rewrite_project_version(pyproject_text, package_version)
        pyproject_text = _rewrite_runtime_dependency(pyproject_text, runtime_version)
        pyproject_path.write_text(pyproject_text)
        _write_sdk_runtime_pin(private_stage, runtime_version, runtime_archives, Path(td))
        if regenerate:
            token = _generation_root.set(private_stage)
            try:
                generate_types()
            finally:
                _generation_root.reset(token)
        (private_stage / STAGE_MARKER).write_text(f"{SDK_DISTRIBUTION_NAME}\n", encoding="utf-8")
        _publish_staged_paths([(private_stage, destination)])
    return staging_dir


def _write_sdk_runtime_pin(
    staged_sdk: Path, version: str, archives: dict[str, Path], work_dir: Path,
) -> None:
    script = staged_sdk / "src" / "openai_codex" / "_runtime_integrity.py"
    spec = importlib.util.spec_from_file_location("_runtime_integrity", script)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Cannot load SDK runtime verifier: {script}")
    integrity = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(integrity)
    if archives.keys() != integrity.PLATFORMS.keys():
        raise RuntimeError("SDK release requires one native archive for each Windows wheel platform")
    root = str(repo_root())
    if root not in sys.path:
        sys.path.insert(0, root)
    from scripts.codex_package.layout import validate_package_dir
    from scripts.codex_package.targets import PACKAGE_VARIANTS, TARGET_SPECS

    inventories = {}
    for platform, target in integrity.PLATFORMS.items():
        archive = archives[platform].resolve(strict=True)
        payload = work_dir / platform
        _extract_codex_package_archive(archive, payload)
        _require_codex_package_version(payload, archive, version)
        validate_package_dir(payload, PACKAGE_VARIANTS["codex"], TARGET_SPECS[target])
        inventories[platform] = integrity.runtime_inventory(payload)
    pin = script.with_name(integrity.PIN_FILENAME)
    pin.write_text(
        json.dumps({"format": 1, "runtimeVersion": version, "platforms": inventories},
                   sort_keys=True, indent=2) + "\n",
        encoding="utf-8",
    )


def stage_python_runtime_package(
    staging_dir: Path,
    codex_version: str,
    package_archive: Path,
    platform_tag: str | None = None,
) -> Path:
    _validate_staging_destination(python_runtime_root(), staging_dir)
    package_version = normalize_codex_version(codex_version)
    requested_staging_dir = staging_dir
    staging_dir = staging_dir.absolute()
    staging_dir.parent.mkdir(parents=True, exist_ok=True)
    with (
        _repository_lock(
            staging_dir.with_name(f".{staging_dir.name}.lock"), "Python runtime stage"
        ),
        tempfile.TemporaryDirectory(dir=staging_dir.parent) as td,
    ):
        _require_owned_stage(staging_dir, RUNTIME_DISTRIBUTION_NAME)
        private_stage = Path(td) / "runtime"
        _copy_package_tree(python_runtime_root(), private_stage)
        pyproject_path = private_stage / "pyproject.toml"
        pyproject_text = pyproject_path.read_text(encoding="utf-8")
        pyproject_text = _rewrite_project_name(pyproject_text, RUNTIME_DISTRIBUTION_NAME)
        pyproject_text = _rewrite_project_version(pyproject_text, package_version)
        if platform_tag is None:
            configured_tag = re.search(r'^platform-tag = "([^"]+)"$', pyproject_text, re.MULTILINE)
            platform_tag = (configured_tag.group(1) if configured_tag else None) or os.environ.get(
                "CODEX_CLI_BIN_PLATFORM_TAG"
            )
        if not platform_tag:
            from packaging.tags import sys_tags

            platform_tag = next(iter(sys_tags())).platform
        targets = {"win_amd64": "x86_64-pc-windows-msvc", "win_arm64": "aarch64-pc-windows-msvc"}
        if platform_tag not in targets:
            raise RuntimeError(f"Unsupported runtime wheel platform tag: {platform_tag}")
        pyproject_text = _rewrite_runtime_platform_tag(pyproject_text, platform_tag)
        pyproject_path.write_text(pyproject_text)

        # Validate the clean native subtree before adding Python wrapper files.
        native = Path(td) / "native"
        _extract_codex_package_archive(package_archive, native)
        root = str(repo_root())
        if root not in sys.path:
            sys.path.insert(0, root)
        from scripts.codex_package.layout import validate_package_dir
        from scripts.codex_package.targets import PACKAGE_VARIANTS, TARGET_SPECS

        _require_codex_package_version(native, package_archive, package_version)
        validate_package_dir(native, PACKAGE_VARIANTS["codex"], TARGET_SPECS[targets[platform_tag]])
        runtime_package_root = staged_runtime_package_root(private_stage)
        for source in native.iterdir():
            if (runtime_package_root / source.name).exists():
                raise RuntimeError(f"Native package collides with Python wrapper: {source.name}")
            os.replace(source, runtime_package_root / source.name)
        (private_stage / STAGE_MARKER).write_text(f"{RUNTIME_DISTRIBUTION_NAME}\n", encoding="utf-8")
        _publish_staged_paths([(private_stage, staging_dir)])
    return requested_staging_dir


def _require_codex_package_version(package_dir: Path, package_archive: Path, version: str) -> None:
    """Reject archives whose canonical metadata names a different Codex version."""
    metadata = json.loads((package_dir / CODEX_PACKAGE_METADATA).read_text(encoding="utf-8"))
    archive_version = metadata.get("version") if isinstance(metadata, dict) else None
    if not isinstance(archive_version, str) or normalize_codex_version(archive_version) != version:
        raise RuntimeError(
            f"{package_archive} contains Codex version {archive_version!r}; expected {version}"
        )


def _extract_codex_package_archive(package_archive: Path, runtime_package_root: Path) -> None:
    if not package_archive.name.endswith(".tar.gz"):
        raise RuntimeError(f"Expected a .tar.gz Codex package archive: {package_archive}")

    runtime_package_root.mkdir(parents=True, exist_ok=True)
    extraction_root = runtime_package_root.resolve()
    with tarfile.open(package_archive, "r:gz") as archive:
        members = archive.getmembers()
        destinations: dict[str, Path] = {}
        for member in members:
            if member.issym() or member.islnk() or not (member.isfile() or member.isdir()):
                raise RuntimeError(f"Unsafe archive member type: {member.name}")
            destination = (runtime_package_root / member.name).resolve()
            if destination != extraction_root and extraction_root not in destination.parents:
                raise RuntimeError(f"Archive member escapes staging directory: {member.name}")
            destinations[member.name] = destination

        # Extract only the two validated member kinds ourselves. This keeps the
        # Python 3.10 path safe without ever invoking unrestricted extractall.
        for member in members:
            destination = destinations[member.name]
            if member.isdir():
                destination.mkdir(parents=True, exist_ok=True)
            else:
                destination.parent.mkdir(parents=True, exist_ok=True)
                source = archive.extractfile(member)
                if source is None:
                    raise RuntimeError(f"Could not read archive member: {member.name}")
                with source, destination.open("wb") as output:
                    shutil.copyfileobj(source, output)
            os.chmod(destination, member.mode & 0o777)


def _flatten_string_enum_one_of(definition: dict[str, Any]) -> bool:
    branches = definition.get("oneOf")
    if (
        not isinstance(branches, list)
        or not branches
        or set(definition) - {"oneOf", "type", "title", "description"}
        or definition.get("type", "string") != "string"
    ):
        return False

    enum_values: list[str] = []
    for branch in branches:
        if not isinstance(branch, dict):
            return False
        if branch.get("type") != "string":
            return False

        enum = branch.get("enum")
        if not isinstance(enum, list) or len(enum) != 1 or not isinstance(enum[0], str):
            return False

        extra_keys = set(branch) - {"type", "enum", "description", "title"}
        if extra_keys:
            return False

        enum_values.append(enum[0])

    # A repeated branch matches its value more than once, which fails oneOf.
    if len(set(enum_values)) != len(enum_values):
        return False

    definition.pop("oneOf")
    definition["type"] = "string"
    definition["enum"] = enum_values
    return True


DISCRIMINATOR_KEYS = ("type", "method", "mode", "state", "status", "role", "reason")


def _to_pascal_case(value: str) -> str:
    parts = re.split(r"[^0-9A-Za-z]+", value)
    compact = "".join(part[:1].upper() + part[1:] for part in parts if part)
    return compact or "Value"


def _string_literal(value: Any) -> str | None:
    if not isinstance(value, dict):
        return None
    const = value.get("const")
    if isinstance(const, str):
        return const

    enum = value.get("enum")
    if isinstance(enum, list) and enum and len(enum) == 1 and isinstance(enum[0], str):
        return enum[0]
    return None


def _enum_literals(value: Any) -> list[str] | None:
    if not isinstance(value, dict):
        return None
    enum = value.get("enum")
    if not isinstance(enum, list) or not enum or not all(isinstance(item, str) for item in enum):
        return None
    return list(enum)


def _literal_from_property(props: dict[str, Any], key: str) -> str | None:
    return _string_literal(props.get(key))


def _variant_definition_name(base: str, variant: dict[str, Any]) -> str | None:
    # datamodel-code-generator invents numbered helper names for inline union
    # branches unless they carry a stable, unique title up front. We derive
    # those titles from the branch discriminator or other identifying shape.
    props = variant.get("properties")
    if isinstance(props, dict):
        for key in DISCRIMINATOR_KEYS:
            literal = _literal_from_property(props, key)
            if literal is None:
                continue
            pascal = _to_pascal_case(literal)
            if base == "ClientRequest":
                return f"{pascal}Request"
            if base == "ServerRequest":
                return f"{pascal}ServerRequest"
            if base == "ClientNotification":
                return f"{pascal}ClientNotification"
            if base == "ServerNotification":
                return f"{pascal}ServerNotification"
            if base == "EventMsg":
                return f"{pascal}EventMsg"
            return f"{pascal}{base}"

        if len(props) == 1:
            key = next(iter(props))
            pascal = _string_literal(props[key])
            return f"{_to_pascal_case(pascal or key)}{base}"

    required = variant.get("required")
    if isinstance(required, list) and len(required) == 1 and isinstance(required[0], str):
        return f"{_to_pascal_case(required[0])}{base}"

    enum_literals = _enum_literals(variant)
    if enum_literals is not None:
        if len(enum_literals) == 1:
            return f"{_to_pascal_case(enum_literals[0])}{base}"
        return f"{base}Value"

    return None


def _variant_collision_key(base: str, variant: dict[str, Any], generated_name: str) -> str:
    parts = [f"base={base}", f"generated={generated_name}"]
    props = variant.get("properties")
    if isinstance(props, dict):
        for key in DISCRIMINATOR_KEYS:
            literal = _literal_from_property(props, key)
            if literal is not None:
                parts.append(f"{key}={literal}")
        if len(props) == 1:
            parts.append(f"only_property={next(iter(props))}")

    required = variant.get("required")
    if isinstance(required, list) and len(required) == 1 and isinstance(required[0], str):
        parts.append(f"required_only={required[0]}")

    enum_literals = _enum_literals(variant)
    if enum_literals is not None:
        parts.append(f"enum={'|'.join(enum_literals)}")

    return "|".join(parts)


def _set_discriminator_titles(props: dict[str, Any], owner: str) -> None:
    for key in DISCRIMINATOR_KEYS:
        prop = props.get(key)
        if not isinstance(prop, dict):
            continue
        if _string_literal(prop) is None or "title" in prop:
            continue
        prop["title"] = f"{owner}{_to_pascal_case(key)}"


def _annotate_variant_list(variants: list[Any], base: str | None) -> None:
    seen = {
        variant["title"]
        for variant in variants
        if isinstance(variant, dict) and isinstance(variant.get("title"), str)
    }

    for variant in variants:
        if not isinstance(variant, dict):
            continue

        variant_name = variant.get("title")
        generated_name = _variant_definition_name(base, variant) if base else None
        if generated_name is not None and (
            not isinstance(variant_name, str)
            or "/" in variant_name
            or variant_name != generated_name
        ):
            # Titles like `Thread/startedNotification` sanitize poorly in
            # Python, and envelope titles like `ErrorNotification` collide
            # with their payload model names. Rewrite them before codegen so
            # we get `ThreadStartedServerNotification` instead of `...1`.
            if generated_name in seen and variant_name != generated_name:
                raise RuntimeError(
                    "Variant title naming collision detected: "
                    f"{_variant_collision_key(base or '<root>', variant, generated_name)}"
                )
            variant["title"] = generated_name
            seen.add(generated_name)
            variant_name = generated_name

        if isinstance(variant_name, str):
            props = variant.get("properties")
            if isinstance(props, dict):
                _set_discriminator_titles(props, variant_name)

        _annotate_schema(variant, base)


# Map positions hold names, not schemas themselves. Draft 7 dependencies can
# also contain required-name lists, which are filtered out below.
_SCHEMA_MAP_KEYS = (
    "definitions", "$defs", "properties", "patternProperties", "dependencies", "dependentSchemas",
)
_SCHEMA_CHILD_KEYS = (
    "oneOf", "anyOf", "allOf", "items", "prefixItems", "additionalProperties",
    "additionalItems", "contains", "not", "if", "then", "else", "propertyNames",
    "unevaluatedItems", "unevaluatedProperties", "contentSchema",
)


def _schema_children(
    schema: dict[str, Any], *, skip: tuple[str, ...] = ()
) -> Iterator[dict[str, Any]]:
    """Yield subschemas without interpreting schema-shaped literal values."""
    for key in _SCHEMA_MAP_KEYS:
        if key not in skip and isinstance(children := schema.get(key), dict):
            yield from (child for child in children.values() if isinstance(child, dict))
    for key in _SCHEMA_CHILD_KEYS:
        if key in skip:
            continue
        children = schema.get(key)
        if key in {"oneOf", "anyOf", "allOf", "items", "prefixItems"} and isinstance(children, list):
            yield from (child for child in children if isinstance(child, dict))
        elif isinstance(children, dict):
            yield children


def _annotate_schema(value: dict[str, Any], base: str | None = None) -> None:
    # Python integers need no Rust width annotation. Keep the schema's numeric
    # constraints while removing formats unsupported by datamodel-code-generator.
    if value.get("format") in ("uint", "uint8", "uint16", "uint32", "uint64"):
        value.pop("format")

    owner = value.get("title")
    props = value.get("properties")
    if isinstance(owner, str) and isinstance(props, dict):
        _set_discriminator_titles(props, owner)

    for key in ("oneOf", "anyOf"):
        variants = value.get(key)
        if isinstance(variants, list):
            # Preserve title normalization for inline branches of nested unions.
            _annotate_variant_list(variants, base)

    for key in ("definitions", "$defs"):
        definitions = value.get(key)
        if isinstance(definitions, dict):
            for name, schema in definitions.items():
                if isinstance(schema, dict):
                    _annotate_schema(schema, name)

    for child in _schema_children(value, skip=("oneOf", "anyOf", "definitions", "$defs")):
        _annotate_schema(child, base)


def _make_chatgpt_account_email_nullable(schema: dict[str, Any]) -> None:
    definitions = schema.get("definitions")
    if not isinstance(definitions, dict):
        raise RuntimeError("Schema bundle is missing definitions")

    account = definitions.get("Account")
    if not isinstance(account, dict):
        raise RuntimeError("Schema bundle is missing the Account definition")

    for variant in account.get("oneOf", []):
        if not isinstance(variant, dict):
            continue
        properties = variant.get("properties")
        if not isinstance(properties, dict):
            continue
        account_type = properties.get("type")
        if not isinstance(account_type, dict) or account_type.get("enum") != ["chatgpt"]:
            continue
        email = properties.get("email")
        if not isinstance(email, dict):
            raise RuntimeError("ChatGPT account schema is missing email")
        email["type"] = ["string", "null"]
        return

    raise RuntimeError("Schema bundle is missing the ChatGPT account variant")


def _normalize_nullable_typed_maps(schema: Any) -> None:
    """Keep nullable map values typed with the pinned generator's union parser."""
    if not isinstance(schema, dict):
        return
    for child in _schema_children(schema):
        _normalize_nullable_typed_maps(child)
    types_ = schema.get("type")
    if (
        isinstance(types_, list)
        and set(types_) == {"object", "null"}
        and isinstance(schema.get("additionalProperties"), dict)
        and set(schema) <= {"type", "additionalProperties", "title", "description", "default"}
    ):
        # 0.31.2 drops additionalProperties for type=[object,null], but retains
        # it for this equivalent union. Leave more complex schemas untouched.
        values = schema.pop("additionalProperties")
        del schema["type"]
        schema["anyOf"] = [
            {"type": "object", "additionalProperties": values},
            {"type": "null"},
        ]


def _normalize_open_ended_error_enum(definition: dict[str, Any]) -> None:
    variants = definition.pop("oneOf", definition.get("anyOf", []))
    definition["anyOf"] = [
        variant for variant in variants if "enum" in variant or "properties" in variant
    ]
    object_fallback = {"type": "object", "additionalProperties": {}}
    if object_fallback not in definition["anyOf"]:
        definition["anyOf"].append(object_fallback)


def _legacy_goal_contract() -> tuple[dict[str, Any], dict[str, str]]:
    """Load the SDK-only contract for the explicitly supported older runtime."""
    path = _LEGACY_GOALS
    contract = _read_generation_json(path)
    if contract.get("schema_version") != 1 or contract.get("runtime_version") != "0.149.0":
        raise RuntimeError(f"Unsupported legacy Goal contract: {path}")
    definitions = contract.get("definitions")
    notifications = contract.get("notifications")
    if not isinstance(definitions, dict) or not definitions or not isinstance(notifications, dict):
        raise RuntimeError(f"Invalid legacy Goal contract: {path}")
    if notifications.keys() != {"thread/goal/cleared", "thread/goal/updated"}:
        raise RuntimeError(f"Legacy Goal contract must retain both notification methods: {path}")
    if any(
        not name.startswith("ThreadGoal") or not isinstance(value, dict)
        for name, value in definitions.items()
    ):
        raise RuntimeError("Legacy Goal definitions must remain scoped to ThreadGoal models")

    allowed_refs = {f"#/definitions/{name}" for name in (*definitions, "RequestId")}

    def require_refs(schema: dict[str, Any]) -> None:
        ref = schema.get("$ref")
        if ref is not None and (not isinstance(ref, str) or ref not in allowed_refs):
            raise RuntimeError(f"Unsupported legacy Goal schema reference: {ref}")
        for child in _schema_children(schema):
            require_refs(child)

    for definition in definitions.values():
        require_refs(definition)
    for method, model in notifications.items():
        if not method.startswith("thread/goal/") or model not in definitions:
            raise RuntimeError(f"Invalid legacy Goal notification: {method}")
    return definitions, notifications


def _merge_legacy_goal_definitions(schema: dict[str, Any]) -> None:
    """Retain Python models, never re-register retired current-server methods."""
    definitions = schema.get("definitions")
    if not isinstance(definitions, dict):
        raise RuntimeError("Schema bundle is missing definitions")
    legacy, _ = _legacy_goal_contract()
    collisions = sorted(definitions.keys() & legacy.keys())
    if collisions:
        raise RuntimeError(
            "Current schema collides with the versioned legacy Goal contract; "
            "reconcile compatibility before generation: " + ", ".join(collisions)
        )
    # Standalone definitions preserve public helper types. Deliberately leave
    # ClientRequest/ServerNotification unions and Rust schema files untouched.
    definitions.update(legacy)


def _notification_method(variant: dict[str, Any]) -> str | None:
    properties = variant.get("properties")
    return _string_literal(properties.get("method")) if isinstance(properties, dict) else None


def _notification_variants_by_method(
    variants: list[Any],
) -> dict[str, dict[str, Any]]:
    by_method: dict[str, dict[str, Any]] = {}
    for variant in variants:
        if not isinstance(variant, dict) or (method := _notification_method(variant)) is None:
            continue
        if method in by_method:
            if by_method[method] != variant:
                raise RuntimeError(f"Conflicting server notification variants for method {method!r}")
            # Identical branches also make oneOf reject this method's payload.
            raise RuntimeError(f"Duplicate server notification variant for method {method!r}")
        by_method[method] = variant
    return by_method


def _retain_experimental_notifications(
    notifications: dict[str, Any], definitions: dict[str, Any]
) -> set[str]:
    """Keep SDK-supported negotiated notifications out of the stable Rust export."""
    path = _EXPERIMENTAL_NOTIFICATIONS
    contract = _read_generation_json(path)
    variants = notifications["oneOf"]
    by_method = _notification_variants_by_method(variants)
    retained_methods: set[str] = set()
    retained_payloads: set[str] = set()
    insert_before: dict[str, list[dict[str, Any]]] = {}
    for anchor, additions in contract["insert_before"].items():
        for variant in additions:
            method = _notification_method(variant)
            ref = variant["properties"]["params"]["$ref"]
            name = ref.removeprefix("#/definitions/")
            if method is None or method in retained_methods:
                raise RuntimeError(
                    f"Invalid retained experimental notification in {path}: {method}"
                )
            retained_methods.add(method)
            if method in by_method:
                # Keep current shapes from explicit experimental input or graduated methods.
                current_ref = by_method[method]["properties"]["params"].get("$ref")
                if current_ref != ref or name not in definitions:
                    raise RuntimeError(f"Changed payload for retained notification: {method}")
                continue
            if name not in retained_payloads:
                if name in definitions:
                    raise RuntimeError(f"Retained experimental notification payload collides: {name}")
                definitions[name] = contract["definitions"][name]
                retained_payloads.add(name)
            insert_before.setdefault(anchor, []).append(variant)

    if missing_anchors := insert_before.keys() - by_method.keys():
        raise RuntimeError(
            "Missing insertion anchors for retained experimental notifications: "
            + ", ".join(sorted(missing_anchors))
        )
    merged = []
    for variant in variants:
        if isinstance(variant, dict) and (method := _notification_method(variant)) is not None:
            merged.extend(insert_before.pop(method, ()))
        merged.append(variant)
    notifications["oneOf"] = merged
    return retained_methods


def _preserve_inline_scalar_titles(schema: Any) -> None:
    """Keep titled scalar fields inline while retaining their Pydantic field titles."""
    if isinstance(schema, list):
        for item in schema:
            _preserve_inline_scalar_titles(item)
        return
    if not isinstance(schema, dict):
        return

    scalar_types = ("string", "number", "integer", "boolean", "null")
    properties = schema.get("properties")
    if isinstance(properties, dict):
        for field in properties.values():
            if not isinstance(field, dict) or not isinstance(field.get("title"), str):
                continue
            variants = field.get("anyOf")
            scalar = (
                set(field) <= {"type", "enum", "const", "title", "description", "default"}
                and field.get("type") in scalar_types
                and len(field.get("enum", ())) <= 1
            )
            scalar_union = (
                set(field) <= {"anyOf", "title", "description", "default"}
                and isinstance(variants, list)
                and bool(variants)
                and all(
                    isinstance(item, dict)
                    and set(item) == {"type"}
                    and item["type"] in scalar_types
                    for item in variants
                )
            )
            if scalar or scalar_union:
                # Modern codegen turns a schema title into a separate RootModel.
                # Feed it back as field metadata instead of changing the value type.
                field["x-title"] = field.pop("title")

    # Keep named object variants while leaving single-literal union branches inline.
    for key in ("oneOf", "anyOf"):
        variants = schema.get(key)
        if isinstance(variants, list):
            for variant in variants:
                if (
                    isinstance(variant, dict)
                    and set(variant) <= {"type", "title", "description", "enum"}
                    and variant.get("type") in scalar_types
                    and len(variant.get("enum", ())) == 1
                ):
                    variant.pop("title", None)

    for child in _schema_children(schema):
        _preserve_inline_scalar_titles(child)


def _preserve_schema_assertion_field_types(definitions: dict[str, Any]) -> None:
    """Keep SDK types for properties whose wire schemas add assertion-only conjuncts."""
    fields_by_type = {
        "CapabilityRootLocation": ("path",),
        "ConfigWriteResponse": ("filePath",),
        "HookCompletedRunSummary": ("sourcePath",),
        "HookMetadata": ("sourcePath",),
        "HookRunSummary": ("sourcePath",),
        "InitializeResponse": ("codexHome",),
        "ProjectRoot": ("path",),
        "ServerPackageLayout": ("packageDir", "binDir", "resourcesDir", "pathDir"),
        "ServerRuntimeInfo": ("executablePath", "expectedLocalBinaryPath"),
        "SkillInterface": ("iconLarge", "iconSmall"),
        "SkillMetadata": ("path",),
        "ThreadBackgroundTerminal": ("cwd",),
        "ThreadForkParams": ("runtimeWorkspaceRoots",),
        "ThreadListResponse": ("data",),
        "ThreadMetadataUpdateResponse": ("thread",),
        "ThreadResumeParams": ("runtimeWorkspaceRoots",),
        "ThreadSearchResponse": ("data",),
        "ThreadSearchResult": ("thread",),
        "ThreadStartedNotification": ("thread",),
        "ThreadStartParams": ("runtimeWorkspaceRoots",),
        "ThreadStartResponse": ("thread",),
        "ThreadUnarchiveResponse": ("thread",),
        "TurnStartParams": ("runtimeWorkspaceRoots",),
    }
    for name, fields in fields_by_type.items():
        definition = definitions.get(name, {})
        for model in (definition, *definition.get("oneOf", ())):
            properties = model.get("properties", {})
            if isinstance(model.get("allOf"), list):
                # Some output contracts attach a property-only conjunct at
                # the enclosing object rather than on the field itself.
                remaining = [
                    clause for clause in model["allOf"]
                    if not (
                        isinstance(clause, dict)
                        and set(clause) == {"properties"}
                        and isinstance(clause["properties"], dict)
                        and clause["properties"]
                        and clause["properties"].keys() <= properties.keys() & set(fields)
                        and all(
                            isinstance(assertion, dict)
                            and isinstance(assertion.get("pattern"), str)
                            for assertion in clause["properties"].values()
                        )
                    )
                ]
                if remaining:
                    model["allOf"] = remaining
                else:
                    model.pop("allOf")
            for field in fields:
                prop = properties.get(field, {})
                clauses = prop.get("allOf")
                if not isinstance(clauses, list) or len(clauses) != 2:
                    continue
                base, assertion = clauses
                if not isinstance(base, dict) or not isinstance(assertion, dict):
                    continue
                if ("pattern" not in assertion
                        and not assertion.keys() <= {"items", "properties", "anyOf"}):
                    continue
                # The runtime and published JSON Schema keep the assertions.
                # Python codegen does not project these intersections reliably:
                # it can invent wrappers or replace the base field with Any.
                properties[field] = {
                    **{key: value for key, value in prop.items() if key != "allOf"},
                    **base,
                }


def _preserve_patterned_url_strings(definitions: dict[str, Any]) -> None:
    """Use constrained strings where URL annotations would drop wire patterns."""
    for name, fields in (
        ("LoginAccountResponse", {"authUrl", "verificationUrl"}),
        ("PluginSource", {"registry"}),
    ):
        for variant in definitions.get(name, {}).get("oneOf", ()):
            for field, schema in variant.get("properties", {}).items():
                if field in fields and schema.get("format") == "uri" and schema.get("pattern"):
                    # Pydantic AnyUrl does not apply pattern, and SDK callers
                    # expect the original wire string, not an AnyUrl instance.
                    schema.pop("format")


def _retain_experimental_output_fields(definitions: dict[str, Any]) -> None:
    """Decode experimental output from peers while still accepting stable/older frames."""
    output_fields = _read_generation_json(_EXPERIMENTAL_OUTPUT_FIELDS)
    for name, fields in output_fields.items():
        properties = definitions[name]["properties"]
        for key, shape in fields.items():
            if key in properties and properties[key] != shape:
                raise RuntimeError(f"Reconcile the experimental output schema for {name}.{key}")
            properties.setdefault(key, shape)


def _retain_compatible_request_variants(definitions: dict[str, Any]) -> None:
    """Keep negotiated requests available without widening the stable server export."""
    for name, variants in _read_generation_json(_EXPERIMENTAL_REQUEST_VARIANTS).items():
        current = definitions[name]["oneOf"]
        existing = {_string_literal(variant["properties"]["type"]) for variant in current}
        current.extend(v for v in variants if _string_literal(v["properties"]["type"]) not in existing)


def _retain_legacy_directory_response(definitions: dict[str, Any]) -> None:
    """Accept both current pages and successful full listings from older runtimes."""
    response = definitions["FsReadDirectoryResponse"]
    properties = response["properties"]
    entries = properties["entries"]
    entries["maxItems"] = max(entries["maxItems"], 10_000)
    entries["description"] = "Direct child entries in the current page or legacy full listing."
    pagination = properties["pagination"]
    if "pagination" in response["required"]:
        response["required"].remove("pagination")
        pagination["anyOf"] = [pagination.pop("allOf")[0], {"type": "null"}]
    pagination["description"] = "Continuation metadata when available; absent on legacy full listings."


def _normalized_schema_bundle_text(schema_dir: Path) -> str:
    """Normalize the schema bundle before feeding it to the Python type generator."""
    schema = _read_generation_json(schema_bundle_path(schema_dir))
    _merge_legacy_goal_definitions(schema)
    definitions = schema["definitions"]
    _retain_experimental_output_fields(definitions)
    _retain_compatible_request_variants(definitions)
    _retain_legacy_directory_response(definitions)
    _preserve_patterned_url_strings(definitions)
    _retain_experimental_notifications(definitions["ServerNotification"], definitions)
    _preserve_schema_assertion_field_types(definitions)
    _make_chatgpt_account_email_nullable(schema)
    # Older app servers can omit the nullable project ID.
    for model_name in ("Thread", "ThreadProjectUpdatedNotification"):
        model = definitions.get(model_name, {})
        project = model.get("properties", {}).get("projectId", {})
        required = model.get("required", [])
        if project.get("type") == ["string", "null"] and "projectId" in required:
            required.remove("projectId")
    _normalize_nullable_typed_maps(schema)
    for name, definition in definitions.items():
        if isinstance(definition, dict):
            if name == "CodexErrorInfo":
                _normalize_open_ended_error_enum(definition)
            _flatten_string_enum_one_of(definition)
    # Normalize the schema into something datamodel-code-generator can map to
    # stable class names instead of anonymous numbered helpers.
    _annotate_schema(schema)
    _preserve_inline_scalar_titles(schema)
    return json.dumps(schema, indent=2, sort_keys=True) + "\n"


def generate_v2_all(schema_dir: Path) -> None:
    """Regenerate the Pydantic v2 protocol model module from runtime schemas."""
    out_path = sdk_root() / "src" / "openai_codex" / "generated" / "v2_all.py"
    out_dir = out_path.parent
    old_package_dir = out_dir / "v2_all"
    if old_package_dir.exists():
        shutil.rmtree(old_package_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        normalized_bundle = Path(td) / schema_bundle_path(schema_dir).name
        normalized_bundle.write_text(_normalized_schema_bundle_text(schema_dir), encoding="utf-8")
        run_python_module(
            "datamodel_code_generator",
            [
                "--input",
                str(normalized_bundle),
                "--input-file-type",
                "jsonschema",
                "--output",
                str(out_path),
                "--output-model-type",
                "pydantic_v2.BaseModel",
                "--target-python-version",
                "3.11",
                "--no-use-specialized-enum",
                "--use-standard-collections",
                "--enum-field-as-literal",
                "one",
                "--field-constraints",
                "--use-default-kwarg",
                "--snake-case-field",
                "--allow-population-by-field-name",
                # Preserve titles for generated model names and inline field metadata.
                "--use-title-as-name",
                "--field-extra-keys-without-x-prefix",
                "x-title",
                "--use-annotated",
                "--use-union-operator",
                "--disable-timestamp",
                # Keep the generated file formatted deterministically so the
                # checked-in artifact only changes when the schema does.
                "--formatters",
                "ruff-format",
            ],
            cwd=sdk_root(),
        )
    _require_nullable_chatgpt_account_email(out_path)
    _preserve_retained_wire_contracts(out_path)
    _preserve_open_error_enum(out_path, schema_dir)
    _discriminate_thread_items(out_path)
    _normalize_generated_timestamps(out_path)
    _preserve_numeric_timing_map_values(out_path)
    _validate_generated_defaults(out_path)


def _preserve_numeric_timing_map_values(out_path: Path) -> None:
    """Keep native int map values with the generated nonnegative constraint."""
    source = out_path.read_text(encoding="utf-8")
    tree = ast.parse(source)
    # Accept only the known native integer bounds; retain whichever wire
    # constraint the schema emitted instead of dropping the u64 maximum.
    accepted = {
        ast.dump(ast.parse(annotation, mode="eval").body)
        for annotation in (
            "Annotated[int, Field(ge=0)]",
            "Annotated[int, Field(ge=0, le=18446744073709551615)]",
        )
    }
    for name in (
        "ExclusiveNsAdditionalProperty",
        "UnionsNsAdditionalProperty",
        "SetupPhaseNsAdditionalProperty",
    ):
        annotation = f"dict[str, {name}]"
        if annotation not in source:
            continue
        alias = next(
            (
                node
                for node in tree.body
                if isinstance(node, ast.Assign)
                and len(node.targets) == 1
                and isinstance(node.targets[0], ast.Name)
                and node.targets[0].id == name
            ),
            None,
        )
        if (
            alias is None
            or not isinstance(alias.value, ast.Call)
            or not isinstance(alias.value.func, ast.Name)
            or alias.value.func.id != "TypeAliasType"
            or len(alias.value.args) != 2
            or ast.dump(alias.value.args[1]) not in accepted
        ):
            raise RuntimeError(f"Unexpected generated timing map value: {name}")
        source = source.replace(annotation, f"dict[str, {ast.unparse(alias.value.args[1])}]")
    out_path.write_text(source, encoding="utf-8")


def _validate_generated_defaults(out_path: Path) -> None:
    """Validate JSON defaults that stand in for generated models or enums."""
    source = out_path.read_text(encoding="utf-8")
    tree = ast.parse(source)
    classes = {node.name: node for node in tree.body if isinstance(node, ast.ClassDef)}
    scalar_wrappers = {name for name, node in classes.items()
                       if any(isinstance(base, ast.Name) and base.id == "Enum"
                              or isinstance(base, ast.Subscript)
                              and isinstance(base.value, ast.Name) and base.value.id == "RootModel"
                              and isinstance(base.slice, ast.Subscript)
                              and isinstance(base.slice.value, ast.Name) and base.slice.value.id == "Literal"
                              for base in node.bases)}
    models = {name for name, node in classes.items()
              if any(isinstance(base, ast.Name) and base.id == "BaseModel" for base in node.bases)}
    offsets = [0]
    for line in source.splitlines(keepends=True):
        offsets.append(offsets[-1] + len(line.encode("utf-8")))
    raw = source.encode("utf-8")
    edits = []

    def span(node: ast.AST) -> tuple[int, int]:
        return (offsets[node.lineno - 1] + node.col_offset,
                offsets[node.end_lineno - 1] + node.end_col_offset)

    needs_wire_defaults = False
    for node in classes.values():
        if node.name not in models:
            continue
        wire_defaults = False
        for field in node.body:
            if not isinstance(field, ast.AnnAssign) or field.value is None:
                continue
            try:
                value = ast.literal_eval(field.value)
            except (ValueError, TypeError):
                continue
            hint = field.annotation
            if (isinstance(hint, ast.Subscript)
                    and isinstance(hint.value, ast.Name) and hint.value.id == "Annotated"):
                hint = hint.slice.elts[0]
            names = {item.id for item in ast.walk(hint) if isinstance(item, ast.Name)}
            typed_mapping = isinstance(value, dict) and bool(names & models)
            typed_enum = (isinstance(value, str)
                          or isinstance(value, list) and all(isinstance(item, str) for item in value))
            if not typed_mapping and not (typed_enum and names & scalar_wrappers):
                continue
            metadata = field.annotation
            extra = None
            if metadata is not hint:
                extra = next((part for part in metadata.slice.elts[1:]
                              if isinstance(part, ast.Call) and isinstance(part.func, ast.Name)
                              and part.func.id == "Field" and not part.args and part.keywords), None)
            if extra is None:
                start, end = span(metadata)
                edits.append((start, end, b"Annotated[" + raw[start:end] + b", Field(validate_default=True)]"))
            else:
                validation = next(
                    (keyword for keyword in extra.keywords if keyword.arg == "validate_default"),
                    None,
                )
                if validation is not None:
                    value = validation.value
                    if not isinstance(value, ast.Constant) or value.value is not True:
                        start, end = span(value)
                        edits.append((start, end, b"True"))
                else:
                    first = extra.keywords[0]
                    start, _ = span(first)
                    separator = (b"\n" + b" " * first.col_offset
                                 if first.lineno != extra.lineno else b" ")
                    edits.append((start, start, b"validate_default=True," + separator))
            wire_defaults = True
        if wire_defaults:
            needs_wire_defaults = True
            base = next(base for base in node.bases if isinstance(base, ast.Name) and base.id == "BaseModel")
            start, end = span(base)
            edits.append((start, end, b"_WireDefaultModel"))
    if not edits:
        return
    if needs_wire_defaults:
        first_class = min(node.lineno for node in classes.values())
        start = offsets[first_class - 1]
        edits.append((start, start, b"from .._wire_defaults import WireDefaultModel as _WireDefaultModel\n\n\n"))
    for start, end, value in sorted(edits, reverse=True):
        raw = raw[:start] + value + raw[end:]
    out_path.write_bytes(raw)


def _generated_class(tree: ast.Module, name: str, *, optional: bool = False) -> ast.ClassDef | None:
    matches = [node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == name]
    if not matches and optional:
        return None
    if len(matches) != 1:
        raise RuntimeError(f"Expected one generated class {name}")
    return matches[0]


def _generated_field(model: ast.ClassDef, name: str) -> ast.AnnAssign:
    matches = [
        node for node in model.body
        if isinstance(node, ast.AnnAssign)
        and isinstance(node.target, ast.Name)
        and node.target.id == name
    ]
    if len(matches) != 1:
        raise RuntimeError(f"Expected one generated field {model.name}.{name}")
    return matches[0]


def _same_expression(node: ast.AST | None, expression: str) -> bool:
    return node is not None and ast.dump(node) == ast.dump(ast.parse(expression, mode="eval").body)


def _annotation_parts(node: ast.expr, name: str) -> tuple[ast.expr, ...]:
    if not isinstance(node, ast.Subscript) or not _same_expression(node.value, name):
        return ()
    return tuple(node.slice.elts) if isinstance(node.slice, ast.Tuple) else (node.slice,)


def _apply_generated_edits(source: str, edits: list[tuple[ast.AST, str, str]]) -> str:
    """Splice only the selected AST spans, using the parser's UTF-8 offsets."""
    raw = source.encode("utf-8")
    offsets = [0, *(match.end() for match in re.finditer(b"\n", raw))]
    spans = []
    for node, operation, replacement in edits:
        start = offsets[node.lineno - 1] + node.col_offset
        end = offsets[node.end_lineno - 1] + node.end_col_offset
        if operation == "before":
            end = start
        elif operation == "after":
            start = end
        elif operation == "after_line":
            line_end = raw.find(b"\n", end)
            start = end = len(raw) if line_end < 0 else line_end
        spans.append((start, end, replacement.encode("utf-8")))

    for start, end, replacement_bytes in sorted(spans, reverse=True):
        raw = raw[:start] + replacement_bytes + raw[end:]
    return raw.decode("utf-8")


def _add_pydantic_import(tree: ast.Module, name: str) -> list[tuple[ast.AST, str, str]]:
    imports = [
        node for node in tree.body
        if isinstance(node, ast.ImportFrom) and node.level == 0 and node.module == "pydantic"
    ]
    if any(alias.name == name and alias.asname in {None, name}
           for node in imports for alias in node.names):
        return []
    for node in imports:
        if all(alias.name != "*" for alias in node.names):
            return [(node.names[0], "before", f"{name}, ")]
    raise RuntimeError(f"Could not add generated Pydantic import: {name}")


def _discriminate_thread_items(out_path: Path) -> None:
    """Dispatch the protocol's tagged items without changing their wire literals."""
    # The pinned codegen rewrites inline-variant literals when given a schema
    # discriminator. Annotate its completed union instead, preserving every model.
    content = out_path.read_text(encoding="utf-8")
    model = _generated_class(ast.parse(content), "ThreadItem")
    assert model is not None
    field = _generated_field(model, "root")
    parts = _annotation_parts(field.annotation, "Annotated")
    union = parts[0] if parts else field.annotation
    bases = _annotation_parts(model.bases[0], "RootModel") if len(model.bases) == 1 else ()
    if (
        field.value is not None
        or not isinstance(union, ast.BinOp)
        or not isinstance(union.op, ast.BitOr)
        or len(bases) != 1
        or ast.dump(bases[0]) != ast.dump(union)
    ):
        raise RuntimeError("Unexpected generated ThreadItem.root union")
    if parts:
        if len(parts) == 2 and _same_expression(parts[1], 'Field(discriminator="type")'):
            return
        raise RuntimeError("Unexpected generated ThreadItem.root discriminator")

    field_source = ast.get_source_segment(content, field)
    if field_source is None:
        raise RuntimeError("Could not locate generated ThreadItem.root source")
    multiline = re.fullmatch(r"root: \((\n.*)\n    \)", field_source, flags=re.DOTALL)
    if multiline is not None:
        replacement = (
            "root: Annotated[" + multiline[1].rstrip()
            + ',\n        Field(discriminator="type"),\n    ]'
        )
    elif "\n" not in field_source:
        union_source = ast.get_source_segment(content, union)
        replacement = f'root: Annotated[{union_source}, Field(discriminator="type")]'
    else:
        raise RuntimeError("Unexpected generated ThreadItem.root layout")
    out_path.write_text(
        _apply_generated_edits(content, [(field, "replace", replacement)]), encoding="utf-8"
    )


def _preserve_open_error_enum(out_path: Path, schema_dir: Path) -> None:
    """Keep known error constants while accepting newer-server error strings."""
    source = out_path.read_text(encoding="utf-8")
    tree = ast.parse(source)
    enum = _generated_class(tree, "CodexErrorInfoValue")
    assert enum is not None
    if len(enum.bases) != 1 or not _same_expression(enum.bases[0], "Enum"):
        raise RuntimeError("Unexpected generated CodexErrorInfoValue enum")
    missing_method = """

    @classmethod
    def _missing_(cls, value: object) -> CodexErrorInfoValue | None:
        if not isinstance(value, str):
            return None
        member = str.__new__(cls, value)
        member._name_ = value
        member._value_ = value
        return member"""
    definition = _read_generation_json(schema_bundle_path(schema_dir))["definitions"][
        "CodexErrorInfo"
    ]
    variants = definition.get("anyOf", definition.get("oneOf", []))
    unit_tags = []
    models = []
    for variant in variants:
        unit_tags.extend(variant.get("enum", []))
        properties = variant.get("properties", {})
        if len(properties) == 1:
            model = variant["title"]
            if not model.isidentifier():
                raise RuntimeError("Invalid CodexErrorInfo model name")
            models.append((next(iter(properties)), model))
    model_map = "\n".join(f"            {tag!r}: {model}," for tag, model in models)
    validator = f"""

    @model_validator(mode="before")
    @classmethod
    def _validate_known_variant(cls, value: Any) -> Any:
        known_models = {{
{model_map}
        }}
        if isinstance(value, dict):
            if len(value) != 1:
                raise ValueError("expected a single externally tagged error variant")
            for tag, model in known_models.items():
                if tag in value:
                    return model.model_validate(value)
            if any(tag in value for tag in {tuple(unit_tags)!r}):
                raise ValueError("invalid payload for known error variant")
        elif isinstance(value, str) and value in known_models:
            raise ValueError("invalid payload for known error variant")
        return value
"""
    error = _generated_class(tree, "CodexErrorInfo")
    assert error is not None
    edits = [
        (enum.bases[0], "replace", "str, Enum"),
        (enum, "after_line", missing_method),
        (error, "after_line", validator.rstrip("\n")),
        *_add_pydantic_import(tree, "model_validator"),
    ]
    out_path.write_text(_apply_generated_edits(source, edits), encoding="utf-8")


def _retained_image_result_edit(tree: ast.Module) -> list[tuple[ast.AST, str, str]]:
    model = _generated_class(tree, "ImageGenerationThreadItem")
    assert model is not None
    field = _generated_field(model, "result")
    parts = _annotation_parts(field.annotation, "Annotated")
    value_type = parts[0] if parts else field.annotation
    if any(
        _same_expression(value_type, expression)
        for expression in ("str | None", "None | str", "Result | None", "None | Result")
    ) and (field.value is None or _same_expression(field.value, "None")):
        return []
    if _same_expression(field.annotation, "str") and field.value is None:
        return [(field.annotation, "replace", "str | None")]
    raise RuntimeError("Unexpected generated ImageGenerationThreadItem.result shape")


def _retained_timing_alias_edits(source: str, tree: ast.Module) -> list[tuple[ast.AST, str, str]]:
    timing = _generated_class(tree, "TurnTimingCounters", optional=True)
    if timing is None:
        return []
    canonical = "continuationAfterTruncationCount"
    legacy = "truncationInducedContinuationCount"
    choices = f'AliasChoices("{canonical}", "{legacy}")'
    edits = []
    for field in timing.body:
        if not (isinstance(field, ast.AnnAssign)
                and isinstance(field.target, ast.Name)
                and field.target.id == "continuation_after_truncation_count"):
            continue
        field_metadata = _annotation_parts(field.annotation, "Annotated")[1:]
        if field.value is not None:
            field_metadata += (field.value,)
        for part in field_metadata:
            if not isinstance(part, ast.Call) or not _same_expression(part.func, "Field"):
                continue
            alias = next((kw for kw in part.keywords if kw.arg == "alias"), None)
            if alias is None or not _same_expression(alias.value, repr(canonical)):
                continue
            validation = next((kw for kw in part.keywords if kw.arg == "validation_alias"), None)
            if validation is None:
                line = source.split("\n")[alias.lineno - 1]
                if not line.encode("utf-8")[:alias.col_offset].strip():
                    indent = " " * alias.col_offset
                    addition = (
                        f",\n{indent}validation_alias=AliasChoices(\n"
                        f'    {indent}"{canonical}",\n    {indent}"{legacy}",\n{indent})'
                    )
                else:
                    addition = f", validation_alias={choices}"
                edits.append((alias, "after", addition))
            elif not _same_expression(validation.value, choices):
                raise RuntimeError("Unexpected generated TurnTimingCounters continuation alias")
            return [*edits, *_add_pydantic_import(tree, "AliasChoices")]
    return []


def _preserve_retained_wire_contracts(out_path: Path) -> None:
    """Keep runtime nullability and historical wire compatibility across regeneration."""
    content = out_path.read_text(encoding="utf-8")
    tree = ast.parse(content)
    edits = [*_retained_image_result_edit(tree), *_retained_timing_alias_edits(content, tree)]
    # Rust's canonical schema is now a string. Preserve the previous Python
    # helper classes and their branch order without publishing the old wire
    # shape as the current app-server JSON Schema.
    thread_source = _generated_class(tree, "ThreadSource")
    assert thread_source is not None
    if (
        thread_source.decorator_list
        or len(thread_source.bases) != 1
        or not any(
            _same_expression(thread_source.bases[0], shape)
            for shape in (
                "RootModel[str]",
                "RootModel[ThreadSourceValue | FeatureThreadSource]",
                "RootModel[ThreadSourceValue | FeatureThreadSource | str]",
            )
        )
    ):
        raise RuntimeError("Unsupported generated ThreadSource wire model")
    helpers = ""
    source_values = _generated_class(tree, "ThreadSourceValue", optional=True)
    if source_values is None:
        helpers += """class ThreadSourceValue(Enum):
    user = "User"
    subagent = "Subagent"
    memory_consolidation = "MemoryConsolidation"


"""
    feature_source = _generated_class(tree, "FeatureThreadSource", optional=True)
    if feature_source is None:
        helpers += """class FeatureThreadSource(BaseModel):
    model_config = ConfigDict(
        extra="forbid",
        populate_by_name=True,
    )
    feature: Annotated[str, Field(alias="Feature")]


"""
    compatible_source = """class ThreadSource(RootModel[ThreadSourceValue | FeatureThreadSource | str]):
    model_config = ConfigDict(
        populate_by_name=True,
    )
    # Current protocol uses a string; retain the legacy enum/object wire forms.
    root: Annotated[
        ThreadSourceValue | FeatureThreadSource | str, Field(union_mode="left_to_right")
    ]
"""
    edits.append((thread_source, "replace", helpers + compatible_source.rstrip("\n")))
    out_path.write_text(_apply_generated_edits(content, edits), encoding="utf-8")


def _require_nullable_chatgpt_account_email(out_path: Path) -> None:
    """Preserve required-but-nullable email semantics in the generated SDK model."""
    source = out_path.read_text(encoding="utf-8")
    model = _generated_class(ast.parse(source), "ChatgptAccount")
    assert model is not None
    field = _generated_field(model, "email")
    if not _same_expression(field.annotation, "str | None"):
        raise RuntimeError("Unexpected generated ChatgptAccount.email annotation")
    if field.value is None:
        return
    if not _same_expression(field.value, "None"):
        raise RuntimeError("Unexpected generated ChatgptAccount.email default")
    out_path.write_text(
        _apply_generated_edits(source, [(field, "replace", "email: str | None")]), encoding="utf-8"
    )


def _generated_classes(tree: ast.Module) -> set[str]:
    return {node.name for node in tree.body if isinstance(node, ast.ClassDef)}


def _generated_assignments(tree: ast.Module) -> set[str]:
    names: set[str] = set()
    for node in tree.body:
        if isinstance(node, ast.Assign):
            targets = node.targets
        elif isinstance(node, ast.AnnAssign) and node.value is not None:
            targets = [node.target]
        else:
            continue
        names.update(target.id for target in targets if isinstance(target, ast.Name))
    return names


def _notification_specs(
    server_notifications: dict[str, Any], retained_methods: set[str]
) -> list[tuple[str, str]]:
    """Map each server notification method to its generated payload model class."""
    variants = server_notifications.get("oneOf", [])
    by_method = _notification_variants_by_method(variants)
    generated = sdk_root() / "src" / "openai_codex" / "generated" / "v2_all.py"
    tree = ast.parse(generated.read_text(encoding="utf-8"))
    classes = _generated_classes(tree)
    declarations = classes | _generated_assignments(tree)

    _, legacy_notifications = _legacy_goal_contract()
    current_methods = set(by_method)
    for variant in variants:
        # Preserve collision detection for the non-singleton enum case, which
        # has no single dispatch method and is not entered in the registry.
        if not isinstance(variant, dict) or _notification_method(variant) is not None:
            continue
        props = variant.get("properties")
        if isinstance(props, dict):
            current_methods.update(_enum_literals(props.get("method")) or ())
    if collisions := current_methods & legacy_notifications.keys():
        raise RuntimeError(
            "Current notification methods collide with the legacy Goal contract: "
            + ", ".join(sorted(collisions))
        )

    specs: list[tuple[str, str]] = []
    for method, variant in by_method.items():
        params = variant["properties"].get("params")
        ref = params.get("$ref") if isinstance(params, dict) else None
        if not isinstance(ref, str) or not ref.startswith("#/definitions/"):
            continue
        class_name = ref.removeprefix("#/definitions/")
        if class_name in declarations:
            specs.append((method, class_name))

    if missing := retained_methods - {method for method, _ in specs}:
        raise RuntimeError(
            "Missing generated experimental notification payloads: " + ", ".join(sorted(missing))
        )
    for method, class_name in legacy_notifications.items():
        if class_name not in classes:
            raise RuntimeError(f"Missing generated legacy Goal payload for {method}: {class_name}")
        specs.append((method, class_name))
    return sorted(specs)


def _notification_turn_id_specs(
    server_notifications: dict[str, Any],
    specs: list[tuple[str, str]],
) -> tuple[list[str], list[str]]:
    """Classify notification payloads by where their turn id is carried."""
    _merge_legacy_goal_definitions(server_notifications)
    definitions = server_notifications.get("definitions", {})
    if not isinstance(definitions, dict):
        return ([], [])

    def references_turn(schema: object) -> bool:
        if not isinstance(schema, dict):
            return False
        if schema.get("$ref") == "#/definitions/Turn":
            return True
        # A described or narrowed Turn is wrapped in allOf so that Draft 7
        # does not ignore sibling assertions next to a direct reference.
        conjuncts = schema.get("allOf")
        return isinstance(conjuncts, list) and any(references_turn(part) for part in conjuncts)

    direct: list[str] = []
    nested: list[str] = []
    for _, class_name in specs:
        definition = definitions.get(class_name)
        if not isinstance(definition, dict):
            continue
        props = definition.get("properties", {})
        if not isinstance(props, dict):
            continue
        if "turnId" in props:
            direct.append(class_name)
            continue
        if references_turn(props.get("turn")):
            nested.append(class_name)

    return (sorted(set(direct)), sorted(set(nested)))


def _type_tuple_source(class_names: list[str]) -> str:
    """Render a generated tuple literal for notification payload classes."""
    if not class_names:
        return "()"
    if len(class_names) == 1:
        return f"({class_names[0]},)"
    return "(\n" + "".join(f"    {class_name},\n" for class_name in class_names) + ")"


def generate_notification_registry(schema_dir: Path) -> None:
    """Regenerate notification dispatch metadata from the runtime notification schema."""
    out = sdk_root() / "src" / "openai_codex" / "generated" / "notification_registry.py"
    server_notifications = _read_generation_json(schema_dir / "ServerNotification.json")
    retained_methods = _retain_experimental_notifications(
        server_notifications, server_notifications["definitions"]
    )
    specs = _notification_specs(server_notifications, retained_methods)
    class_names = sorted({class_name for _, class_name in specs})
    direct_turn_id_types, nested_turn_types = _notification_turn_id_specs(server_notifications, specs)

    lines = [
        "# Auto-generated by scripts/update_sdk_artifacts.py",
        "# DO NOT EDIT MANUALLY.",
        "",
        "from __future__ import annotations",
        "",
        "from typing import TypeAlias",
        "",
        "from pydantic import BaseModel",
        "",
    ]

    for class_name in class_names:
        lines.append(f"from .v2_all import {class_name}")
    lines.extend(
        [
            "",
            "GeneratedNotificationPayload: TypeAlias = (",
            *(
                f"    {class_name}" if index == 0 else f"    | {class_name}"
                for index, class_name in enumerate(class_names)
            ),
            ")",
        ]
    )
    lines.extend(
        [
            "",
            "NOTIFICATION_MODELS: dict[str, type[BaseModel]] = {",
        ]
    )
    for method, class_name in specs:
        lines.append(f'    "{method}": {class_name},')
    lines.extend(
        [
            "}",
            "",
            "DIRECT_TURN_ID_NOTIFICATION_TYPES: tuple[type[BaseModel], ...] = "
            f"{_type_tuple_source(direct_turn_id_types)}",
            "",
            "NESTED_TURN_NOTIFICATION_TYPES: tuple[type[BaseModel], ...] = "
            f"{_type_tuple_source(nested_turn_types)}",
            "",
            "",
            "def notification_turn_id(payload: BaseModel) -> str | None:",
            '    """Return the turn id carried by generated notification payload metadata."""',
            "    if isinstance(payload, DIRECT_TURN_ID_NOTIFICATION_TYPES):",
            "        return payload.turn_id if isinstance(payload.turn_id, str) else None",
            "    if isinstance(payload, NESTED_TURN_NOTIFICATION_TYPES):",
            "        return payload.turn.id",
            "    return None",
            "",
        ]
    )

    out.write_text("\n".join(lines), encoding="utf-8")


def _normalize_generated_timestamps(root: Path) -> None:
    timestamp_re = re.compile(r"^#\s+timestamp:\s+.+$", flags=re.MULTILINE)
    py_files = [root] if root.is_file() else sorted(root.rglob("*.py"))
    for py_file in py_files:
        content = py_file.read_text(encoding="utf-8")
        normalized = timestamp_re.sub("#   timestamp: <normalized>", content)
        if normalized != content:
            py_file.write_text(normalized, encoding="utf-8")


FIELD_ANNOTATION_OVERRIDES: dict[str, str] = {
    # Keep public API typed without falling back to `Any`.
    "config": "JsonObject",
    "output_schema": "JsonObject",
}


@dataclass(slots=True)
class PublicFieldSpec:
    wire_name: str
    py_name: str
    annotation: str
    required: bool


def _annotation_to_source(annotation: Any) -> str:
    origin = get_origin(annotation)
    if origin is typing.Annotated:
        return _annotation_to_source(get_args(annotation)[0])
    if origin in (typing.Union, types.UnionType):
        parts: list[str] = []
        for arg in get_args(annotation):
            rendered = _annotation_to_source(arg)
            if rendered not in parts:
                parts.append(rendered)
        return " | ".join(parts)
    if origin is list:
        args = get_args(annotation)
        item = _annotation_to_source(args[0]) if args else "Any"
        return f"list[{item}]"
    if origin is dict:
        args = get_args(annotation)
        key = _annotation_to_source(args[0]) if args else "str"
        val = _annotation_to_source(args[1]) if len(args) > 1 else "Any"
        return f"dict[{key}, {val}]"
    if annotation is Any or annotation is typing.Any:
        return "Any"
    if annotation is None or annotation is type(None):
        return "None"
    if isinstance(annotation, type):
        return annotation.__name__
    return repr(annotation)


def _load_public_fields(
    module: types.ModuleType, class_name: str, *, exclude: set[str] | None = None
) -> list[PublicFieldSpec]:
    """Load generated model fields used to render the ergonomic public methods."""
    exclude = exclude or set()
    model = getattr(module, class_name)
    fields: list[PublicFieldSpec] = []
    for name, field in model.model_fields.items():
        if name in exclude:
            continue
        required = field.is_required()
        annotation = _annotation_to_source(field.annotation)
        override = FIELD_ANNOTATION_OVERRIDES.get(name)
        if override is not None:
            annotation = override if required else f"{override} | None"
        fields.append(
            PublicFieldSpec(
                wire_name=name,
                py_name=name,
                annotation=annotation,
                required=required,
            )
        )
    return fields


@contextmanager
def _load_generated_v2_all_module() -> Iterator[types.ModuleType]:
    """Load fresh models and their relative imports without executing the SDK init."""
    package_name = f"_openai_codex_artifacts_{uuid4().hex}"
    package_dir = sdk_root() / "src" / "openai_codex"
    try:
        for name, path in (
            (package_name, package_dir),
            (f"{package_name}.generated", package_dir / "generated"),
        ):
            package = types.ModuleType(name)
            package.__path__ = [str(path)]
            sys.modules[name] = package
        yield importlib.import_module(f"{package_name}.generated.v2_all")
    finally:
        for name in tuple(sys.modules):
            if name == package_name or name.startswith(f"{package_name}."):
                sys.modules.pop(name, None)


def _kw_signature_lines(
    fields: list[PublicFieldSpec], *, optional_defaults: dict[str, str] | None = None
) -> list[str]:
    optional_defaults = optional_defaults or {}
    lines: list[str] = []
    for field in fields:
        if field.wire_name == "service_tier":
            lines.append(f"        {field.py_name}: {field.annotation} | Unset = UNSET,")
            continue
        default = "" if field.required else f" = {optional_defaults.get(field.wire_name, 'None')}"
        lines.append(f"        {field.py_name}: {field.annotation}{default},")
    return lines


def _approval_mode_start_signature_lines() -> list[str]:
    """Return the approval mode kwarg for new threads."""
    return ["        approval_mode: ApprovalMode = ApprovalMode.deny_all,"]


def _approval_mode_override_signature_lines() -> list[str]:
    """Return the optional approval mode kwarg for override-style helpers."""
    return ["        approval_mode: ApprovalMode | None = None,"]


def _approval_mode_assignment_line(helper_name: str, *, indent: str = "        ") -> str:
    """Return the local mapping from public mode to app-server params."""
    return f"{indent}approval_policy = {helper_name}(approval_mode)"


def _approval_mode_model_arg_lines(*, indent: str = "            ") -> list[str]:
    """Return app-server approval params derived from ApprovalMode."""
    return [
        f"{indent}approval_policy=approval_policy,",
    ]


def _model_arg_lines(fields: list[PublicFieldSpec], *, indent: str = "            ") -> list[str]:
    lines: list[str] = []
    for field in fields:
        if field.wire_name == "service_tier":
            lines.append(
                f'{indent}**({{"service_tier": service_tier}} if service_tier is not UNSET else {{}}),'
            )
            continue
        lines.append(f"{indent}{field.wire_name}={field.py_name},")
    return lines


def _replace_generated_block(source: str, block_name: str, body: str) -> str:
    start_tag = f"    # BEGIN GENERATED: {block_name}"
    end_tag = f"    # END GENERATED: {block_name}"
    lines = io.StringIO(source).readlines()
    markers = [
        (token.start[0] - 1, token.string.rstrip())
        for token in tokenize.generate_tokens(io.StringIO(source).readline)
        if token.type == tokenize.COMMENT
        and token.string.startswith(("# BEGIN GENERATED:", "# END GENERATED:"))
    ]
    # Count misindented or inline duplicates, but accept only standalone,
    # correctly indented marker lines.
    starts = [index for index, tag in markers if tag == start_tag.strip()]
    ends = [index for index, tag in markers if tag == end_tag.strip()]
    if (
        len(starts) != 1
        or len(ends) != 1
        or lines[starts[0]].rstrip("\r\n") != start_tag
        or lines[ends[0]].rstrip("\r\n") != end_tag
        or starts[0] >= ends[0]
        or any(starts[0] < index < ends[0] for index, _ in markers)
    ):
        raise RuntimeError(f"Expected one ordered marker pair for generated block: {block_name}")
    start, end = starts[0], ends[0]
    newline = "\r\n" if lines[start].endswith("\r\n") else "\n"
    replacement = body.rstrip().replace("\n", newline)
    return "".join([*lines[: start + 1], replacement, newline, *lines[end:]])


def _render_codex_block(
    thread_start_fields: list[PublicFieldSpec],
    thread_list_fields: list[PublicFieldSpec],
    resume_fields: list[PublicFieldSpec],
    fork_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    def thread_start(",
        "        self,",
        "        *,",
        *_approval_mode_start_signature_lines(),
        *_kw_signature_lines(thread_start_fields),
        "    ) -> Thread:",
        '        """Create a new Codex conversation thread."""',
        _approval_mode_assignment_line("_approval_mode_settings"),
        "        params = ThreadStartParams(",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(thread_start_fields),
        "        )",
        "        started = self._client.thread_start(params)",
        "        return Thread(self._client, started.thread.id)",
        "",
        "    def thread_list(",
        "        self,",
        "        *,",
        *_kw_signature_lines(thread_list_fields),
        "    ) -> ThreadListResponse:",
        '        """List saved conversation threads."""',
        "        params = ThreadListParams(",
        *_model_arg_lines(thread_list_fields),
        "        )",
        "        return self._client.thread_list(params)",
        "",
        "    def thread_resume(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(resume_fields),
        "    ) -> Thread:",
        '        """Resume a thread and attach any requested page as ``initial_turns_page``."""',
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadResumeParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(resume_fields),
        "        )",
        "        # Default to a lightweight resume without overriding explicit caller choices.",
        "        # Keep the low-level API's full response and the nonexperimental default.",
        "        resume_params: ThreadResumeParams | JsonObject = params",
        "        if exclude_turns is None and self._client.config.experimental_api:",
        '            resume_params = {**_params_dict(params), "excludeTurns": True}',
        "        resumed = self._client.thread_resume(thread_id, resume_params)",
        "        return Thread(",
        "            self._client, resumed.thread.id, initial_turns_page=resumed.initial_turns_page",
        "        )",
        "",
        "    def thread_fork(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(fork_fields, optional_defaults={"exclude_turns": "True"}),
        "    ) -> Thread:",
        '        """Fork a thread without projecting turns by default. None omits the wire field."""',
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadForkParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(fork_fields),
        "        )",
        "        forked = self._client.thread_fork(thread_id, params)",
        "        return Thread(self._client, forked.thread.id)",
        "",
        "    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:",
        '        """Archive a stored conversation thread."""',
        "        return self._client.thread_archive(thread_id)",
        "",
        "    def thread_unarchive(self, thread_id: str) -> Thread:",
        '        """Restore an archived conversation thread."""',
        "        unarchived = self._client.thread_unarchive(thread_id)",
        "        return Thread(self._client, unarchived.thread.id)",
    ]
    return "\n".join(lines)


def _render_async_codex_block(
    thread_start_fields: list[PublicFieldSpec],
    thread_list_fields: list[PublicFieldSpec],
    resume_fields: list[PublicFieldSpec],
    fork_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    async def thread_start(",
        "        self,",
        "        *,",
        *_approval_mode_start_signature_lines(),
        *_kw_signature_lines(thread_start_fields),
        "    ) -> AsyncThread:",
        '        """Create a new Codex conversation thread."""',
        "        await self._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_settings"),
        "        params = ThreadStartParams(",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(thread_start_fields),
        "        )",
        "        started = await self._client.thread_start(params)",
        "        return AsyncThread(self, started.thread.id)",
        "",
        "    async def thread_list(",
        "        self,",
        "        *,",
        *_kw_signature_lines(thread_list_fields),
        "    ) -> ThreadListResponse:",
        '        """List saved conversation threads."""',
        "        await self._ensure_initialized()",
        "        params = ThreadListParams(",
        *_model_arg_lines(thread_list_fields),
        "        )",
        "        return await self._client.thread_list(params)",
        "",
        "    async def thread_resume(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(resume_fields),
        "    ) -> AsyncThread:",
        '        """Resume a thread and attach any requested page as ``initial_turns_page``."""',
        "        await self._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadResumeParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(resume_fields),
        "        )",
        "        # Match the sync facade without changing the low-level response API.",
        "        resume_params: ThreadResumeParams | JsonObject = params",
        "        if exclude_turns is None and self._client._sync.config.experimental_api:",
        '            resume_params = {**_params_dict(params), "excludeTurns": True}',
        "        resumed = await self._client.thread_resume(thread_id, resume_params)",
        "        return AsyncThread(",
        "            self, resumed.thread.id, initial_turns_page=resumed.initial_turns_page",
        "        )",
        "",
        "    async def thread_fork(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(fork_fields, optional_defaults={"exclude_turns": "True"}),
        "    ) -> AsyncThread:",
        '        """Fork a thread without projecting turns by default. None omits the wire field."""',
        "        await self._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadForkParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(fork_fields),
        "        )",
        "        forked = await self._client.thread_fork(thread_id, params)",
        "        return AsyncThread(self, forked.thread.id)",
        "",
        "    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:",
        '        """Archive a stored conversation thread."""',
        "        await self._ensure_initialized()",
        "        return await self._client.thread_archive(thread_id)",
        "",
        "    async def thread_unarchive(self, thread_id: str) -> AsyncThread:",
        '        """Restore an archived conversation thread."""',
        "        await self._ensure_initialized()",
        "        unarchived = await self._client.thread_unarchive(thread_id)",
        "        return AsyncThread(self, unarchived.thread.id)",
    ]
    return "\n".join(lines)


def _render_thread_block(
    turn_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    def turn(",
        "        self,",
        "        input: RunInput,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(turn_fields),
        "    ) -> TurnHandle:",
        '        """Start a turn and return a handle for streaming or control."""',
        "        wire_input = _to_wire_input(_normalize_run_input(input))",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = TurnStartParams(",
        "            thread_id=self.id,",
        "            input=wire_input,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(turn_fields),
        "        )",
        "        turn, origin = self._client._turn_start_owned(self.id, wire_input, params=params)",
        "        return TurnHandle(self._client, self.id, turn.turn.id, _origin=origin)",
    ]
    return "\n".join(lines)


def _render_async_thread_block(
    turn_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    async def turn(",
        "        self,",
        "        input: RunInput,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(turn_fields),
        "    ) -> AsyncTurnHandle:",
        '        """Start a turn and return a handle for streaming or control."""',
        "        await self._codex._ensure_initialized()",
        "        wire_input = _to_wire_input(_normalize_run_input(input))",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = TurnStartParams(",
        "            thread_id=self.id,",
        "            input=wire_input,",
        *_approval_mode_model_arg_lines(),
        *_model_arg_lines(turn_fields),
        "        )",
        "        turn, origin = await self._codex._client._turn_start_owned(",
        "            self.id,",
        "            wire_input,",
        "            params=params,",
        "        )",
        "        return AsyncTurnHandle(self._codex, self.id, turn.turn.id, _origin=origin)",
    ]
    return "\n".join(lines)


def generate_public_api_flat_methods() -> None:
    """Regenerate the public convenience methods from generated protocol models."""
    public_api_path = sdk_root() / "src" / "openai_codex" / "api.py"
    if not public_api_path.exists():
        # PR2 can run codegen before the ergonomic public API layer is added.
        return

    # Keep the fresh models importable until public API rendering is complete.
    with _load_generated_v2_all_module() as module:
        _render_public_api_flat_methods(public_api_path, module)


def _render_public_api_flat_methods(public_api_path: Path, module: types.ModuleType) -> None:
    # Keep retired selection formats out of public wrappers, even with older schemas.
    settings_fields = {"approval_policy", "permission_profile", "sandbox", "sandbox_policy"}
    thread_start_fields = _load_public_fields(
        module,
        "ThreadStartParams",
        exclude=settings_fields,
    )
    thread_list_fields = _load_public_fields(module, "ThreadListParams")
    thread_resume_fields = _load_public_fields(
        module,
        "ThreadResumeParams",
        exclude={"thread_id", *settings_fields},
    )
    thread_fork_fields = _load_public_fields(
        module,
        "ThreadForkParams",
        exclude={"thread_id", *settings_fields},
    )
    turn_start_fields = _load_public_fields(
        module,
        "TurnStartParams",
        # Keep the wire model current without exposing this app-server field
        # through the ergonomic Python API yet.
        exclude={"thread_id", "input", "client_user_message_id", *settings_fields},
    )

    source = public_api_path.read_text(encoding="utf-8")
    source = _replace_generated_block(
        source,
        "Codex.flat_methods",
        _render_codex_block(
            thread_start_fields,
            thread_list_fields,
            thread_resume_fields,
            thread_fork_fields,
        ),
    )
    source = _replace_generated_block(
        source,
        "AsyncCodex.flat_methods",
        _render_async_codex_block(
            thread_start_fields,
            thread_list_fields,
            thread_resume_fields,
            thread_fork_fields,
        ),
    )
    source = _replace_generated_block(
        source,
        "Thread.flat_methods",
        _render_thread_block(turn_start_fields),
    )
    source = _replace_generated_block(
        source,
        "AsyncThread.flat_methods",
        _render_async_thread_block(turn_start_fields),
    )
    public_api_path.write_text(source, encoding="utf-8")
    run_python_module("ruff", ["format", str(public_api_path)], cwd=sdk_root())


def prepare_generated_package() -> None:
    """Replace the generated package tree so obsolete generated modules cannot survive."""
    generated_dir = sdk_root() / "src" / "openai_codex" / "generated"
    if generated_dir.exists():
        shutil.rmtree(generated_dir)
    generated_dir.mkdir(parents=True)
    (generated_dir / "__init__.py").write_text(GENERATED_PACKAGE_INIT, encoding="utf-8")


def _require_retained_generated_imports(package: Path, generated: Path) -> None:
    """Reject regeneration that removes names imported by retained SDK consumers."""
    modules = {"v2_all", "notification_registry"}
    package_name = "openai_codex"
    prefix = f"{package_name}.generated."
    exports: dict[str, set[str]] = {}
    for module in modules:
        tree = ast.parse((generated / f"{module}.py").read_text(encoding="utf-8"))
        names = _generated_classes(tree) | _generated_assignments(tree)
        for node in tree.body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                names.add(node.name)
            elif isinstance(node, ast.Import):
                names.update(alias.asname or alias.name.partition(".")[0] for alias in node.names)
            elif isinstance(node, ast.ImportFrom):
                names.update(alias.asname or alias.name for alias in node.names if alias.name != "*")
        exports[module] = names

    missing: list[str] = []
    for consumer in sorted(package.rglob("*.py")):
        relative = consumer.relative_to(package)
        if "generated" in relative.parts:
            continue
        consumer_package = ".".join((package_name, *relative.parent.parts))
        tree = ast.parse(consumer.read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            if not isinstance(node, ast.ImportFrom) or node.module is None:
                continue
            absolute = node.module
            if node.level:
                try:
                    absolute = importlib.util.resolve_name("." * node.level + absolute, consumer_package)
                except ImportError:
                    continue
            if not absolute.startswith(prefix):
                continue
            module = absolute.removeprefix(prefix)
            if module not in modules:
                continue
            for alias in node.names:
                if alias.name != "*" and alias.name not in exports[module]:
                    missing.append(f"{consumer.relative_to(package)}: {module}.{alias.name}")
    if missing:
        raise RuntimeError(
            "Generated schema removes names imported by retained SDK consumers; "
            "resolve schema/API compatibility before publication: " + "; ".join(missing)
        )


def generate_types_from_schema_dir(schema_dir: Path) -> None:
    """Regenerate every SDK artifact derived from an existing schema directory."""
    schema_dir = schema_dir.resolve()
    destination = sdk_root()
    lock_path = repo_root() / ".codex" / "locks" / "python-artifacts.lock"
    with (
        _repository_lock(lock_path, "Python generated artifacts"),
        tempfile.TemporaryDirectory(dir=destination.parent) as td,
    ):

        def snapshot():
            package = destination / "src/openai_codex"
            generated = package / "generated"
            files = {
                str(path.relative_to(generated)): path.read_bytes()
                for path in generated.rglob("*")
                if path.is_file() and "__pycache__" not in path.parts
            }
            api = package / "api.py"
            return generated.exists(), files, api.read_bytes() if api.is_file() else None

        original = snapshot()
        input_paths = (
            schema_bundle_path(schema_dir),
            schema_dir / "ServerNotification.json",
            _LEGACY_GOALS,
            _EXPERIMENTAL_NOTIFICATIONS,
            _EXPERIMENTAL_OUTPUT_FIELDS,
            _EXPERIMENTAL_REQUEST_VARIANTS,
        )
        inputs = {path: path.read_bytes() for path in input_paths}
        staged_sdk = Path(td)
        staged_package = staged_sdk / "src" / "openai_codex"
        staged_package.mkdir(parents=True)
        api_relative = Path("src/openai_codex/api.py")
        original_api = original[2]
        if original_api is not None:
            (staged_sdk / api_relative).write_bytes(original_api)
        # Formatter configuration and the model base class also influence the
        # staged output. Track absence as well as changes to their contents.
        optional_inputs: dict[Path, bytes | None] = {}
        for relative in (Path("pyproject.toml"), Path("src/openai_codex/_wire_defaults.py")):
            source = destination / relative
            try:
                contents = source.read_bytes()
            except FileNotFoundError:
                optional_inputs[source] = None
            else:
                optional_inputs[source] = contents
                (staged_sdk / relative).write_bytes(contents)
        input_token = _generation_inputs.set(inputs)
        token = _generation_root.set(staged_sdk)
        try:
            prepare_generated_package()
            generate_v2_all(schema_dir)
            generate_notification_registry(schema_dir)
            generate_public_api_flat_methods()
        finally:
            _generation_root.reset(token)
            _generation_inputs.reset(input_token)
        pairs = [(staged_package / "generated", destination / "src/openai_codex/generated")]
        if original_api is not None:
            pairs.append((staged_sdk / api_relative, destination / api_relative))
        _require_retained_generated_imports(
            destination / "src/openai_codex", staged_package / "generated"
        )
        for path, captured in (inputs | optional_inputs).items():
            try:
                current = path.read_bytes()
            except FileNotFoundError:
                current = None
            if current != captured:
                raise RuntimeError(f"Python generator input changed during generation: {path}")
        if snapshot() != original:
            raise RuntimeError(
                "Python generated inputs were edited during generation; refusing to overwrite concurrent work"
            )
        _publish_staged_paths(pairs)


def generate_types() -> None:
    """Refresh SDK artifacts from this checkout's generated app-server schemas."""
    generate_types_from_schema_dir(app_server_schema_dir())


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Single SDK maintenance entrypoint")
    subparsers = parser.add_subparsers(dest="command", required=True)

    subparsers.add_parser("generate-types", help="Regenerate Python protocol-derived types")

    stage_sdk_parser = subparsers.add_parser(
        "stage-sdk",
        help="Stage a releasable SDK package pinned to its matching Codex runtime",
    )
    stage_sdk_parser.add_argument(
        "staging_dir",
        type=Path,
        help="Output directory for the staged SDK package",
    )
    stage_sdk_parser.add_argument(
        "--sdk-version",
        required=True,
        help=(
            "Python SDK release version to write into the staged package. "
            "Accepts PEP 440 versions such as 0.1.0b1."
        ),
    )
    stage_sdk_parser.add_argument(
        "--codex-version",
        required=True,
        help=(
            "Codex release version used to stage the matching runtime wheel. "
            "Accepts PEP 440 versions or release tags such as rust-v0.116.0-alpha.1."
        ),
    )

    for platform in ("win-amd64", "win-arm64"):
        stage_sdk_parser.add_argument(
            f"--{platform}-archive", type=Path, required=True,
            help=f"Native .tar.gz staged with the {platform} runtime wheel",
        )

    stage_runtime_parser = subparsers.add_parser(
        "stage-runtime",
        help="Stage a releasable runtime package for the current platform",
    )
    stage_runtime_parser.add_argument(
        "staging_dir",
        type=Path,
        help="Output directory for the staged runtime package",
    )
    stage_runtime_parser.add_argument(
        "package_archive",
        type=Path,
        help="Path to a Codex package .tar.gz archive for this platform.",
    )
    stage_runtime_parser.add_argument(
        "--codex-version",
        required=True,
        help=(
            "Codex release version to write into the staged runtime package. "
            "Accepts PEP 440 versions or release tags such as rust-v0.116.0-alpha.1."
        ),
    )
    stage_runtime_parser.add_argument(
        "--platform-tag",
        help=("Optional Windows wheel platform tag override, for example win_amd64."),
    )
    return parser


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    return build_parser().parse_args(list(argv) if argv is not None else None)


def run_command(args: argparse.Namespace) -> None:
    if args.command == "generate-types":
        generate_types()
    elif args.command == "stage-sdk":
        stage_python_sdk_package(
            args.staging_dir, args.sdk_version, args.codex_version,
            runtime_archives={
                "win_amd64": args.win_amd64_archive,
                "win_arm64": args.win_arm64_archive,
            },
            regenerate=True,
        )
    elif args.command == "stage-runtime":
        _validate_staging_destination(python_runtime_root(), args.staging_dir)
        stage_python_runtime_package(
            args.staging_dir,
            normalize_codex_version(args.codex_version),
            args.package_archive.resolve(),
            args.platform_tag,
        )


def main(argv: Sequence[str] | None = None) -> None:
    args = parse_args(argv)
    run_command(args)
    print("Done.")


if __name__ == "__main__":
    main()
