"""Controlled source A/B using the existing Cargo lane and frozen receipts."""
from __future__ import annotations

import argparse
from contextlib import ExitStack, chdir, contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile
import uuid

if __package__ in (None, ""):
    owner = Path(__file__).resolve()
    if owner.parent.name == "kdr_legacy":
        checkout = owner.parents[4] / "KDR"
        launcher = checkout / "scripts" / "backend"
        if (launcher / "kdr" / "__init__.py").is_file():
            sys.path[:0] = [str(checkout), str(launcher)]
        else:
            sys.path.insert(0, str(checkout / "backend"))
    else:
        sys.path.insert(0, str(owner.parents[2]))

from scripts.build import rust_build_status as cargo
from scripts.build.managed_cargo.bundle import bundle_lookup_inputs, indexed_bundle_locations
from scripts.common.atomic_json import write_json_atomic
from scripts.common.benchmark_attribution import checkout_observation, is_sha256, reconcile_checkout
from scripts.common.owned_files import owned_file, read_owned, relative_source, require_distinct_source_paths

ARMS = ("baseline", "candidate")
PAIR_FORMAT = "kdr-controlled-ab-v2"
DEFAULT_PACKAGES = ("codex-cli", "codex-code-mode-host")
BASELINE_PLAN_KEYS = ("command", "executable", "host", "source_mirror")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def load(path):
    value = json.loads(read_owned(path))
    require(isinstance(value, dict), f"not a JSON object: {path}")
    return value


def sha(path):
    with owned_file(path) as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def prepare(source, pair, changes, *, whole_checkout=False, announce=True):
    with cargo.checkout_inventory(whole_checkout):
        declaration = _prepare(source, pair, changes, whole_checkout)
    if announce:
        print(f"Apply the declared treatment only in {pair / 'candidate'}")
    return declaration


def _prepare(source, pair, changes, whole_checkout):
    source = cargo._checked_cargo_lanes_path(source)
    require(not pair.is_relative_to(source) and not source.is_relative_to(pair),
            "the pair directory and source checkout must not overlap")
    require(cargo._cargo_configs_from(source.parent) == cargo._cargo_configs_from(pair.parent),
            "pair and source need matching Cargo/rustup ancestry; place the pair beside the checkout")
    changes = [relative_source(path) for path in changes]
    require(len(set(changes)) == len(changes), "duplicate --change path")
    require_distinct_source_paths(changes)
    # Admit one coherent generation before publishing either arm. Later
    # checkout edits must not become part of (or invalidate) the sealed pair.
    before_git = checkout_observation(source)
    original = cargo._source_manifest(source, retain_contents=True, track_generation=True)
    origin = reconcile_checkout(before_git, checkout_observation(source))
    require(cargo._source_generation_matches(source, original),
            "source changed during capture; no pair was prepared")
    summary = original.summary()
    if os.path.lexists(pair):
        raise FileExistsError(f"controlled A/B destination already exists: {pair}")
    declaration = {
        "format": PAIR_FORMAT, "baseline": summary, "changes": sorted(changes),
        "origin_checkout": origin,
        "source_scope": "whole checkout" if whole_checkout else "managed Cargo source inventory",
    }
    # Stage privately on the same filesystem. A valid concurrent publication
    # is nonempty and cannot be replaced by a directory rename.
    with tempfile.TemporaryDirectory(prefix=".controlled-ab-", dir=pair.parent) as container:
        staged = Path(container) / "pair"
        staged.mkdir()
        base, candidate = (staged / arm for arm in ARMS)
        captured = cargo.sync_source_mirror(source, base, source_manifest=original, seal_capture=True)
        clone = cargo.sync_source_mirror(base, candidate)
        require(captured["entries"] == clone["entries"] == original.entries
                and all(captured[key] == clone[key] == value for key, value in summary.items())
                and cargo.source_tree_manifest(candidate) == summary,
                "isolated copies do not match the admitted source snapshot; no pair was prepared")
        write_json_atomic(staged / "pair.json", declaration, exclusive=True)
        if os.path.lexists(pair):
            raise FileExistsError(f"controlled A/B destination already exists: {pair}")
        staged.rename(pair)
    return declaration


def source_state(pair):
    sources, _ = _capture_source_state(pair)
    return sources


def _capture_source_state(pair):
    declaration = load(pair / "pair.json")
    require(declaration.get("format") == PAIR_FORMAT,
            "unsupported controlled A/B declaration; prepare a new mode-aware pair")
    with cargo.checkout_inventory(declaration.get("source_scope") == "whole checkout"):
        left, right = (cargo._source_manifest(pair / arm, track_generation=True) for arm in ARMS)
    require(left.summary() == declaration["baseline"], "baseline differs from the isolated snapshot")
    delta = {}
    for name in sorted(left.entries.keys() | right.entries.keys()):
        rows = [{"sha256": arm.entries[name], "mode": arm.modes[name]} if name in arm.entries else None
                for arm in (left, right)]
        if rows[0] != rows[1]:
            delta[name] = rows
    expected = set(declaration["changes"])
    require(set(delta) == expected, f"treatment mismatch: undeclared {sorted(set(delta) - expected)}, "
            f"unchanged {sorted(expected - set(delta))}; no controlled build started")
    return {"baseline": left.summary(), "candidate": right.summary(), "treatment": delta}, (left, right)


def plan_for(pair, *, allow_missing=False):
    sources = source_state(pair)
    try:
        plan = load(pair / "build.json")
    except FileNotFoundError:
        if allow_missing:
            return None
        raise
    require(plan["sources"] == sources, "isolated source no longer matches the controlled build plan")
    return plan


def bundle_receipt(binary, plan, arm):
    receipt_path = binary.parent / cargo.BUNDLE_RECEIPT_NAME
    raw = read_owned(receipt_path)
    receipt = json.loads(raw)
    require(isinstance(receipt, dict), f"{arm} frozen receipt is not a JSON object")
    source = plan["sources"][arm]
    entries, modes = receipt.get("sourceFiles"), receipt.get("sourceFileModes")
    require(receipt.get("version") == cargo.BUNDLE_RECEIPT_VERSION and receipt.get("exitCode") == 0
            and receipt.get("command") == plan["command"] and receipt.get("sourceManifest") == source
            and source.get("version") == 2 and isinstance(entries, dict) and isinstance(modes, dict)
            and len(entries) == source["files"] and entries.keys() == modes.keys()
            and all(type(mode) is int and 0 <= mode <= 0o7777 for mode in modes.values())
            and cargo._manifest_sha256(entries, modes) == source["sha256"],
            f"{arm} receipt does not bind the declared source and Cargo command")
    context = dict(receipt.get("buildContext") or {})
    context.pop("sourceRoot", None)
    compiler = receipt.get("rustc")
    require(isinstance(compiler, str) and compiler.startswith("rustc ") and context.get("selectedManifest")
            and isinstance(context.get("configs"), dict) and isinstance(context.get("options"), list)
            and context.get("tools"), f"{arm} receipt lacks compiler, profile or configuration identity")
    files = {}
    for artifact in receipt["binaries"]:
        name = relative_source(artifact["name"])
        require("/" not in name and name.casefold() not in {item.casefold() for item in files},
                f"invalid frozen member {name}")
        with owned_file(binary.parent / name) as handle:
            digest = hashlib.file_digest(handle, "sha256").hexdigest()
            require(digest == artifact["sha256"] and os.fstat(handle.fileno()).st_size == artifact["bytes"],
                    f"changed frozen member: {binary.parent / name}")
        files[name] = digest
    require(binary.name in files and binary.name == plan["executable"],
            f"{arm} receipt does not identify the selected executable")
    return {"receipt_sha256": hashlib.sha256(raw).hexdigest(), "files": files,
            "profile": {"rustc": compiler, "context": context, "execution": receipt.get("executionIdentity")}}


def _same_build_controls(left, right):
    if left == right:
        return True
    # Source controls which environment names are inventoried, not the values
    # supplied to Cargo. Only an equal full environment digest can authenticate
    # names that are not mentioned in both arms.
    left_context, right_context = (dict(profile["context"]) for profile in (left, right))
    left_keys = left_context.pop("compileTimeEnvironment", None)
    right_keys = right_context.pop("compileTimeEnvironment", None)
    execution = left["execution"]
    environment = execution.get("environmentSha256") if isinstance(execution, dict) else None
    return (left["rustc"] == right["rustc"] and execution == right["execution"]
            and isinstance(environment, str) and re.fullmatch(r"[0-9a-f]{64}", environment) is not None
            and left_context == right_context and isinstance(left_keys, dict) and isinstance(right_keys, dict)
            and all(left_keys[key] == right_keys[key] for key in left_keys.keys() & right_keys.keys()))


def check_profiles(proofs, executable, host=None):
    left, right = (proofs[arm] for arm in ARMS)
    require(_same_build_controls(left["profile"], right["profile"]) and left["files"].keys() == right["files"].keys(),
            "controlled arms have different build configurations, compiler identities, or inventories")
    selected = (executable,) if host is None else (executable, host)
    require(all(name in left["files"] for name in selected),
            "controlled arms do not include all selected executables")
    require(any(left["files"][name] != right["files"][name] for name in selected),
            "treatment did not change any selected executable")


def shared_baseline_path(plan):
    bundle = Path(plan["baseline_bundle"]["directory"])
    require(bundle.is_absolute(), "shared baseline bundle path must be absolute")
    return bundle / plan["executable"]


def check_shared_baseline(binary, plan, proof):
    pin = plan["baseline_bundle"]
    require(binary == shared_baseline_path(plan) and proof["receipt_sha256"] == pin["receipt_sha256"],
            "shared baseline does not match its pinned bundle and receipt")
    execution = proof["profile"]["execution"]
    require(isinstance(execution, dict) and is_sha256(execution.get("environmentSha256")),
            "shared baseline receipt lacks build environment identity")


def find_frozen_arm(pair, arm, plan, peer_proof=None, *, host=None, receipt_sha256=None):
    """Find a verified arm by pin, receipt digest, or compatible local build."""
    def check_peer(proof):
        if peer_proof is not None:
            peer = "candidate" if arm == "baseline" else "baseline"
            check_profiles({arm: proof, peer: peer_proof}, plan["executable"], host)

    if arm == "baseline" and "baseline_bundle" in plan:
        binary = shared_baseline_path(plan)
        proof = bundle_receipt(binary, plan, arm)
        check_shared_baseline(binary, plan, proof)
        require(host is None or host in proof["files"], "shared baseline receipt does not identify the selected host")
        require(receipt_sha256 is None or receipt_sha256 == proof["receipt_sha256"],
                "capture does not name the pinned shared baseline receipt")
        check_peer(proof)
        return binary, proof
    executable = plan["executable"]
    for folder in sorted((pair / "bundles" / arm).glob("*"), reverse=True):
        binary = folder / executable
        try:
            if receipt_sha256 is not None and sha(folder / cargo.BUNDLE_RECEIPT_NAME) != receipt_sha256:
                continue
            proof = bundle_receipt(binary, plan, arm)
            require(receipt_sha256 is None or receipt_sha256 == proof["receipt_sha256"],
                    f"{arm} frozen receipt changed during admission")
            require(host is None or host in proof["files"], f"{arm} receipt does not identify the selected host")
            check_peer(proof)
            return binary, proof
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"Not reusing {folder}: {error}", file=sys.stderr)
    return None


def baseline_bundle_donor(folder):
    if len(folder.parents) >= 3 and folder.parent == folder.parents[2] / "bundles" / "baseline":
        return folder.parents[2]
    return None


def select_shared_baseline(selection, pair, plan, declaration):
    selection = cargo._checked_cargo_lanes_path(selection)
    donor = baseline_bundle_donor(selection)
    bundle = selection if donor is not None else None
    donor = donor or selection
    require(not donor.is_relative_to(pair) and not pair.is_relative_to(donor),
            "the donor and new controlled pairs must not overlap")
    origin = load(donor / "pair.json")
    donor_plan = plan_for(donor) if bundle is None else load(donor / "build.json")
    require(origin.get("format") == PAIR_FORMAT
            and origin.get("source_scope") == declaration.get("source_scope")
            and origin["baseline"] == plan["sources"]["baseline"] == donor_plan["sources"]["baseline"],
            "shared baseline source snapshot or inventory scope differs")
    require(all(donor_plan.get(key) == plan.get(key) for key in BASELINE_PLAN_KEYS),
            "shared baseline build command, selected executables or source-mirror policy differs")
    host = plan.get("host")
    if bundle is not None:
        require("baseline_bundle" not in donor_plan, "select the original bundle named by the donor's baseline pin")
        binary = bundle / plan["executable"]
        proof = bundle_receipt(binary, plan, "baseline")
        require(host is None or host in proof["files"], "shared baseline receipt does not identify the selected host")
    else:
        found = find_frozen_arm(donor, "baseline", donor_plan, host=host)
        require(found is not None, "donor pair has no verified frozen baseline bundle")
        binary, proof = found
    return baseline_pin(binary, plan, proof)


def baseline_pin(binary, plan, proof):
    pin = {"directory": str(binary.parent), "receipt_sha256": proof["receipt_sha256"]}
    check_shared_baseline(binary, {**plan, "baseline_bundle": pin}, proof)
    return pin


def indexed_baseline_bundles(pair, plan, declaration):
    """Use the Cargo index for locators only; only controlled baseline arms qualify."""
    for folder in sorted(indexed_bundle_locations().values()):
        donor = baseline_bundle_donor(folder)
        if donor is None or donor.is_relative_to(pair) or pair.is_relative_to(donor):
            continue
        try:
            origin = load(donor / "pair.json")
            donor_plan = load(donor / "build.json")
            if (origin.get("format") == PAIR_FORMAT
                    and origin.get("source_scope") == declaration.get("source_scope")
                    and origin["baseline"] == plan["sources"]["baseline"] == donor_plan["sources"]["baseline"]
                    and "baseline_bundle" not in donor_plan
                    and all(donor_plan.get(key) == plan.get(key) for key in BASELINE_PLAN_KEYS)):
                yield folder
        except (OSError, ValueError, KeyError, TypeError):
            continue


def current_arm_profile(pair, plan, arm):
    source_root = pair / arm
    with chdir(source_root / "codex-rs"):
        env, context, source, execution, _ = bundle_lookup_inputs(source_root, plan["command"])
        require(source.summary() == plan["sources"][arm], f"{arm} source changed during build observation")
        rustc = cargo._rustc_identity(env, source_root / context["workingDirectory"], plan["command"])
    context.pop("sourceRoot", None)
    return {"rustc": rustc, "context": context, "execution": execution}


def automatic_baseline(pair, plan, declaration):
    folders = list(indexed_baseline_bundles(pair, plan, declaration))
    if not folders:
        return None
    executable, host = plan["executable"], plan.get("host")
    candidate = find_frozen_arm(pair, "candidate", plan, host=host)
    # A retained candidate establishes its actual build controls; otherwise
    # observe the requested compilation. This selects an experiment control,
    # not a general Cargo cache hit.
    comparison_profile = candidate[1]["profile"] if candidate else current_arm_profile(pair, plan, "baseline")
    matches = {}
    for folder in folders:
        binary = folder / executable
        try:
            proof = bundle_receipt(binary, plan, "baseline")
            if not _same_build_controls(proof["profile"], comparison_profile):
                continue
            if host is not None and host not in proof["files"]:
                continue
            if candidate is not None and proof["files"].keys() != candidate[1]["files"].keys():
                continue
            pin = baseline_pin(binary, plan, proof)
            # Source is already bound by bundle_receipt. Donors for that
            # same source must agree on the recorded controls and all members,
            # not just the selected executables or a receipt's locator/digest.
            # Cross-arm compatibility can compare partial environment inventories;
            # it is not an equivalence relation for grouping donors.
            identity = json.dumps((proof["profile"], proof["files"]), sort_keys=True)
            # folders are ordered by locator; retain the first fully verified pin.
            matches.setdefault(identity, (pin, proof))
        except (OSError, ValueError, KeyError, TypeError) as error:
            print(f"Not reusing {folder}: {error}", file=sys.stderr)
    if not matches:
        return None
    require(len(matches) == 1, "ambiguous verified baselines; pass one of these bundle directories to --baseline-from: "
            + ", ".join(pin["directory"] for pin, _ in matches.values()))
    pin, proof = next(iter(matches.values()))
    if candidate is not None:
        check_profiles({"baseline": proof, "candidate": candidate[1]}, executable, host)
    return pin


def build(pair, packages, profile, executable, *, host=None, source_mirror="always", baseline_from=None):
    declaration = load(pair / "pair.json")
    require(declaration.get("format") == PAIR_FORMAT,
            "prepare a new mode-aware controlled A/B pair to build")
    with cargo.checkout_inventory(declaration.get("source_scope") == "whole checkout"):
        return _build(pair, packages, profile, executable, host, source_mirror, baseline_from, declaration)


def common_source_mirror(pair, command, manifests):
    """Resolve one relocation policy for both new arms before sealing the plan."""
    gaps = [f"{arm}: {'; '.join(manifest.mirror_gaps)}"
            for arm, manifest in zip(ARMS, manifests) if manifest.mirror_gaps]
    if gaps:
        print(f"Using both isolated source trees without relocation ({'; '.join(gaps)}).", file=sys.stderr)
        return "never"
    mirrors_root = cargo.source_mirrors_root()
    for arm in ARMS:
        source = pair / arm
        with chdir(source / "codex-rs"):
            reason = cargo._source_mirror_skip_reason(
                "auto", command=command, repo_root=source, external=True,
                mirrors_root=mirrors_root, source_lane=None, freeze_requested=True,
            )
            if reason is None:
                env = os.environ.copy()
                env.update(cargo.local_rust_env(env, repo_root=source, which=shutil.which))
                gaps = cargo.cargo_build_context(source, command, env).get("reuseGaps", [])
                reason = "; ".join(gaps)
        if reason:
            print(f"Using both isolated source trees without relocation ({arm}: {reason}).", file=sys.stderr)
            return "never"
    return "always"


def _build(pair, packages, profile, executable, host, source_mirror, baseline_from, declaration):
    simple = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.-]*")
    require(all(simple.fullmatch(item) for item in (*packages, profile, executable))
            and (host is None or simple.fullmatch(host) and host.casefold() != executable.casefold()),
            "package, profile and executable names must be simple; a host must be a distinct executable")
    command = ["cargo", "build", "--locked", "--offline", "--profile", profile, "--bins"]
    for package in packages:
        command += ["--package", package]
    sources, manifests = _capture_source_state(pair)
    plan = {"command": command, "executable": executable, "sources": sources}
    if host is not None:
        plan["host"] = host
    path = pair / "build.json"
    existing = load(path) if path.exists() else None
    if source_mirror is None:
        source_mirror = (existing.get("source_mirror", "always") if existing is not None
                         else common_source_mirror(pair, command, manifests))
    del manifests
    if source_mirror != "always":
        plan["source_mirror"] = source_mirror
    if baseline_from is not None:
        pin = select_shared_baseline(baseline_from, pair, plan, declaration)
        previous = (existing or {}).get("baseline_bundle")
        if (previous and previous["receipt_sha256"] == pin["receipt_sha256"]
                and Path(previous["directory"]) == Path(pin["directory"])):
            pin = previous
        plan["baseline_bundle"] = pin
    elif existing is not None and "baseline_bundle" in existing:
        plan["baseline_bundle"] = existing["baseline_bundle"]
    elif existing is None and find_frozen_arm(pair, "baseline", plan, host=host) is None:
        pin = automatic_baseline(pair, plan, declaration)
        if pin is not None:
            plan["baseline_bundle"] = pin
    if existing is not None:
        require(existing == plan, "use the original sealed build plan or prepare a fresh pair")
    with ExitStack() as held:
        shared = None
        if "baseline_bundle" in plan:
            binary = shared_baseline_path(plan)
            shared = binary, hold_frozen_arm(held, binary, plan, "baseline")
        if existing is None:
            write_json_atomic(path, plan, exclusive=True)
        return build_arms(pair, plan, source_mirror, shared)


def build_arms(pair, plan, source_mirror, shared):
    command, executable, host = plan["command"], plan["executable"], plan.get("host")
    paths, proofs = {}, {}
    retained_baseline = False
    for arm in ARMS:
        require(plan_for(pair) == plan, "controlled build plan changed")
        bundles = pair / "bundles" / arm
        found = shared if arm == "baseline" and shared is not None else find_frozen_arm(
            pair, arm, plan, proofs.get("baseline"), host=host)
        if found:
            binary, proofs[arm] = found
            paths[arm] = str(binary)
            retained_baseline |= arm == "baseline"
            print(f"Reusing verified {arm} bundle {binary.parent}")
            continue
        if arm == "candidate" and retained_baseline:
            profile = current_arm_profile(pair, plan, arm)
            require(_same_build_controls(proofs["baseline"]["profile"], profile),
                    "current candidate build controls differ from the retained baseline; "
                    "restore its compiler and environment or prepare a fresh pair; Cargo was not started")
        source = pair / arm
        bundle = bundles / uuid.uuid4().hex
        with chdir(source / "codex-rs"):
            status = cargo.run_in_cargo_lane(
                repo_root=source, requested_lane="auto", command=command, freeze_bundle_dir=bundle,
                source_mirror=source_mirror, expected_source_sha256=plan["sources"][arm]["sha256"],
                # Only the controlled plan may select a nonlocal baseline.
                rebuild=(arm == "baseline"),
            )
        if status:
            return status
        proofs[arm] = bundle_receipt(bundle / executable, plan, arm)
        require(host is None or host in proofs[arm]["files"], f"{arm} receipt does not identify the selected host")
        paths[arm] = str(bundle / executable)
    require(plan_for(pair) == plan, "controlled build plan changed during compilation")
    check_profiles(proofs, executable, host)
    if shared is not None:
        require(bundle_receipt(shared[0], plan, "baseline") == shared[1],
                "shared baseline provenance changed during compilation")
    print(json.dumps(paths))
    return 0


def hold_frozen_arm(held, binary, plan, arm):
    held.enter_context(owned_file(binary.parent / cargo.BUNDLE_RECEIPT_NAME))
    proof = bundle_receipt(binary, plan, arm)
    if arm == "baseline" and "baseline_bundle" in plan:
        check_shared_baseline(binary, plan, proof)
    require(plan.get("host") is None or plan["host"] in proof["files"],
            f"{arm} receipt does not identify the selected host")
    for member in proof["files"]:
        held.enter_context(owned_file(binary.parent / member))
    return proof


@contextmanager
def bound_pair(pair, baseline, candidate, host=None, catalog=None, *, executed_host=None, expected_plan=None):
    """Hold selected members and return the acceptance-time provenance check."""
    pair = cargo._checked_cargo_lanes_path(pair)
    binaries = dict(zip(ARMS, (baseline, candidate)))
    require((host is None) == (catalog is None), "supply both host and catalog, or neither")
    selected_host = host.name if host is not None else executed_host
    hosts = {} if host is None else {"baseline": host, "candidate": candidate.parent / host.name}
    proofs = {}
    with ExitStack() as held:
        for file in (pair / "pair.json", pair / "build.json"):
            held.enter_context(owned_file(file))
        declaration = load(pair / "pair.json")
        # A selector can provide the plan it just verified. The held recheck
        # below still verifies the source and on-disk plan before yielding.
        plan = plan_for(pair) if expected_plan is None else expected_plan
        require((host is None or executed_host is None)
                and (selected_host is None or plan.get("host", selected_host) == selected_host),
                "host does not match the sealed build plan")
        if catalog is not None:
            held.enter_context(owned_file(catalog))
        catalog_sha = sha(catalog) if catalog is not None else None
        for arm in ARMS:
            binary = binaries[arm]
            proofs[arm] = hold_frozen_arm(held, binary, plan, arm)
            if host is not None:
                require(hosts[arm].parent == binary.parent and hosts[arm].name in proofs[arm]["files"],
                        f"{arm} host must be a member of the selected frozen bundle")
        check_profiles(proofs, plan["executable"], selected_host)

        def recheck():
            require(load(pair / "pair.json") == declaration and plan_for(pair) == plan
                    and (catalog is None or sha(catalog) == catalog_sha),
                    "controlled A/B source, build plan or catalog changed")
            for arm in ARMS:
                require(bundle_receipt(binaries[arm], plan, arm) == proofs[arm],
                        f"{arm} frozen provenance changed")

        recheck()
        yield {"sources": plan["sources"], "source_scope": declaration.get("source_scope"),
               "origin_checkout": declaration.get("origin_checkout"),
               **({"baseline_bundle": plan["baseline_bundle"]} if "baseline_bundle" in plan else {}),
               "receipt_sha256": {
            arm: proofs[arm]["receipt_sha256"] for arm in ARMS}}, hosts, recheck


def planned_build_options(pair, *, packages, profile, executable, source_mirror, default_packages,
                          default_executable, host=None, host_for_packages=None):
    """Use the sealed settings when retrying, unless explicitly supplied."""
    try:
        plan = load(pair / "build.json")
    except FileNotFoundError:
        plan = None

    settings = {"packages": default_packages, "profile": "dev", "executable": default_executable,
                "source_mirror": None}
    if plan is not None:
        command = plan["command"]
        require(isinstance(command, list) and len(command) >= 7
                and command[:5] == ["cargo", "build", "--locked", "--offline", "--profile"]
                and command[6] == "--bins" and command[7::2] == ["--package"] * len(command[8::2]),
                "cannot recover settings from the controlled build plan")
        settings.update(packages=command[8::2], profile=command[5], executable=plan["executable"],
                        source_mirror=plan.get("source_mirror", "always"))

    overrides = {"packages": packages, "profile": profile, "executable": executable, "source_mirror": source_mirror}
    settings.update({key: value for key, value in overrides.items() if value is not None})
    if host is None:
        if plan is not None and (packages is None or host_for_packages is None):
            host = plan.get("host")
        elif host_for_packages is not None:
            host = host_for_packages(settings["packages"])
    return {**settings, "host": host}


def add_baseline_argument(parser):
    parser.add_argument("--baseline-from", type=Path, metavar="PAIR_OR_BUNDLE",
                        help="pin a verified baseline by donor pair or exact frozen bundle directory")


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    capture = commands.add_parser("prepare", help="isolate both arms without compiling")
    capture.add_argument("--source", type=Path, required=True)
    capture.add_argument("--change", action="append", required=True)
    capture.add_argument("--whole-checkout", action="store_true", help="include root checkout files in the treatment seal")
    compilation = commands.add_parser("build", help="validate exact source treatment before either managed build")
    compilation.add_argument("--package", action="append")
    compilation.add_argument("--profile")
    compilation.add_argument("--executable")
    compilation.add_argument("--host", help="also qualify treatment of this paired frozen executable")
    compilation.add_argument("--source-mirror", choices=("always", "never"),
                             help="override automatic relocation or the sealed setting")
    add_baseline_argument(compilation)
    for sub in (capture, compilation):
        sub.add_argument("--pair", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        pair = cargo._checked_cargo_lanes_path(args.pair)
        if args.action == "prepare":
            prepare(args.source, pair, args.change, whole_checkout=args.whole_checkout)
            return 0
        options = planned_build_options(
            pair, packages=args.package, profile=args.profile, executable=args.executable, source_mirror=args.source_mirror,
            default_packages=DEFAULT_PACKAGES, default_executable="codex.exe",
            host=args.host,
        )
        return build(pair, **options, baseline_from=args.baseline_from)
    except (OSError, ValueError, RuntimeError, KeyError, TypeError) as error:
        print(f"Controlled A/B refused: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
