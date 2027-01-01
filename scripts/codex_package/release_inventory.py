"""Bind release signing and publication to the two prepared Windows packages."""

import argparse
import json
import os
import shutil
import stat
import sys
import tarfile
import tempfile
from contextlib import ExitStack, contextmanager
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from scripts.build.package_cargo import source_tree_fingerprint
from scripts.codex_package import cli, layout
from scripts.codex_package.targets import PackageInputs
from scripts.codex_package.targets import BINARY_TARGETS, PACKAGE_VARIANTS, REPO_ROOT, TARGET_SPECS
from scripts.codex_package.version import SEMANTIC_VERSION
from scripts.common.file_digest import sha256_file
from scripts.common.generated_output_lock import exclusive_file_lock
from scripts.common.process_owner import check_output_owned, run_owned

REPOSITORY = "ikhdark/KD4"
BUNDLE = ".sigstore.json"
ARCHIVES = {target: f"codex-package-{target}.tar.gz" for target in BINARY_TARGETS}


def _unique_fields(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate release metadata field")
    return result


def _archive_identity(archive: Path, target: str, version: str, source: dict) -> dict:
    # validate_package_dir probes the host entrypoint. Never run untrusted archive code:
    # rebuild the canonical inventory and bundle from whitelisted input bytes instead.
    variant = PACKAGE_VARIANTS["codex"]
    spec = TARGET_SPECS[target]
    roles = layout.package_file_roles(variant=variant, spec=spec)
    directories = {"bin", "codex-resources", "codex-path"}
    expected = directories | roles.keys() | {"codex-package.json"}
    with tempfile.TemporaryDirectory(dir=archive.parent.parent) as work:
        root = Path(work)
        with tarfile.open(archive, "r:gz") as package:
            for member in package:
                if member.name not in expected:
                    raise ValueError(f"Unexpected or duplicate member of {archive.name}: {member.name}")
                expected.remove(member.name)
                if member.name in directories:
                    if not member.isdir():
                        raise ValueError(f"Not a package directory: {member.name}")
                    continue
                if not member.isfile():
                    raise ValueError(f"Not a regular package file: {member.name}")
                # Only names owned by layout, never archive paths, reach the filesystem.
                dest = root / roles.get(member.name, "metadata")
                with package.extractfile(member) as stream, dest.open("xb") as output:
                    shutil.copyfileobj(stream, output)
        if expected:
            raise ValueError(f"Missing members of {archive.name}: {sorted(expected)}")

        canonical = root / "canonical"
        canonical.mkdir()
        layout.build_package_dir(
            canonical, version, variant, spec,
            PackageInputs(root / "entrypoint", root / "code-mode-host", root / "ripgrep"),
            build_identity={"packagingSource": source},
        )
        metadata = json.loads((canonical / "codex-package.json").read_bytes())
        actual = json.loads(
            (root / "metadata").read_text(encoding="utf-8"), object_pairs_hook=_unique_fields
        )
        if json.dumps(actual, sort_keys=True) != json.dumps(metadata, sort_keys=True):
            raise ValueError(f"Invalid package identity or inventory in {archive.name}")
        for entry in metadata["files"]:
            role = entry["role"]
            if role in {"license", "notice"} and sha256_file(root / role) != entry["sha256"]:
                raise ValueError(f"Invalid {role} in {archive.name}")
        layout.validate_pe_targets(canonical, metadata["files"], spec)
        return metadata


def _validate_packages(directory: Path, version: str, digests: dict[str, str]) -> None:
    checksums, _ = cli._release_manifest_paths(directory, BINARY_TARGETS[0])
    expected_hashes = {name: digests[name] for name in ARCHIVES.values()}
    if cli._read_release_checksums(checksums) != expected_hashes:
        raise ValueError("Release checksums do not match exactly the prepared archives")
    source = source_tree_fingerprint()
    if source.get("status") != "ok":
        raise ValueError(f"Cannot verify release source: {source}")
    for target, name in ARCHIVES.items():
        archive = directory / name
        _, provenance = cli._release_manifest_paths(directory, target)
        metadata = _archive_identity(archive, target, version, source)
        expected = {
            "schemaVersion": 1,
            "sourceRepository": f"https://github.com/{REPOSITORY}",
            "version": version,
            "target": target,
            "bundleId": metadata["bundleId"],
            "buildIdentity": metadata["buildIdentity"],
            "artifacts": [{"name": name, "size": archive.stat().st_size, "sha256": digests[name]}],
        }
        actual = json.loads(
            provenance.read_text(encoding="utf-8"), object_pairs_hook=_unique_fields
        )
        if (
            actual != expected
            or type(actual["schemaVersion"]) is not int
            or type(actual["artifacts"][0]["size"]) is not int
        ):
            raise ValueError(f"Release provenance does not match {name}")


def _require_regular(path: Path) -> None:
    info = cli._publication_stat(path)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise ValueError(f"Expected a regular, unaliased release file: {path}")


@contextmanager
def release_snapshot(directory: Path, version: str, *, signed: bool):
    """Keep package writers out and pass only a verified byte snapshot to external tools."""
    if not SEMANTIC_VERSION.fullmatch(version):
        raise ValueError("Expected a semantic release version")
    cli._publication_stat(directory)
    assets = {directory / name for name in ARCHIVES.values()}
    for target in BINARY_TARGETS:
        assets.update(cli._release_manifest_paths(directory, target))
    bundles = {path.name + BUNDLE for path in assets}
    locks = [cli._publication_lock_path(path) for path in sorted(assets, key=str)]
    with ExitStack() as stack:
        for lock in locks:
            try:
                _require_regular(lock)
            except FileNotFoundError:
                pass
            stack.enter_context(exclusive_file_lock(lock))
        names = {path.name for path in assets}
        allowed = names | bundles | {path.name for path in locks}
        entries = {path.name: path for path in directory.iterdir()}
        for path in entries.values():
            if path.name not in allowed:
                raise ValueError(f"Unexpected release entry: {path.name}")
            _require_regular(path)
        required = names | bundles if signed else names
        missing = required - entries.keys()
        if missing:
            raise ValueError(f"Missing release assets: {sorted(missing)}")
        stage = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=directory.parent)))
        for name in sorted(required):
            shutil.copyfile(directory / name, stage / name)
        digests = {name: sha256_file(stage / name) for name in sorted(required)}
        _validate_packages(stage, version, digests)
        yield stage, sorted(names), digests


def verify_uploaded(release: dict, tag: str, digests: dict[str, str]) -> None:
    assets = release.get("assets")
    if release.get("tag_name") != tag or not isinstance(assets, list):
        raise ValueError(f"Could not verify published release {tag}")
    remaining = digests.copy()
    for asset in assets:
        name = asset.get("name")
        digest = remaining.pop(name, None)
        if (
            digest is None
            or asset.get("state") != "uploaded"
            or asset.get("digest") != f"sha256:{digest}"
        ):
            raise ValueError(f"Unexpected or unverified published asset: {name}")
    if remaining:
        raise ValueError(f"Missing published assets: {sorted(remaining)}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("sign", "publish"))
    parser.add_argument("version")
    args = parser.parse_args()
    directory = REPO_ROOT / "_build" / "release" / args.version
    with release_snapshot(directory, args.version, signed=args.action == "publish") as snapshot:
        stage, names, digests = snapshot
        if args.action == "sign":
            for name in names:
                run_owned(
                    [
                        "cosign", "sign-blob", "--yes", "--bundle", stage / (name + BUNDLE),
                        stage / name,
                    ],
                    check=True,
                )
            for name in names:
                (stage / (name + BUNDLE)).replace(directory / (name + BUNDLE))
            return

        for name in names:
            run_owned(
                [
                    "cosign", "verify-blob", "--bundle", stage / (name + BUNDLE),
                    "--certificate-identity", os.environ["CODEX_RELEASE_CERTIFICATE_IDENTITY"],
                    "--certificate-oidc-issuer", os.environ["CODEX_RELEASE_OIDC_ISSUER"],
                    stage / name,
                ],
                check=True,
            )
        tag = f"rust-v{args.version}"
        run_owned(
            [
                "gh", "release", "create", tag, *digests,
                "--repo", REPOSITORY, "--verify-tag", "--title", tag,
            ],
            cwd=stage,
            check=True,
        )
        # The REST release asset records include SHA-256, unlike name-only CLI projections.
        response = check_output_owned(["gh", "api", f"repos/{REPOSITORY}/releases/tags/{tag}"])
        verify_uploaded(json.loads(response, object_pairs_hook=_unique_fields), tag, digests)


if __name__ == "__main__":
    main()
