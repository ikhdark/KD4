"""Windows regression tests for the KD4 Cargo evidence runner."""
from __future__ import annotations

from contextlib import redirect_stdout
from io import BytesIO
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from scripts.build import rust_build_status as runner


class CargoEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.folder = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="kd4e-")))

    def test_qualified_capture_authenticates_toml_bytes_and_memoizes_summary(self):
        cargo = self.folder / "Cargo.toml"
        cargo.write_text('[package]\nname = "x"\nversion = "0.1.0"\n', encoding="utf-8")
        selected = runner._cargo_source_layout(self.folder, None)
        source = self.folder / "src"
        source.mkdir()
        (source / "lib.rs").write_text("pub fn f() {}\n", encoding="utf-8")
        before = runner._source_manifest(self.folder, qualify=True, _layout=selected)
        self.assertEqual(before.gaps, [])
        first = before.summary()
        first["sha256"] = "not caller-owned"
        with patch.object(runner.hashlib, "sha256", side_effect=AssertionError("rehash")):
            self.assertNotEqual(first, before.summary())
        cargo.write_text(cargo.read_text(encoding="utf-8") + '[dependencies]\ny = "1"\n', encoding="utf-8")
        after = runner._source_manifest(self.folder, qualify=True, _layout=selected)
        self.assertNotEqual(before.summary(), after.summary())
        self.assertTrue(any("changed during source capture" in gap for gap in after.gaps), after.gaps)

    @unittest.skipUnless(os.name == "nt", "the digest record is Windows-only")
    def test_unchanged_files_are_not_read_again_and_every_change_is(self):
        root, mirror = self.folder / "live", self.folder / "mirror"
        (root / "src").mkdir(parents=True)
        (root / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.1.0"\n', encoding="utf-8")
        source = root / "src/lib.rs"
        source.write_text("pub fn f() {}\n", encoding="utf-8")
        self.enterContext(patch.dict(os.environ, {runner.SOURCE_MIRRORS_ROOT_ENV: str(self.folder / "m")}))

        def plain(path):
            with patch.object(runner, "SOURCE_DIGESTS_MIN_FILES", 10 ** 9):
                return runner.source_tree_manifest(path)

        self.enterContext(patch.object(runner, "SOURCE_DIGESTS_MIN_FILES", 0))
        first = runner.source_tree_manifest(root)
        self.assertEqual(first, plain(root))
        with patch.object(runner, "_read_source_bytes", side_effect=AssertionError("read again")):
            self.assertEqual(runner.source_tree_manifest(root), first)
        # Same size, new modification time: the recorded digest no longer stands.
        source.write_text("pub fn g() {}\n", encoding="utf-8")
        os.utime(source, ns=(source.stat().st_atime_ns, source.stat().st_mtime_ns + 1_000_000))
        changed = runner.source_tree_manifest(root)
        self.assertNotEqual(changed, first)
        self.assertEqual(changed, plain(root))

        runner.sync_source_mirror(root, mirror)
        with patch.object(runner, "_read_source_bytes", side_effect=AssertionError("read again")):
            again = runner.sync_source_mirror(root, mirror)
        self.assertEqual((again["written"], again["sha256"]), (0, changed["sha256"]))
        # A mirror file that moved is restored from the source.
        (mirror / "src/lib.rs").write_text("pub fn tampered() {}\n", encoding="utf-8")
        self.assertEqual(runner.sync_source_mirror(root, mirror)["written"], 1)
        self.assertEqual((mirror / "src/lib.rs").read_bytes(), source.read_bytes())
        self.assertEqual(plain(mirror), plain(root))

    def test_mirror_sync_writes_the_hashed_bytes_and_drops_files_removed_meanwhile(self):
        root, mirror = self.folder / "live", self.folder / "mirror"
        (root / "src").mkdir(parents=True)
        (root / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.1.0"\n', encoding="utf-8")
        (root / "src/lib.rs").write_text("pub fn f() {}\n", encoding="utf-8")
        (root / "src/extra.rs").write_text("pub fn g() {}\n", encoding="utf-8")
        first = runner.sync_source_mirror(root, mirror)
        self.assertEqual((first["written"], first["removed"], first["files"]), (3, 0, 3))
        self.assertEqual(first["manifest"].summary(), runner._source_manifest(mirror).summary())
        self.assertEqual(first["manifest"].summary(), runner._source_manifest(root).summary())
        # Another session rewrites one file and removes another between the
        # inventory and the read: the mirror must hold what the manifest records.
        (root / "src/lib.rs").write_text("pub fn f() -> u8 { 2 }\n", encoding="utf-8")
        read = runner._read_source_bytes
        with patch.object(runner, "_read_source_bytes",
                          side_effect=lambda path: None if path.name == "extra.rs" else read(path)):
            second = runner.sync_source_mirror(root, mirror)
        self.assertEqual((second["written"], second["removed"], second["files"]), (1, 1, 2))
        self.assertNotIn("src/extra.rs", second["entries"])
        self.assertFalse((mirror / "src/extra.rs").exists())
        self.assertEqual((mirror / "src/lib.rs").read_bytes(), (root / "src/lib.rs").read_bytes())
        self.assertEqual(second["manifest"].summary(), runner._source_manifest(mirror).summary())
        self.assertIsNone(runner._read_source_bytes(root / "src/absent.rs"))

    def test_inventory_names_match_paths_below_the_root(self):
        root = self.folder / "live"
        (root / "src/deep/er").mkdir(parents=True)
        (root / "target/debug").mkdir(parents=True)
        (root / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.1.0"\n', encoding="utf-8")
        for name in ("src/lib.rs", "src/deep/a.rs", "src/deep/er/b.rs", "target/debug/skipped.rs"):
            (root / name).write_text("\n", encoding="utf-8")
        files = runner.source_tree_files(root)
        self.assertEqual(sorted(files), ["Cargo.toml", "src/deep/a.rs", "src/deep/er/b.rs", "src/lib.rs"])
        self.assertEqual({name: path.relative_to(root).as_posix() for name, path in files.items()},
                         {name: name for name in files})

    def test_empty_store_stops_before_source_or_rustc_probe(self):
        index = self.folder / "bundle-index.jsonl"
        for create in (False, True):
            if create:
                index.touch()
            decisions = []
            with (
                patch.object(runner, "bundle_index_path", return_value=index),
                patch.object(runner, "cargo_build_context", side_effect=AssertionError("context")),
                patch.object(runner, "_source_manifest", side_effect=AssertionError("source")),
                patch.object(runner, "_rustc_identity", side_effect=AssertionError("compiler")),
            ):
                self.assertEqual(runner.find_reusable_bundle(
                    repo_root=self.folder, command=["cargo", "build"], decisions=decisions,
                ), (None, 0))
            self.assertEqual(decisions[0]["gate"], "bundle_index")

    def test_index_verifies_newest_only_and_retries_corrupt_or_path_escape(self):
        index = self.folder / "bundle-index.jsonl"
        bundle_root = self.folder / "bundles"
        template = {
            "version": runner.BUNDLE_RECEIPT_VERSION, "exitCode": 0,
            "sourceClosureVersion": runner.SOURCE_CLOSURE_VERSION,
            "buildEnvironmentSha256": "environment",
            "command": ["cargo", "build"], "buildContext": {"config": "settings"},
            "sourceManifest": {"sha256": "source"}, "rustc": "rustc -vV",
        }
        key = runner._reuse_key(template)
        rows = []
        for ordinal in range(2):
            bundle = self.folder / str(ordinal)
            bundle.mkdir()
            binary = bundle / "test.exe"
            binary.write_bytes(b"a valid sample")
            receipt = {
                **template, "createdUtc": f"2026-12-0{ordinal + 1}T00:00:00Z",
                "binaries": [{"name": binary.name, "sha256": runner._file_sha256(binary)}],
            }
            (bundle / runner.BUNDLE_RECEIPT_NAME).write_text(json.dumps(receipt), encoding="utf-8")
            rows.append({"key": key, "bundle": str(bundle)})
        rows.extend({"key": "other", "bundle": str(self.folder / str(i))} for i in range(200, 300))
        index.write_text("\n".join(json.dumps(row) for row in rows) + "\n", encoding="utf-8")
        old, new = self.folder / "0/test.exe", self.folder / "1/test.exe"
        outside = self.folder / "another.exe"
        outside.write_bytes(new.read_bytes())
        with (
            patch.object(runner, "bundle_index_path", return_value=index),
            patch.object(runner, "bundle_store_root", return_value=bundle_root),
            patch.object(runner, "_file_sha256", wraps=runner._file_sha256) as hashes,
        ):
            decisions = []
            self.assertEqual(runner._newest_indexed_bundle(key, decisions)[0], new.parent)
            self.assertEqual([call.args[0] for call in hashes.call_args_list], [new])
            self.assertEqual(runner._cache_evidence_summary({"decisions": decisions})[
                "decisionCounts"]["indexed_reuse_key:mismatch"], 100)
            self.assertEqual(len(decisions), 2)
            new.write_bytes(b"corrupt")
            hashes.reset_mock()
            self.assertEqual(runner._newest_indexed_bundle(key)[0], old.parent)
            self.assertEqual([call.args[0] for call in hashes.call_args_list], [new, old])
            receipt_path = new.parent / runner.BUNDLE_RECEIPT_NAME
            receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
            receipt["binaries"][0]["name"] = "../another.exe"
            receipt_path.write_text(json.dumps(receipt), encoding="utf-8")
            hashes.reset_mock()
            self.assertEqual(runner._newest_indexed_bundle(key)[0], old.parent)
            self.assertEqual([call.args[0] for call in hashes.call_args_list], [old])

    def test_event_reader_respects_binary_stdout_boundary_and_keeps_drift_conservative(self):
        manifest = self.folder / "Cargo.toml"
        binary = self.folder / "test.exe"
        messages = self.folder / "messages"
        binary.with_suffix(".d").write_text(f"{binary.as_posix()}: {manifest.as_posix()}\n", encoding="utf-8")
        program_stdout = b'\x80\x00{"reason":"compiler-artifact"}\r\n'
        messages.write_bytes(b"".join((json.dumps(row) + "\n").encode("utf-8") for row in [
            {"reason": "compiler-artifact", "executable": str(binary), "fresh": False},
            {"reason": "build-finished", "success": True},
        ]) + program_stdout)
        output, evidence, freshness = type("Output", (), {"buffer": BytesIO()})(), {}, {}
        with redirect_stdout(output):
            files = runner._cargo_executables(
                messages, freshness, input_evidence=evidence, forward_stdout=True, retain_artifacts=False,
            )
        self.assertEqual(output.buffer.getvalue(), program_stdout)
        self.assertEqual(files, [binary])
        self.assertEqual(freshness["artifactCounts"], {"fresh": 0, "notFresh": 1, "unknown": 0})
        self.assertNotIn("artifacts", freshness)
        self.assertTrue(evidence["finished"])
        changed, why = runner._compiled_input_drift(self.folder, ["unrelated.rs"], evidence, files)
        self.assertEqual(changed, ["unrelated.rs"], why)
        self.assertIn("manifest", why)

    def test_check_input_byte_limit_is_reported_without_claiming_complete_coverage(self):
        from scripts.build import cargo_check_inputs as inputs
        root = self.folder
        artifact = root / "libsample-0123.rmeta"
        manifest = root / "Cargo.toml"
        tracker = inputs.CheckInputTracker(root, root, {}, "test", ["cargo", "check"],
                                           repo_root=root, env={}, relocated=True)
        message = {
            "reason": "compiler-artifact", "target": {"kind": ["lib"], "src_path": str(root / "lib.rs")},
            "package_id": "sample", "filenames": [str(artifact)], "manifest_path": str(manifest),
        }
        with (
            patch.object(inputs, "_MAX_RETAINED_UNIT_BYTES", 512),
            patch.object(inputs, "_dep_inputs", return_value=(artifact, "digest", ["x" * 1024])),
        ):
            tracker.observe(message)
        tracker.observe({"reason": "build-finished", "success": True})
        summary = tracker.summary(0)
        self.assertTrue(summary["cargoTerminalSuccess"])
        self.assertFalse(summary["restartFilteringEligible"])
        self.assertEqual(summary["observedUnits"], [])
        self.assertEqual(summary["artifactEvidenceOmittedByLimit"], 1)
        self.assertIn("compiler-artifact evidence byte limit exceeded", summary["gaps"])

    @unittest.skipUnless(os.name == "nt" and shutil.which("cargo"), "Windows Cargo is required")
    def test_owned_native_timing_check_detailed_alias_and_frozen_handoff(self):
        project = self.folder / "source"
        (project / "src").mkdir(parents=True)
        (project / "Cargo.toml").write_text('[package]\nname="tiny_evidence"\nversion="0.1.0"\n', encoding="utf-8")
        (project / "Cargo.lock").write_text('version = 4\n\n[[package]]\nname="tiny_evidence"\nversion="0.1.0"\n', encoding="utf-8")
        source = project / "src/lib.rs"
        source.write_text("pub fn value() -> u8 { 1 }\n", encoding="utf-8")
        lanes = self.folder / "t"
        runner.initialize_cargo_lanes_root(runner.REPO_ROOT, lanes)
        env = {key: value for key, value in os.environ.items() if not key.startswith((
            "CARGO_", "RUSTC_", "CODEX_CARGO_", "RUSTUP_",
        ))}
        env.update(CARGO_HOME=str(self.folder / "cargo"), CODEX_CARGO_BUILD_RESOURCE_ROOT=str(self.folder / "r"),
                   CODEX_CARGO_LANE_SOURCE_MIRRORS_ROOT=str(self.folder / "m"),
                   CODEX_CARGO_LANE_DISABLE_BACKGROUND_DELETE="1", CARGO_NET_OFFLINE="true")
        cargo = shutil.which("cargo")
        rustup = shutil.which("rustup")
        if rustup:
            # A private CARGO_HOME need not contain rustup shim configuration.
            # Select the already-installed real Cargo/rustc pair without setup.
            selected = subprocess.run([rustup, "which", "cargo"], text=True, capture_output=True,
                                      timeout=15, check=True)
            cargo = selected.stdout.strip()
            env["PATH"] = str(Path(cargo).parent) + os.pathsep + env["PATH"]
        common = [sys.executable, "-B", runner.__file__, "run-lane", "--repo-root", str(project),
                  "--lane", "check", "--lanes-root", str(lanes), "--source-mirror", "never"]

        def launch(name, alias, *options):
            timing = self.folder / (name + ".json")
            result = subprocess.run(
                [*common, "--timing-json", str(timing), *options, "--", cargo, alias, "--offline", "--locked"],
                cwd=project, env=env, capture_output=True, timeout=45,
            )
            return result, json.loads(timing.read_bytes())

        result, timing = launch("cold", "check")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(timing["cargoExitCode"], 0)
        self.assertTrue(timing["timingEvidence"]["sourceManifest"]["sha256"])
        self.assertTrue(timing["timingEvidence"]["sourceUnchanged"])
        self.assertIn("release:", timing["timingEvidence"]["rustc"])
        self.assertNotIn("checkInputs", timing)
        self.assertEqual(timing["cacheReuse"]["cargoFreshness"]["artifactCounts"]["notFresh"], 1)
        result, detailed = launch("warm", "c", "--observe-units")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(detailed["cacheReuse"]["cargoFreshness"]["artifactCounts"]["fresh"], 1)
        evidence = detailed["timingEvidence"]
        self.assertTrue(evidence["sourceUnchanged"], evidence)
        self.assertTrue(evidence["sourceManifest"]["sha256"])
        self.assertIn("release:", evidence["rustc"])
        checks = detailed["checkInputs"]
        self.assertTrue(checks["cargoTerminalSuccess"])
        self.assertFalse(checks["restartFilteringEligible"])
        self.assertEqual(checks["invocationIdentityScope"],
                         "runner_inputs_before_resource_and_process_owner_rewrites")
        self.assertEqual(Path(checks["selectedManifest"]).name, "Cargo.toml")
        self.assertEqual(Path(detailed["targetDir"]), Path(timing["targetDir"]))
        source.write_text("pub fn value() -> u8 { broken_identifier }\n", encoding="utf-8")
        result, failed = launch("compilation-error", "check")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"broken_identifier", result.stderr)
        self.assertEqual(failed["cargoExitCode"], result.returncode)
        self.assertEqual(failed["failureAttribution"]["kind"], "compiler_diagnostic")
        self.assertEqual(failed["failureAttribution"]["firstDiagnostic"]["code"], "E0425")

        source.write_text("pub fn value() -> u8 { 1 }\n", encoding="utf-8")
        (project / "src/main.rs").write_text('fn main() { println!("native proof"); }\n', encoding="utf-8")
        frozen = self.folder / "frozen"
        result, built = launch("frozen-build", "build", "--freeze-bundle", str(frozen))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(built["cargoExitCode"], 0)
        self.assertTrue(built["timingEvidence"]["sourceUnchanged"])
        receipt = json.loads((frozen / runner.BUNDLE_RECEIPT_NAME).read_bytes())
        native = frozen / receipt["binaries"][0]["name"]
        self.assertEqual(runner._file_sha256(native), receipt["binaries"][0]["sha256"])
        self.assertEqual(subprocess.check_output([str(native)], timeout=10).strip(), b"native proof")
        copied = self.folder / "copied"
        result, reuse = launch("frozen-reuse", "build", "--freeze-bundle", str(copied))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(reuse["cacheReuse"]["frozenBinary"]["status"], "hit", reuse)
        self.assertIsNone(reuse["cargoExitCode"])
        self.assertTrue(reuse["timingEvidence"]["sourceUnchanged"])
        self.assertFalse(native.samefile(copied / native.name))
        self.assertEqual(subprocess.check_output([str(copied / native.name)], timeout=10).strip(), b"native proof")
