"""Run a disposable native stdio contract regression against a built KD4 CLI."""

from __future__ import annotations

import argparse
import json
import os
import queue
import subprocess
import tempfile
import threading
import time
from pathlib import Path


def verify(binary: Path, *, experimental: bool) -> None:
    with tempfile.TemporaryDirectory(prefix="kd4-stdio-contract-") as temp:
        home = Path(temp)
        workspace = home / "workspace"
        workspace.mkdir()
        project_config = workspace / ".codex" / "config.toml"
        project_config.parent.mkdir()
        project_config.write_text("# trusted disposable project\n", encoding="utf-8")
        (home / "config.toml").write_text(
            'model = "fixture-model"\n'
            'model_provider = "fixture"\n'
            'cli_auth_credentials_store = "file"\n'
            'approval_policy = "never"\n'
            '[model_providers.fixture]\n'
            'name = "fixture"\n'
            'base_url = "http://127.0.0.1:1/v1"\n'
            '[features]\n'
            'remote_plugin = false\n'
            f'[projects.{json.dumps(str(workspace))}]\n'
            'trust_level = "trusted"\n',
            encoding="utf-8",
        )
        env = {
            name: value for name, value in os.environ.items()
            if name.upper() in {"SYSTEMROOT", "WINDIR", "PATH", "COMSPEC", "SYSTEMDRIVE"}
        }
        env.update({name: str(home) for name in ("CODEX_HOME", "USERPROFILE", "HOME", "TEMP", "TMP")})
        with (home / "stderr.log").open("w+b") as stderr, subprocess.Popen(
            [str(binary), "app-server"],
            cwd=home,
            env=env,
            encoding="utf-8",
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
        ) as proc:
            assert proc.stdin is not None and proc.stdout is not None
            wire = queue.Queue()

            def collect() -> None:
                for line in proc.stdout:
                    wire.put(line)
                wire.put(None)

            reader = threading.Thread(target=collect, daemon=True)
            reader.start()
            seq = 0

            def call(method: str, params: dict, *, failure: bool = False) -> dict:
                nonlocal seq
                seq += 1
                proc.stdin.write(json.dumps({"id": seq, "method": method, "params": params}) + "\n")
                proc.stdin.flush()
                deadline = time.monotonic() + 15
                while True:
                    line = wire.get(timeout=max(0, deadline - time.monotonic()))
                    if line is None:
                        raise AssertionError(f"app-server closed during {method}")
                    message = json.loads(line)
                    if message.get("id") == seq and "method" not in message:
                        expected = "error" if failure else "result"
                        if expected not in message:
                            raise AssertionError(f"{method} expected {expected}: {message}")
                        return message[expected]

            try:
                call("initialize", {
                    "clientInfo": {"name": "contract-audit", "version": "1.0"},
                    "capabilities": {"experimentalApi": experimental},
                })
                proc.stdin.write('{"method":"initialized"}\n')
                proc.stdin.flush()
                started = call("thread/start", {"cwd": str(workspace)})
                thread = started["thread"]["id"]
                fields = {
                    "activePermissionProfile", "permissionProfile",
                    "runtimeWorkspaceRoots", "selectedEnvironment",
                }
                for response in (
                    started,
                    call("thread/resume", {"threadId": thread}),
                    call("thread/fork", {"threadId": thread, "ephemeral": True}),
                ):
                    assert fields.intersection(response) == (fields if experimental else set()), response
                    assert response["thread"]["id"], response
                config = call("config/read", {})
                assert ("apps" in config["config"]) == experimental, config
                if not experimental:
                    return

                def enabled() -> bool:
                    features = call("experimentalFeature/list", {"threadId": thread})["data"]
                    return next(row["enabled"] for row in features if row["name"] == "remote_plugin")

                assert not enabled(), "fixture must start with remote plugins disabled"
                enable = {"keyPath": "features.remote_plugin", "mergeStrategy": "replace", "value": True}
                call("config/value/write", enable)
                assert enabled(), "the loaded thread did not observe the single write"
                call("config/batchWrite", {
                    "edits": [{**enable, "value": False}],
                    "reloadUserConfig": False,
                })
                assert not enabled(), "the loaded thread did not observe the batch with the legacy flag false"
                call("config/batchWrite", {"edits": [enable]})
                assert enabled(), "the loaded thread did not observe the batch with the flag omitted"

                # Listing features independently reloads config. A project config
                # failure discriminates a write that actually refreshed the
                # existing thread from one that merely persisted the global edit.
                project_config.write_text("[broken\n", encoding="utf-8")
                for method, params in (
                    ("config/value/write", {**enable, "value": False}),
                    ("config/batchWrite", {"edits": [enable], "reloadUserConfig": False}),
                ):
                    error = call(method, params, failure=True)
                    assert error["data"]["reason"] == "runtimeRefreshIncomplete", error
                    assert error["data"]["configurationCommitted"] is True, error
                    assert thread in {failure["threadId"] for failure in error["data"]["failedThreads"]}, error
                directory = home / "directory"
                directory.mkdir()
                expected_names = [f"{i:05}.txt" for i in range(10001)]
                for name in expected_names:
                    (directory / name).touch()
                directory_params = {"path": str(directory)}
                first = call("fs/readDirectory", directory_params)
                null_request = call("fs/readDirectory", {**directory_params, "pagination": None})
                assert first == null_request
                observed = [entry["fileName"] for entry in first["entries"]]
                assert len(observed) == 256
                cursor = first["pagination"]["nextCursor"]
                for _ in range(10):
                    page = call("fs/readDirectory", {
                        **directory_params, "pagination": {"limit": 1024, "cursor": cursor},
                    })
                    observed.extend(entry["fileName"] for entry in page["entries"])
                    cursor = page["pagination"].get("nextCursor")
                    if cursor is None:
                        break
                assert cursor is None and observed == expected_names, (len(observed), cursor)
            except (AssertionError, OSError, queue.Empty):
                stderr.seek(0)
                print(stderr.read().decode("utf-8", errors="replace"))
                raise
            finally:
                proc.stdin.close()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.terminate()  # Only the disposable app-server started above.
                    proc.wait(timeout=5)
                reader.join(timeout=1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda text: Path(text).resolve(strict=True))
    binary = parser.parse_args().binary
    verify(binary, experimental=False)
    verify(binary, experimental=True)
    print("Native Windows stdio: capability projection, config refresh, and default directory paging passed")
