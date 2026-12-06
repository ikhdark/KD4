"""Collect check-only Cargo input evidence; never authorize watcher filtering."""

import hashlib
import json
import os
from pathlib import Path
import re
import stat

from scripts.build.cargo_check_events import ControlPathWatch

_MAX_UNITS = 256
_MAX_DEP_INFO_BYTES = 256 * 1024
_MAX_INPUTS_PER_UNIT = 4096
_MAX_RETAINED_UNIT_BYTES = 8 * 1024 * 1024
_MAX_CONTROL_PATHS = 128
_MAX_CONTROL_FILE_BYTES = 2 * 1024 * 1024
_MAX_CONTROL_TOTAL_BYTES = 8 * 1024 * 1024
_HASHED_RMETA = re.compile(r"lib(.+)-([0-9a-f]+)\.rmeta\Z")


def _make_words(text):
    """Handle Cargo's escaped spaces without treating Windows separators as escapes."""
    words = []
    word = []
    i = 0
    while i < len(text):
        char = text[i]
        i += 1
        if char == "\\" and i < len(text) and text[i] in " #":
            word.append(text[i])
            i += 1
        elif char in " \t":
            if word:
                words.append("".join(word))
                word.clear()
        elif char in "$#":
            raise ValueError("unsupported dep-info token")
        else:
            word.append(char)
    if word:
        words.append("".join(word))
    return words


def _absolute_identity(path):
    return os.path.normcase(os.path.normpath(path))


def _dep_inputs(artifact, source, bases):
    name = _HASHED_RMETA.fullmatch(artifact.name)
    if name is None:
        raise ValueError("no directly identified check-only artifact")
    path = artifact.with_name(f"{name[1]}-{name[2]}.d")
    with path.open("rb") as stream:
        raw = stream.read(_MAX_DEP_INFO_BYTES + 1)
    if len(raw) > _MAX_DEP_INFO_BYTES:
        raise ValueError("unit dep-info exceeded its observation bound")
    matching = []
    for line in raw.decode("utf-8").splitlines():
        if not line or line.startswith("#"):
            continue
        if line.endswith("\\"):
            raise ValueError("unsupported continued dep-info rule")
        output, separator, tail = line.partition(": ")
        if not separator or "$" in output:
            continue
        output = Path(output.replace(r"\ ", " "))
        if output.is_absolute() and _absolute_identity(output) == _absolute_identity(artifact):
            matching.append(_make_words(tail))
    if len(matching) != 1 or not matching[0] or len(matching[0]) > _MAX_INPUTS_PER_UNIT:
        raise ValueError("unit dep-info has no single bounded rule for the emitted artifact")

    inputs = [Path(item) for item in matching[0]]
    if any(not item.is_absolute() for item in inputs):
        # The compiler-artifact gives the source anchor, not the rustc cwd.
        # Only accept a relative interpretation with an unambiguous anchor.
        relative = [item for item in inputs if not item.is_absolute()]
        candidates = {
            base for base in bases
            if any(_absolute_identity(base / item) == _absolute_identity(source) for item in relative)
        }
        if len(candidates) != 1:
            raise ValueError("relative prerequisite base could not be bound to the Cargo source")
        base = candidates.pop()
        inputs = [base / item for item in inputs]
    if not any(_absolute_identity(item) == _absolute_identity(source) for item in inputs):
        raise ValueError("exact Cargo target source is absent from the matched rule")
    # Report lexical paths: canonical paths alone would hide alias mutations.
    return path, hashlib.sha256(raw).hexdigest(), sorted({os.path.normpath(item) for item in inputs})


def _control_paths(cwd, repo_root, context, env):
    """Include both preferred and shadowed filenames, even when absent."""
    working_dir = repo_root / context["workingDirectory"]
    paths = set()
    cargo_home = cwd / Path(
        env.get("CARGO_HOME") or (Path(env.get("HOME") or env.get("USERPROFILE") or Path.home()) / ".cargo")
    )
    manifests = {cwd, working_dir}
    selected = context.get("selectedManifest")
    if selected is not None:
        manifest = repo_root / selected
        paths.add(manifest)
        manifests.add(manifest.parent)
    for start in {cwd, working_dir}:
        for directory in (start, *start.parents):
            paths.update(directory / name for name in
                         ("rust-toolchain", "rust-toolchain.toml", ".cargo/config", ".cargo/config.toml"))
    for start in manifests:
        for directory in (start, *start.parents):
            paths.update(directory / name for name in ("Cargo.toml", "Cargo.lock"))
    paths.update(cargo_home / name for name in ("config", "config.toml"))
    # Observed explicit --config file operands can live outside these ancestors.
    paths.update(repo_root / path for path in context.get("configs", {}))
    return sorted({str(path.absolute()) for path in paths})


def _stamp(info):
    return [info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns]


def _capture_controls(paths):
    rows = {}
    remaining = _MAX_CONTROL_TOTAL_BYTES
    for key in paths:
        path = Path(key)
        try:
            link_before = path.lstat()
        except FileNotFoundError:
            rows[key] = {"state": "absent"}
            continue
        except OSError:
            rows[key] = {"state": "unknown"}
            continue
        try:
            resolved = path.resolve(strict=True)
            observed = resolved.stat()
            limit = min(remaining, _MAX_CONTROL_FILE_BYTES)
            if not stat.S_ISREG(observed.st_mode) or observed.st_size > limit:
                raise ValueError("unsupported or oversized control")
            with resolved.open("rb") as stream:
                opened = os.fstat(stream.fileno())
                # On Windows stat and fstat may report different ctime for
                # the same unchanged file. Compare ctime within each API only.
                if _stamp(opened)[:-1] != _stamp(observed)[:-1]:
                    raise ValueError("control changed before read")
                data = stream.read(limit + 1)
                after = os.fstat(stream.fileno())
            remaining -= len(data)
            if (
                len(data) != observed.st_size
                or _stamp(after) != _stamp(opened)
                or _stamp(path.lstat()) != _stamp(link_before)
                or path.resolve(strict=True) != resolved
                or _stamp(resolved.stat()) != _stamp(observed)
            ):
                raise ValueError("control changed during read")
            rows[key] = {
                "state": "present",
                "resolvedPath": str(resolved),
                "identity": _stamp(observed),
                "sha256": hashlib.sha256(data).hexdigest(),
            }
        except (OSError, RuntimeError, ValueError):
            rows[key] = {"state": "unknown"}
    return rows


class CheckInputTracker:
    def __init__(self, cwd, target_dir, context, capture_id, command, *, repo_root, env, relocated):
        self.cwd = cwd
        self.target_dir = target_dir.resolve()
        self.build_context_sha256 = hashlib.sha256(
            json.dumps(context, sort_keys=True, separators=(",", ":")).encode("utf-8")
        ).hexdigest()
        self.invocation_sha256 = hashlib.sha256(
            json.dumps(command, separators=(",", ":")).encode("utf-8")
        ).hexdigest()
        self.config_paths = sorted(context.get("configs", {}))
        self.selected_manifest = context.get("selectedManifest")
        self.capture_id = capture_id
        self.units = []
        self.gaps = set()
        self.artifact_count = 0
        self.unit_evidence_bytes = 0
        self.unit_evidence_omitted = 0
        self.terminal_success = False
        # The resource owner still rewrites jobs and environment before launch.
        self.launch_env_sha256 = hashlib.sha256(
            json.dumps(env, sort_keys=True, separators=(",", ":")).encode("utf-8")
        ).hexdigest()
        self.control_paths = None
        self.control_watch = None
        self.controls_before = None
        self.controls_summary = {"status": "unobserved", "eventWatch": {"status": "unobserved"}}
        if relocated:
            self.gaps.add("control paths for a relocated build are not yet bound")
        else:
            try:
                paths = _control_paths(cwd, repo_root, context, env)
                if len(paths) > _MAX_CONTROL_PATHS:
                    self.gaps.add("control path observation limit exceeded")
                else:
                    self.control_paths = paths
            except (OSError, RuntimeError, ValueError):
                self.gaps.add("control path discovery failed")

    def start_controls(self):
        if self.control_paths is None:
            return
        self.control_watch = ControlPathWatch(self.control_paths)
        self.control_watch.start()
        # All notifications must be registered before this first snapshot.
        self.controls_before = _capture_controls(self.control_paths)

    def close(self):
        if self.control_watch is not None:
            self.control_watch.close()

    def finish_controls(self):
        before = self.controls_before
        if before is None:
            return
        after = _capture_controls(before)
        events = self.control_watch.finish()
        if events["status"] == "changed":
            self.gaps.add("a watched control directory reported a change during Cargo check")
        elif events["status"] != "no_notifications_observed":
            self.gaps.add("control directory event coverage was unavailable")
        unknown = [path for path in before
                   if before[path]["state"] == "unknown" or after[path]["state"] == "unknown"]
        changed = [path for path in before if before[path] != after[path] and path not in unknown]
        if unknown:
            self.gaps.add("control path state was unknown")
        if changed:
            self.gaps.add("control path state changed during Cargo check")
        self.controls_summary = {
            "status": "unknown" if unknown else "changed" if changed else "matched_at_endpoints",
            "eventWatch": events,
            "changedPaths": changed,
            "unknownPaths": unknown,
            "before": before,
            "after": after,
        }

    def observe(self, message):
        reason = message.get("reason")
        if reason == "build-finished":
            self.terminal_success = message.get("success") is True
        elif reason == "build-script-executed":
            self.gaps.add("build-script inputs are not certified")
        elif reason == "compiler-artifact":
            self.artifact_count += 1
            if self.artifact_count > _MAX_UNITS:
                self.unit_evidence_omitted += 1
                self.gaps.add("compiler-artifact observation limit exceeded")
            elif self.unit_evidence_bytes >= _MAX_RETAINED_UNIT_BYTES:
                self.unit_evidence_omitted += 1
                self.gaps.add("compiler-artifact evidence byte limit exceeded")
            else:
                self._observe_unit(message)

    def _observe_unit(self, message):
        try:
            target = message["target"]
            if not isinstance(target, dict) or not isinstance(target.get("kind"), list):
                raise ValueError("invalid Cargo target")
            if any(kind in {"custom-build", "proc-macro"} for kind in target["kind"]):
                raise ValueError("build-time Rust execution inputs are not certified")
            package = message["package_id"]
            names = message["filenames"]
            if not isinstance(package, str) or not isinstance(names, list):
                raise ValueError("invalid Cargo unit identity")
            artifacts = [Path(name) for name in names
                         if isinstance(name, str) and _HASHED_RMETA.fullmatch(Path(name).name)]
            if len(artifacts) != 1:
                raise ValueError("no directly identified check-only artifact")
            artifact = artifacts[0]
            if not artifact.is_absolute() or not artifact.resolve().is_relative_to(self.target_dir):
                raise ValueError("observed artifact is outside the reserved target directory")
            source = Path(target["src_path"])
            manifest = Path(message["manifest_path"])
            if not source.is_absolute() or not manifest.is_absolute():
                raise ValueError("Cargo unit source or manifest is not absolute")
            sidecar, digest, inputs = _dep_inputs(artifact, source, {self.cwd, manifest.parent})
            unit = {
                "packageId": package,
                "manifestPath": str(manifest),
                "target": target.get("name"),
                "features": message.get("features"),
                "profile": message.get("profile"),
                "fresh": message.get("fresh"),
                "cargoArtifact": str(artifact),
                "depInfoPath": str(sidecar),
                "depInfoSha256": digest,
                "observedInputs": inputs,
            }
            size = len(json.dumps(unit, separators=(",", ":")).encode("ascii"))
            if self.unit_evidence_bytes + size > _MAX_RETAINED_UNIT_BYTES:
                self.unit_evidence_omitted += 1
                self.gaps.add("compiler-artifact evidence byte limit exceeded")
                return
            self.units.append(unit)
            self.unit_evidence_bytes += size
        except (OSError, RuntimeError, KeyError, TypeError, ValueError) as error:
            self.gaps.add(str(error) if isinstance(error, ValueError) and not isinstance(error, UnicodeError)
                          else "unit dep-info could not be read or matched")

    def summary(self, exit_code):
        if exit_code != 0 or not self.terminal_success:
            self.gaps.add("no successful Cargo terminal record")
        if not self.artifact_count:
            self.gaps.add("no Cargo compiler-artifact records")
        return {
            "schemaVersion": 1,
            "captureId": self.capture_id,
            "cwd": str(self.cwd),
            "targetDir": str(self.target_dir),
            "buildContextSha256": self.build_context_sha256,
            "invocationIdentityScope": "runner_inputs_before_resource_and_process_owner_rewrites",
            "invocationSha256": self.invocation_sha256,
            "runnerEnvironmentSha256": self.launch_env_sha256,
            "controlInputs": self.controls_summary,
            "configPaths": self.config_paths,
            "selectedManifest": self.selected_manifest,
            "cargoTerminalSuccess": exit_code == 0 and self.terminal_success,
            "compilerArtifacts": self.artifact_count,
            "artifactEvidenceOmittedByLimit": self.unit_evidence_omitted,
            "observedUnits": self.units,
            "gaps": sorted(self.gaps),
            # Control directory notifications do not cover all source inputs
            # or certify the build graph. Do not admit restart filtering.
            "coverage": "unit_and_control_observations_only",
            "restartFilteringEligible": False,
        }
