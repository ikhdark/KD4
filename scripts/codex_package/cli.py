"""Command-line interface for building Codex package directories."""

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import tempfile
import uuid
from collections.abc import Iterator
from contextvars import ContextVar
from scripts.common.process_owner import OwnedThreadPoolExecutor as ThreadPoolExecutor
from scripts.common.atomic_json import write_json_atomic
from scripts.common.file_digest import sha256_file
from scripts.common.generated_output_lock import exclusive_file_lock
from contextlib import contextmanager, ExitStack
from pathlib import Path
from time import perf_counter

from .archive import activate_archive
from .archive import package_entries
from .archive import resolve_zstd_command
from .archive import validate_archive_output
from .archive import write_archive
from scripts.build.rust_tool_env import installed_kd4_cargo
from scripts.build.package_cargo import package_build_lease
from scripts.build.package_cargo import SourceBuildOutputs
from scripts.build.package_cargo import build_source_binaries
from scripts.build.package_cargo import cargo_package_target_dir
from scripts.build.package_cargo import cargo_profile_output_dir
from scripts.build.package_cargo import source_build_stamp_matches
from scripts.build.package_cargo import source_tree_fingerprint
from scripts.build.package_cargo import validate_source_outputs
from .layout import build_package_dir
from .layout import host_can_probe_entrypoint_version
from .layout import prepare_package_dir
from .layout import remove_tree_allow_readonly
from .layout import validate_package_dir_destination
from .layout import validate_package_dir
from .layout import validate_package_input_roles
from .ripgrep import resolve_rg_bin
from .ripgrep import validate_bundled_ripgrep_source
from .targets import PACKAGE_VARIANTS
from .targets import REPO_ROOT
from .targets import SUPPORTED_TARGETS
from .targets import SUPPORTED_VARIANTS
from .targets import TARGET_SPECS
from .targets import PackageInputs
from .targets import PackageVariant
from .targets import TargetSpec
from .targets import default_target
from .targets import resolve_input_path
from .version import SEMANTIC_VERSION
from .version import read_workspace_version


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Build a canonical Codex package directory and optional archive.",
        formatter_class=argparse.ArgumentDefaultsHelpFormatter,
    )
    parser.add_argument(
        "--target",
        default=argparse.SUPPRESS,
        choices=SUPPORTED_TARGETS,
        help=(
            "Rust target triple for the package. Defaults to the release target "
            "for this host platform."
        ),
    )
    parser.add_argument(
        "--variant",
        choices=SUPPORTED_VARIANTS,
        default="codex",
        help="Package variant to build.",
    )
    parser.add_argument(
        "--package-dir",
        type=Path,
        default=argparse.SUPPRESS,
        help=(
            "Output directory to create as the package root. Defaults to a new temporary directory."
        ),
    )
    parser.add_argument(
        "--archive-output",
        type=Path,
        action="append",
        default=[],
        help=(
            "Optional archive output path. May be repeated. Supported suffixes: "
            ".tar.gz, .tgz, .tar.zst, .zip. Archives require validation, --release-version and the release profile."
        ),
    )
    parser.add_argument(
        "--release-dir",
        type=Path,
        help=(
            "Emit the installer-owned codex-package-<target>.tar.gz asset plus "
            "checksum and provenance manifests into this directory. Requires the codex variant, --release-version and the release profile."
        ),
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="Replace an existing package directory or archive output.",
    )
    parser.add_argument(
        "--cargo",
        default=str(installed_kd4_cargo(os.environ) or "cargo"),
        help="Cargo executable for source builds. Prefers the installed KD4 dispatcher, then PATH.",
    )
    parser.add_argument(
        "--cargo-profile",
        default="release",
        help="Cargo profile for source-built package artifacts.",
    )
    parser.add_argument(
        "--release-version",
        help=(
            "Authoritative semantic version embedded into source-built release "
            "binaries and package metadata. Required for distributable output."
        ),
    )
    parser.add_argument(
        "--entrypoint-bin",
        type=Path,
        help=(
            "Optional prebuilt entrypoint executable for the selected package "
            "variant. If omitted, the entrypoint is built with Cargo."
        ),
    )
    parser.add_argument(
        "--code-mode-host-bin",
        type=Path,
        help=(
            "Optional prebuilt codex-code-mode-host executable. If omitted, "
            "the host is built with Cargo."
        ),
    )
    parser.add_argument(
        "--rg-bin",
        type=Path,
        help=(
            "Optional local ripgrep executable override instead of building "
            "the vendored source in third_party/ripgrep."
        ),
    )
    parser.add_argument(
        "--skip-build-if-present",
        action="store_true",
        help=(
            "Skip the Codex Cargo build only when source, recipe, and output "
            "fingerprints match; otherwise fail. Ripgrep still builds unless "
            "--rg-bin is provided."
        ),
    )
    parser.add_argument(
        "--force-source-rebuild",
        action="store_true",
        help=(
            "Compatibility flag: source builds already invoke Cargo by default. "
            "Incompatible with --skip-build-if-present."
        ),
    )
    parser.add_argument(
        "--reuse-package-dir",
        action="store_true",
        help="Allow replacing an existing package directory. Existing contents are discarded.",
    )
    parser.add_argument(
        "--archive-compression",
        choices=["default", "fast", "none"],
        default="fast",
        help="Compression effort for generated archives.",
    )
    parser.add_argument(
        "--timings",
        action="store_true",
        help="Print coarse timing spans for package build phases.",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    spec = TARGET_SPECS[getattr(args, "target", None) or default_target()]
    variant = PACKAGE_VARIANTS[args.variant]
    release_dir = getattr(args, "release_dir", None)
    if release_dir is not None:
        if variant.name != "codex":
            raise RuntimeError("--release-dir supports only the codex package variant")
        release_dir = release_dir.resolve()
        release_archive = release_dir / f"codex-package-{spec.target}.tar.gz"
        args.archive_output = [*args.archive_output, release_archive]
    release_manifest_outputs = (
        [path.resolve() for path in _release_manifest_paths(release_dir, spec.target)]
        if release_dir is not None
        else []
    )
    declared_paths = [
        *(path.resolve() for path in args.archive_output),
        *release_manifest_outputs,
    ]
    package_dir_arg = getattr(args, "package_dir", None)
    explicit_package = package_dir_arg.resolve() if package_dir_arg is not None else None
    implicit_package = explicit_package is None
    original_paths = (
        declared_paths if explicit_package is None else [explicit_package, *declared_paths]
    )
    # A volume root cannot have a sibling publication reference to recover.
    for path in original_paths:
        if not path.name:
            raise RuntimeError(f"Package output cannot be a volume root: {path}")
    # Recover before preflight: an interrupted no-clobber activation may
    # itself have created an output that would otherwise fail validation.
    if explicit_package is None:
        pending_package = _find_implicit_package(declared_paths)
        if pending_package is not None:
            with publication_transaction(
                [pending_package, *declared_paths], recover_implicit=pending_package
            ):
                pass
        package_dir = Path(tempfile.mkdtemp(prefix="codex-package-")).resolve()
    else:
        package_dir = explicit_package
        if any(_publication_reference(path).exists() for path in original_paths):
            with publication_transaction(original_paths):
                pass
    output_paths = [package_dir, *declared_paths]
    implicit_identity = package_dir.lstat() if implicit_package else None
    try:
        validate_publication_destinations(output_paths)
        for path in release_manifest_outputs:
            if path.exists() and not path.is_file():
                raise RuntimeError(f"Release manifest output must be a file: {path}")
        validate_cli_request(args, spec, package_dir)
    except BaseException as error:
        if implicit_identity is not None:
            try:
                # Preflight has not published anything. Remove only our reservation,
                # and only while it is still empty.
                if os.path.samestat(implicit_identity, package_dir.lstat()):
                    package_dir.rmdir()
            except FileNotFoundError:
                pass
            except OSError as cleanup_error:
                error.add_note(
                    f"Could not remove temporary package directory {package_dir}: {cleanup_error}"
                )
        raise
    with publication_transaction(
        output_paths, implicit_package=package_dir if implicit_package else None
    ):
        timings = getattr(args, "timings", False)
        reuse_package_dir = getattr(args, "reuse_package_dir", False)
        with staged_package_destination(
            package_dir, reuse_existing=reuse_package_dir, force=args.force
        ) as staged_package_dir:
            with package_build_lease(
                spec,
                args.cargo_profile,
                inputs=(
                    None
                    if getattr(args, "skip_build_if_present", False)
                    else tuple(
                        getattr(args, name, None)
                        for name in SourceBuildOutputs.__dataclass_fields__
                    )
                ),
            ), ExitStack() as build_outputs:
                with timed_step("inputs", timings):
                    version, inputs = resolve_package_inputs(
                        args, spec, variant, build_outputs=build_outputs,
                    )
                    validate_package_input_roles(inputs)
                with timed_step("package-dir", timings):
                    prepare_package_dir(
                        staged_package_dir,
                        force=True,
                        reuse=reuse_package_dir,
                    )
                    build_identity = {
                        "packagingSource": source_tree_fingerprint(),
                    }
                    build_package_dir(
                        staged_package_dir,
                        version,
                        variant,
                        spec,
                        inputs,
                        build_identity=build_identity,
                    )
                with timed_step("validate", timings):
                    validate_package_dir(
                        staged_package_dir,
                        variant,
                        spec,
                        expected_version=version,
                    )

            archive_entries = None
            if args.archive_output:
                with timed_step("archive-entries", timings):
                    archive_entries = package_entries(staged_package_dir)
            archive_paths = [output.resolve() for output in args.archive_output]
            if archive_paths:
                with timed_step("archives", timings):
                    write_archives_atomically(
                        staged_package_dir,
                        archive_paths,
                        force=args.force,
                        entries=archive_entries,
                        compression=getattr(args, "archive_compression", "default"),
                    )
            if release_dir is not None:
                write_release_manifests(
                    release_dir,
                    staged_package_dir,
                    [path for path in archive_paths if path.parent == release_dir],
                )

    for archive_path in archive_paths:
        print(f"Built Codex package archive at {archive_path}")
    print(f"Built Codex package directory at {package_dir}")
    return 0


_publication = ContextVar("package_publication", default=None)


class Publication:
    def __init__(self, paths, *, implicit_package=None):
        self.paths = set(paths)
        self.implicit_package = implicit_package
        self.backups = {}
        self.source_identities = {}
        self.transaction_id = uuid.uuid4().hex
        self.journal = None
        self.state = None

    def record(self, source, destination, backup):
        if self.state is None:
            paths = sorted(self.paths, key=str)
            self.journal = paths[0].with_name(
                f".{paths[0].name}.publish-{self.transaction_id}.json"
            )
            self.state = {
                "version": 1,
                "phase": "preparing",
                "transaction": self.transaction_id,
                "paths": [str(path) for path in paths],
                "entries": [],
            }
            implicit = {}
            if self.implicit_package is not None:
                implicit["implicit_package"] = str(self.implicit_package)
                self.state.update(implicit)
            write_json_atomic(self.journal, self.state)
            for path in paths:
                write_json_atomic(
                    _publication_reference(path),
                    {
                        "version": 1,
                        "journal": str(self.journal),
                        "transaction": self.transaction_id,
                        "paths": self.state["paths"],
                        **implicit,
                    },
                )
        self.state["entries"].append(
            {
                "destination": str(destination),
                "source": str(source.absolute()),
                "backup": str(backup) if backup is not None else None,
                "old": _publication_identity(destination),
                "new": _publication_identity(source),
            }
        )
        write_json_atomic(self.journal, self.state)

    def clear_journal(self):
        if self.journal is not None:
            # Keep the coordinator until every reference has been removed.
            for path in self.paths:
                _publication_reference(path).unlink(missing_ok=True)
            self.journal.unlink(missing_ok=True)

    def activate(self, source, destination, *, force):
        destination = destination.resolve()
        if destination not in self.paths or destination in self.backups:
            raise RuntimeError(f"unexpected publication destination: {destination}")
        backup = None
        if destination.exists():
            if not source.is_dir() and not destination.is_file():
                raise RuntimeError(f"File output must be a file: {destination}")
            if not force and not (
                destination.is_dir() and not any(destination.iterdir())
            ):
                raise RuntimeError(f"output already exists: {destination}")
            backup = destination.with_name(
                f".{destination.name}.backup-{self.transaction_id}"
            )
        # Register before mutation, including an interrupt between rename and activation.
        source_identity = source.stat()
        self.record(source, destination, backup)
        self.source_identities[destination] = source_identity
        self.backups[destination] = backup
        if backup is not None:
            destination.replace(backup)
        if source.is_dir():
            source.rename(destination)
        else:
            activate_archive(source, destination, force=force)

    def rollback(self):
        entries = {
            entry["destination"]: entry
            for entry in (self.state or {}).get("entries", [])
        }
        for destination, backup in reversed(list(self.backups.items())):
            entry = entries[str(destination)]
            if backup is None:
                # No-clobber may have lost to another writer. Only the staged
                # inode could have become ours; do not follow an indirect output.
                try:
                    current = destination.lstat()
                except FileNotFoundError:
                    continue
                if os.path.samestat(current, self.source_identities[destination]):
                    _cleanup_publication_output(
                        self.journal, self.state, entry, destination, "new"
                    )
            else:
                saved = _publication_identity(backup)
                # Missing backup: the original rename never completed.
                if saved is None:
                    continue
                if saved != entry["old"]:
                    raise RuntimeError(f"publication backup changed externally: {backup}")
                _cleanup_publication_output(
                    self.journal, self.state, entry, destination, "new"
                )
                backup.replace(destination)
        self.clear_journal()

    def discard_backups(self):
        if self.state is not None:
            self.state["phase"] = "committed"
            write_json_atomic(self.journal, self.state)
            for entry in self.state["entries"]:
                if entry["backup"] is None:
                    continue
                backup = Path(entry["backup"])
                try:
                    _cleanup_publication_output(
                        self.journal, self.state, entry, backup, "old"
                    )
                except OSError as error:
                    print(
                        f"warning: committed output backup retained at {backup}: {error}"
                    )
                    return  # Keep recovery metadata until cleanup succeeds.
        self.clear_journal()


def _publication_reference(path):
    return path.with_name("." + path.name + ".publish.json")


def _publication_lock_path(path):
    return path.with_name("." + path.name + ".publish.lock")


def validate_publication_destinations(paths: list[Path]) -> None:
    """Check resolved destinations before a new transaction creates any sidecars."""
    for index, path in enumerate(paths):
        for other in paths[index + 1:]:
            if path.is_relative_to(other) or other.is_relative_to(path):
                raise RuntimeError(
                    f"Incompatible package output destinations: {path} and {other}"
                )
    for path in paths:
        for owner in paths:
            for sidecar in (_publication_lock_path(owner), _publication_reference(owner)):
                if path.is_relative_to(sidecar) or sidecar.is_relative_to(path):
                    raise RuntimeError(
                        f"Package output {path} conflicts with publication sidecar "
                        f"{sidecar} for {owner}"
                    )
        for parent in path.parents:
            if parent.exists() and not parent.is_dir():
                raise RuntimeError(
                    f"Package output {path} needs a directory at {parent}"
                )


def _publication_stat(path):
    metadata = path.lstat()
    if stat.S_ISLNK(metadata.st_mode) or (
        getattr(metadata, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT
    ):
        raise RuntimeError(f"publication refuses indirect output or member: {path}")
    return metadata


def _publication_identity(path, *, members=None, metadata=None):
    if metadata is None:
        try:
            metadata = _publication_stat(path)
        except FileNotFoundError:
            return None
    is_dir = stat.S_ISDIR(metadata.st_mode)
    items = []
    if is_dir:
        directories = [path]
        while directories:
            for member in directories.pop().iterdir():
                info = _publication_stat(member)
                items.append((member, info))
                if stat.S_ISDIR(info.st_mode):
                    directories.append(member)
    else:
        items.append((path, metadata))
    digest = hashlib.sha256()
    for member, info in sorted(items):
        relative = str(member.relative_to(path)) if is_dir else "file"
        kind = stat.S_IFMT(info.st_mode)
        member_digest = sha256_file(member) if stat.S_ISREG(info.st_mode) else None
        digest.update(relative.encode())
        digest.update(b"\0directory\0" if stat.S_ISDIR(info.st_mode) else b"\0file\0")
        if member_digest is not None:
            digest.update(bytes.fromhex(member_digest))
        if members is not None:
            members[relative] = [info.st_dev, info.st_ino, kind, member_digest]
    return [metadata.st_dev, metadata.st_ino, digest.hexdigest()]


def _check_cleanup_identity(path, expected, current, members, cleanup):
    if current is None:
        return
    if cleanup is None:
        owned = current == expected
    else:
        metadata = _publication_stat(path)
        owned = (
            expected is not None
            and current[:2] == expected[:2] == [metadata.st_dev, metadata.st_ino]
            and stat.S_ISDIR(metadata.st_mode)
            and all(cleanup.get(name) == identity for name, identity in members.items())
        )
    if not owned:
        raise RuntimeError(f"publication cleanup found external changes: {path}")


def _unlink_owned_member(path, identity, *, allow_readonly=False):
    try:
        metadata = _publication_stat(path)
    except FileNotFoundError:
        return
    kind = stat.S_IFMT(metadata.st_mode)
    if [metadata.st_dev, metadata.st_ino, kind] != identity[:3]:
        raise RuntimeError(f"publication cleanup member replaced: {path}")
    remove = path.rmdir if kind == stat.S_IFDIR else path.unlink
    try:
        remove()
    except PermissionError:
        if not allow_readonly:
            raise
        # Match the normal Windows removal of read-only tree members, but never
        # recurse into or remove a child absent from the cleanup inventory.
        os.chmod(path, stat.S_IWRITE)
        remove()


def _cleanup_publication_output(journal, state, entry, path, identity_key):
    try:
        metadata = _publication_stat(path)
    except FileNotFoundError:
        return
    members = {}
    current = _publication_identity(path, members=members, metadata=metadata)
    expected = entry[identity_key]
    cleanup = entry.get("cleanup")
    _check_cleanup_identity(path, expected, current, members, cleanup)
    kind = stat.S_IFMT(metadata.st_mode)
    if kind != stat.S_IFDIR:
        _unlink_owned_member(path, [*current[:2], kind])
        return
    if cleanup is None:
        # Persist the exact deletion inventory before any irreversible mutation.
        # Recovery can accept missing members, not new/replaced/edited ones.
        entry["cleanup"] = members
        write_json_atomic(journal, state)
    deepest_first = sorted(
        members, key=lambda name: len(Path(name).parts), reverse=True
    )
    for relative in deepest_first:
        _unlink_owned_member(path / relative, members[relative], allow_readonly=True)
    _unlink_owned_member(path, [*current[:2], kind], allow_readonly=True)


def _read_publication_reference(path):
    reference = _publication_reference(path)
    try:
        metadata = _publication_stat(reference)
        if not stat.S_ISREG(metadata.st_mode):
            raise RuntimeError(f"invalid publication recovery reference: {reference}")
        ref = json.loads(reference.read_text(encoding="utf-8"))
    except (FileNotFoundError, NotADirectoryError):
        # A file in the parent chain cannot contain a pending reference.
        return None
    if (
        not isinstance(ref, dict)
        or ref.get("version") != 1
        or not isinstance(ref.get("transaction"), str)
        or re.fullmatch("[0-9a-f]{32}", ref["transaction"]) is None
    ):
        raise RuntimeError(f"invalid publication recovery reference: {reference}")
    return ref


def _find_implicit_package(paths):
    found = None
    for path in paths:
        ref = _read_publication_reference(path)
        if ref is None:
            continue
        recorded = ref.get("implicit_package")
        if not isinstance(recorded, str):
            raise RuntimeError(
                "publication recovery requires the original --package-dir; "
                "the previous transaction did not record an implicit package directory"
            )
        candidate = Path(recorded)
        expected = sorted({candidate, *paths}, key=str)
        if (
            candidate.parent != Path(tempfile.gettempdir()).resolve()
            or candidate.resolve() != candidate
            or re.fullmatch(r"codex-package-[a-z0-9_]{8}", candidate.name) is None
            or candidate in paths
            or ref.get("paths") != [str(item) for item in expected]
            or (found is not None and found != candidate)
        ):
            raise RuntimeError("publication recovery requires the original complete output set")
        found = candidate
    return found


def _publication_recovery_state(state, entry, destination, backup):
    committed = state["phase"] == "committed"
    cleanup = entry.get("cleanup")
    current_members = {}
    saved_members = {}
    current = _publication_identity(
        destination,
        members=current_members if not committed and cleanup is not None else None,
    )
    saved = (
        _publication_identity(
            backup,
            members=saved_members if committed and cleanup is not None else None,
        )
        if entry["backup"] is not None
        else None
    )
    if committed:
        _check_cleanup_identity(backup, entry["old"], saved, saved_members, cleanup)
        if current != entry["new"]:
            raise RuntimeError(f"publication generation unavailable: {destination}")
    elif entry["old"] is not None and saved is None:
        if current != entry["old"]:
            raise RuntimeError(f"publication generation unavailable: {destination}")
    else:
        if saved != entry["old"]:
            raise RuntimeError(f"publication recovery found external edits: {backup}")
        _check_cleanup_identity(
            destination, entry["new"], current, current_members, cleanup
        )
    return current, saved


def recover_publication(paths, *, recover_implicit=None):
    """Recover only the declared, fully locked output set; refuse external edits."""
    journals = {}
    expected_paths = [str(item) for item in paths]
    for path in paths:
        ref = _read_publication_reference(path)
        if ref is None:
            continue
        if ref.get("paths") != expected_paths or (
            recover_implicit is not None
            and ref.get("implicit_package") != str(recover_implicit)
        ):
            raise RuntimeError("publication recovery requires the original complete output set")
        journal = paths[0].with_name(
            f".{paths[0].name}.publish-{ref['transaction']}.json"
        )
        implicit = ref.get("implicit_package")
        if (
            ref.get("journal") != str(journal)
            or not stat.S_ISREG(_publication_stat(journal).st_mode)
            or (implicit is not None and implicit not in expected_paths)
            or (journal in journals and journals[journal] != implicit)
        ):
            raise RuntimeError("invalid publication recovery coordinator")
        journals[journal] = implicit
    if len(journals) > 1:
        raise RuntimeError("conflicting publication recovery coordinators")
    for journal, implicit in journals.items():
        state = json.loads(journal.read_text(encoding="utf-8"))
        if (
            not isinstance(state, dict)
            or state.get("version") != 1
            or state.get("phase") not in {"preparing", "committed"}
            or state.get("paths") != expected_paths
            or state.get("implicit_package") != implicit
            or not isinstance(state.get("entries"), list)
            or journal
            != paths[0].with_name(
                f".{paths[0].name}.publish-{state.get('transaction')}.json"
            )
        ):
            raise RuntimeError("invalid publication recovery journal")
        seen = set()
        # Validate every identity and path before performing any recovery mutation.
        entries = []
        for entry in state["entries"]:
            if not isinstance(entry, dict) or not isinstance(
                entry.get("destination"), str
            ):
                raise RuntimeError("invalid publication recovery entry")
            destination = Path(entry["destination"])
            backup = destination.with_name(
                f".{destination.name}.backup-{state['transaction']}"
            )
            if (
                destination not in paths
                or destination in seen
                or entry.get("backup") not in (None, str(backup))
            ):
                raise RuntimeError("invalid publication recovery paths")
            seen.add(destination)
            if (entry.get("old") is None) != (entry.get("backup") is None) or (
                "cleanup" in entry and not isinstance(entry["cleanup"], dict)
            ):
                raise RuntimeError("invalid publication recovery entry state")
            for key in ("old", "new"):
                identity = entry.get(key)
                if identity is None and key == "old":
                    continue
                if (
                    not isinstance(identity, list)
                    or len(identity) != 3
                    or any(type(value) is not int for value in identity[:2])
                    or not isinstance(identity[2], str)
                    or re.fullmatch("[0-9a-f]{64}", identity[2]) is None
                ):
                    raise RuntimeError("invalid publication recovery identity")
            observation = _publication_recovery_state(state, entry, destination, backup)
            entries.append((entry, destination, backup, observation))
        for entry, destination, backup, observation in reversed(entries):
            if (
                _publication_recovery_state(state, entry, destination, backup)
                != observation
            ):
                raise RuntimeError(f"publication changed during recovery: {destination}")
            current, saved = observation
            if state["phase"] == "committed":
                if saved is not None:
                    _cleanup_publication_output(journal, state, entry, backup, "old")
            elif saved is not None:
                if current is not None:
                    _cleanup_publication_output(journal, state, entry, destination, "new")
                backup.replace(destination)
            elif entry["old"] is None and current is not None:
                _cleanup_publication_output(journal, state, entry, destination, "new")
        for path in paths:
            _publication_reference(path).unlink(missing_ok=True)
        journal.unlink()


@contextmanager
def publication_transaction(paths, *, implicit_package=None, recover_implicit=None):
    paths = sorted(set(path.resolve() for path in paths), key=str)
    if recover_implicit is not None and recover_implicit not in paths:
        raise RuntimeError("implicit publication recovery destination changed")
    current = _publication.get()
    if current is not None:
        if not set(paths).issubset(current.paths):
            raise RuntimeError("nested publication must use the owned output set")
        yield current
        return
    with ExitStack() as stack:
        for path in paths:
            stack.enter_context(exclusive_file_lock(_publication_lock_path(path)))
        recover_publication(paths, recover_implicit=recover_implicit)
        current = Publication(paths, implicit_package=implicit_package)
        token = _publication.set(current)
        try:
            yield current
        except BaseException:
            current.rollback()
            raise
        else:
            current.discard_backups()
        finally:
            _publication.reset(token)


@contextmanager
def staged_package_destination(
    package_dir: Path, *, reuse_existing: bool, force: bool = False
) -> Iterator[Path]:
    """Build beside the destination and activate only after successful validation."""
    package_dir.parent.mkdir(parents=True, exist_ok=True)
    staging_root = Path(
        tempfile.mkdtemp(prefix=f".{package_dir.name}.staging-", dir=package_dir.parent)
    )
    staged_dir = staging_root / package_dir.name
    backup_dir: Path | None = None
    committed = False
    try:
        yield staged_dir

        validate_package_dir_destination(package_dir, force=force, reuse=reuse_existing)
        if _publication.get() is not None:
            _publication.get().activate(
                staged_dir, package_dir, force=force or reuse_existing
            )
            committed = True
            return
        if not (force or reuse_existing):
            # rmdir fails if another writer populated the previously empty directory.
            if package_dir.exists():
                package_dir.rmdir()
            staged_dir.rename(package_dir)
            committed = True
            return
        if package_dir.exists():
            backup_dir = package_dir.with_name(
                f".{package_dir.name}.backup-{uuid.uuid4().hex}"
            )
            package_dir.replace(backup_dir)
        try:
            staged_dir.replace(package_dir)
        except BaseException:
            if backup_dir is not None and backup_dir.exists():
                backup_dir.replace(package_dir)
            raise
        committed = True
        if backup_dir is not None and backup_dir.exists():
            try:
                remove_tree_allow_readonly(backup_dir)
            except OSError as exc:
                print(
                    f"warning: package was committed but backup cleanup failed: "
                    f"{backup_dir}: {exc}"
                )
    finally:
        if staging_root.exists():
            try:
                remove_tree_allow_readonly(staging_root)
            except OSError as exc:
                if not committed:
                    raise
                print(f"warning: staging cleanup failed: {staging_root}: {exc}")


def write_archives_atomically(
    package_dir: Path,
    archive_paths: list[Path],
    *,
    force: bool,
    entries: list[Path] | None,
    compression: str,
) -> None:
    """Generate every archive before replacing any requested destination."""
    encoded = {}
    staged: list[tuple[Path, Path, Path]] = []
    backups: list[tuple[Path, Path]] = []
    activated: list[tuple[Path, Path]] = []
    try:
        for archive_path in archive_paths:
            archive_path.parent.mkdir(parents=True, exist_ok=True)
            staging_root = Path(
                tempfile.mkdtemp(
                    prefix=f".{archive_path.name}.staging-", dir=archive_path.parent
                )
            )
            staged_path = staging_root / archive_path.name
            staged.append((archive_path, staged_path, staging_root))
            _, _, kind = validate_archive_output(
                package_dir, staged_path, force=True, compression=compression
            )
            key = (kind, compression)
            if key in encoded:
                shutil.copyfile(encoded[key], staged_path)
            else:
                write_archive(
                    package_dir,
                    staged_path,
                    force=True,
                    entries=entries,
                    compression=compression,
                )
                encoded[key] = staged_path

        if _publication.get() is not None:
            for archive_path, staged_path, _ in staged:
                _publication.get().activate(staged_path, archive_path, force=force)
            return
        for archive_path, staged_path, _ in staged:
            if archive_path.exists():
                if not archive_path.is_file():
                    raise RuntimeError(f"Archive output must be a file: {archive_path}")
                if not force:
                    raise RuntimeError(f"Archive output already exists: {archive_path}")
                backup_path = archive_path.with_name(
                    f".{archive_path.name}.backup-{uuid.uuid4().hex}"
                )
                archive_path.replace(backup_path)
                backups.append((archive_path, backup_path))
            activate_archive(staged_path, archive_path, force=force)
            activated.append((archive_path, staged_path))
    except BaseException:
        for archive_path, staged_path in reversed(activated):
            if archive_path.exists():
                archive_path.replace(staged_path)
        for archive_path, backup_path in reversed(backups):
            if backup_path.exists():
                backup_path.replace(archive_path)
        raise
    else:
        for _, backup_path in backups:
            try:
                backup_path.unlink(missing_ok=True)
            except OSError as exc:
                print(
                    f"warning: archives were committed but backup cleanup failed: "
                    f"{backup_path}: {exc}"
                )
    finally:
        for _, _, staging_root in staged:
            if staging_root.exists():
                try:
                    remove_tree_allow_readonly(staging_root)
                except OSError as exc:
                    print(
                        f"warning: archive staging cleanup failed: {staging_root}: {exc}"
                    )


def resolve_package_inputs(
    args: argparse.Namespace,
    spec: TargetSpec,
    variant: PackageVariant,
    *,
    build_outputs: ExitStack,
) -> tuple[str, PackageInputs]:
    version = getattr(args, "release_version", None) or read_workspace_version()
    # Validate explicit local inputs before starting the expensive source build.
    rg_bin = resolve_rg_bin(spec, args.rg_bin) if args.rg_bin is not None else None
    if rg_bin is not None:
        from .layout import pe_machine

        machine = pe_machine(rg_bin)
        if machine is None:
            raise RuntimeError(f"Invalid PE executable for ripgrep: {rg_bin}")
        if machine != spec.pe_machine:
            raise RuntimeError(
                "ripgrep executable architecture does not match package target"
            )
    source_outputs = resolve_source_outputs(args, spec, variant)
    if rg_bin is None:
        # Both inputs now use Cargo. Keep the owned launches sequential and
        # retain the private ripgrep output until the package copy is complete.
        rg_bin = resolve_rg_bin(
            spec, None, cargo=args.cargo, build_outputs=build_outputs,
        )
    return (
        version,
        PackageInputs(
            entrypoint_bin=source_outputs.entrypoint_bin,
            code_mode_host_bin=source_outputs.code_mode_host_bin,
            rg_bin=rg_bin,
        ),
    )


def validate_cli_request(
    args: argparse.Namespace,
    spec: TargetSpec,
    package_dir: Path,
) -> None:

    if getattr(args, "skip_build_if_present", False):
        ignored_source_flags = [
            flag
            for flag, value in [
                ("--entrypoint-bin", getattr(args, "entrypoint_bin", None)),
                (
                    "--code-mode-host-bin",
                    getattr(args, "code_mode_host_bin", None),
                ),
            ]
            if value is not None
        ]
        if ignored_source_flags:
            raise RuntimeError(
                "--skip-build-if-present cannot be combined with source binary "
                f"overrides: {', '.join(ignored_source_flags)}"
            )
        if getattr(args, "force_source_rebuild", False):
            raise RuntimeError(
                "--skip-build-if-present cannot be combined with --force-source-rebuild."
            )

    force = bool(getattr(args, "force", False))
    reuse_package_dir = bool(getattr(args, "reuse_package_dir", False))
    validate_package_dir_destination(
        package_dir,
        force=force,
        reuse=reuse_package_dir,
    )

    compression = getattr(args, "archive_compression", "default")
    release_version = getattr(args, "release_version", None)
    if release_version is not None and SEMANTIC_VERSION.fullmatch(release_version) is None:
        raise RuntimeError("--release-version must be a semantic version")
    if getattr(args, "archive_output", []) and not release_version:
        raise RuntimeError("Distributable archives require --release-version")
    if (
        getattr(args, "archive_output", [])
        and getattr(args, "entrypoint_bin", None) is not None
        and not host_can_probe_entrypoint_version(spec)
    ):
        raise RuntimeError(
            "Prebuilt distributable entrypoints require a matching Windows host "
            "for release-version verification; build the distributable from source"
        )
    if (
        getattr(args, "archive_output", [])
        and getattr(args, "cargo_profile", "release") != "release"
    ):
        raise RuntimeError("Distributable archives require --cargo-profile release")
    seen_outputs: set[Path] = set()
    release_dir = getattr(args, "release_dir", None)
    release_dir = release_dir.resolve() if release_dir is not None else None
    needs_zstd = False
    for archive_output in getattr(args, "archive_output", []):
        _, resolved_output, archive_format = validate_archive_output(
            package_dir,
            archive_output,
            force=force,
            compression=compression,
        )
        if resolved_output in seen_outputs:
            raise RuntimeError(
                f"Archive output was specified more than once: {resolved_output}"
            )
        if resolved_output.parent == release_dir and any(
            char in resolved_output.name for char in "\r\n"
        ):
            raise RuntimeError(
                f"Release archive name cannot contain a line break: {resolved_output.name!r}"
            )
        seen_outputs.add(resolved_output)
        needs_zstd |= archive_format == "tar.zst"
    if needs_zstd:
        resolve_zstd_command()
    for name in ("LICENSE", "NOTICE"):
        if not (REPO_ROOT / name).is_file():
            raise RuntimeError(f"Required package input is missing: {name}")

    rg_bin = getattr(args, "rg_bin", None)
    if rg_bin is None:
        validate_bundled_ripgrep_source()
    elif rg_bin.is_file():
        # Reject explicit cross-role aliases before a build lease, Cargo
        # compilation, or dependency download can start.
        for name in SourceBuildOutputs.__dataclass_fields__:
            path = getattr(args, name, None)
            if path is not None and path.is_file() and path.samefile(rg_bin):
                raise RuntimeError(
                    f"Package roles must use distinct executables: ripgrep and {name}"
                )


def resolve_source_outputs(
    args: argparse.Namespace,
    spec: TargetSpec,
    variant: PackageVariant,
) -> SourceBuildOutputs:
    if getattr(args, "skip_build_if_present", False):
        outputs = source_outputs_from_existing(spec, variant, args.cargo_profile)
        validate_source_outputs(outputs)
        target_dir = cargo_package_target_dir(spec, args.cargo_profile)
        if not source_build_stamp_matches(
            target_dir,
            spec=spec,
            profile=args.cargo_profile,
            variant=variant,
            outputs=outputs,
            cargo=args.cargo,
            release_version=getattr(args, "release_version", None),
        ):
            raise RuntimeError(
                "--skip-build-if-present found binaries, but their content or "
                "source-build recipe stamp is missing or stale. Rebuild without "
                "--skip-build-if-present."
            )
        return outputs

    return build_source_binaries(
        spec,
        variant,
        cargo=args.cargo,
        profile=args.cargo_profile,
        entrypoint_bin=resolve_optional_input_path(
            args.entrypoint_bin,
            "prebuilt entrypoint executable",
            "--entrypoint-bin",
        ),
        code_mode_host_bin=resolve_optional_input_path(
            getattr(args, "code_mode_host_bin", None),
            "prebuilt code-mode host executable",
            "--code-mode-host-bin",
        ),
        force_rebuild=getattr(args, "force_source_rebuild", False),
        release_version=getattr(args, "release_version", None),
    )


def _release_manifest_paths(release_dir: Path, target: str) -> tuple[Path, Path]:
    return (
        release_dir / "codex-package_SHA256SUMS",
        release_dir / f"codex-package_{target}_PROVENANCE.json",
    )


def write_release_manifests(release_dir, package_dir, archive_paths):
    metadata_path = package_dir / "codex-package.json"
    snapshot = metadata_path.read_bytes()
    metadata = json.loads(snapshot.decode("utf-8"))
    paths = _release_manifest_paths(release_dir, metadata["target"])
    with publication_transaction(paths):
        _write_release_manifests(
            paths, archive_paths, metadata,
            metadata_path=metadata_path, metadata_snapshot=snapshot,
        )


def _write_release_manifests(
    paths: tuple[Path, Path],
    archive_paths: list[Path],
    metadata: dict,
    *,
    metadata_path: Path,
    metadata_snapshot: bytes,
) -> None:
    checksum_path, provenance_path = paths
    checksum_path.parent.mkdir(parents=True, exist_ok=True)
    artifacts = [
        {
            "name": path.name,
            "size": path.stat().st_size,
            "sha256": sha256_file(path),
        }
        for path in sorted(archive_paths)
    ]
    if not artifacts:
        raise RuntimeError("release output did not produce an installer archive")
    provenance = {
        "schemaVersion": 1,
        "sourceRepository": "https://github.com/ikhdark/KD4",
        "version": metadata["version"],
        "target": metadata["target"],
        "bundleId": metadata["bundleId"],
        "buildIdentity": metadata["buildIdentity"],
        "artifacts": artifacts,
    }
    # Validate the entire old manifest while holding the publication lock,
    # before staging either manifest. A stale digest for an archive being
    # replaced is expected; malformed or ambiguous existing records are not.
    new_entries = {item["name"]: item["sha256"] for item in artifacts}
    replaced_names = {os.path.normcase(name) for name in new_entries}
    checksum_entries = {
        name: digest
        for name, digest in _read_release_checksums(checksum_path).items()
        if os.path.normcase(name) not in replaced_names
    }
    checksum_entries.update(new_entries)
    if metadata_path.read_bytes() != metadata_snapshot:
        raise RuntimeError(f"Package metadata changed during release publication: {metadata_path}")
    write_text_atomically(
        provenance_path,
        json.dumps(provenance, sort_keys=True, indent=2) + "\n",
    )
    write_text_atomically(
        checksum_path,
        "".join(
            f"{digest}  {name}\n" for name, digest in sorted(checksum_entries.items())
        ),
    )


def _read_release_checksums(path: Path) -> dict[str, str]:
    entries: dict[str, str] = {}
    line_numbers: dict[str, int] = {}
    try:
        # Preserve universal newline handling and diagnose invalid UTF-8 at
        # its own row instead of failing while the text reader fills a buffer.
        manifest = path.open(encoding="utf-8", errors="surrogateescape")
    except FileNotFoundError:
        return entries
    with manifest:
        for lineno, line in enumerate(manifest, start=1):
            record = re.fullmatch(
                r"([0-9a-fA-F]{64})  ([^\udc80-\udcff]+)", line.removesuffix("\n")
            )
            if record is None:
                raise RuntimeError(f"Invalid release checksum record at {path}:{lineno}")
            digest, name = record.groups()
            key = os.path.normcase(name)
            if key in line_numbers:
                raise RuntimeError(
                    f"Duplicate release checksum name {name!r} at {path}:{lineno} "
                    f"(first recorded at line {line_numbers[key]})"
                )
            entries[name] = digest.lower()
            line_numbers[key] = lineno
    return entries


def write_text_atomically(path: Path, contents: str) -> None:
    temporary = path.with_name(f".{path.name}.{os.getpid()}.{uuid.uuid4().hex}.tmp")
    try:
        temporary.write_text(contents, encoding="utf-8", newline="\n")
        if _publication.get() is not None:
            _publication.get().activate(temporary, path, force=True)
        else:
            os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def source_outputs_from_existing(
    spec: TargetSpec,
    variant: PackageVariant,
    profile: str,
) -> SourceBuildOutputs:
    # Look where this tool's own builds write (the package lane), not the
    # shared cargo target dir — otherwise --skip-build-if-present misses the
    # previous package build or, worse, picks up stale dev-lane binaries.
    output_dir = cargo_profile_output_dir(
        spec, profile, target_dir=cargo_package_target_dir(spec, profile)
    )
    return SourceBuildOutputs(
        entrypoint_bin=output_dir / variant.entrypoint_name(spec),
        code_mode_host_bin=output_dir / spec.code_mode_host_name,
    )


@contextmanager
def timed_step(label: str, enabled: bool) -> Iterator[None]:
    started = perf_counter()
    try:
        yield
    finally:
        if enabled:
            elapsed = perf_counter() - started
            print(f"Timing {label}: {elapsed:.3f}s")


def resolve_optional_input_path(
    explicit_path: Path | None,
    description: str,
    flag_name: str,
) -> Path | None:
    if explicit_path is None:
        return None

    return resolve_input_path(explicit_path, description, flag_name)
