"""Exercise Windows app-server queue, terminal, compaction, and account lifecycles in disposable homes."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import queue
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class ResponsesFixture(BaseHTTPRequestHandler):
    def do_GET(self):
        assert self.path.split("?", 1)[0] == "/v1/models", self.path
        body = json.dumps({"object": "list", "data": [{"id": "fixture-model"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert request["model"] == "fixture-model", request["model"]
        if self.server.compaction:
            assert self.path in {"/v1/responses", "/v1/responses/compact"}, self.path
            # Only the cancellation path may retire this request during the check.
            self.server.release_compaction.wait(timeout=15)
            return
        assert self.path == "/v1/responses", self.path
        self.server.requests += 1
        events = [
            {"type": "response.created", "response": {"id": "resp-fixture"}},
            {
                "type": "response.output_item.done", "output_index": 0,
                "item": {"type": "message", "id": "msg-fixture", "role": "assistant",
                         "status": "completed", "phase": "final_answer",
                         "content": [{"type": "output_text", "text": "done"}]},
            },
            {"type": "response.completed", "response": {"id": "resp-fixture"}},
        ]
        if self.server.start_terminal and self.server.requests == 1:
            assert any(tool.get("name") == "exec_command" for tool in request["tools"]), request["tools"]
            events[1]["item"] = {
                "type": "function_call", "id": "fc-fixture", "call_id": "call-fixture",
                "name": "exec_command",
                "arguments": json.dumps({"program": "ping.exe", "args": ["-n", "30", "127.0.0.1"],
                                         "yield_time_ms": 1000}),
            }
        body = "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@contextlib.contextmanager
def responses(start_terminal):
    with ThreadingHTTPServer(("127.0.0.1", 0), ResponsesFixture) as server:
        server.requests = 0
        server.start_terminal = start_terminal
        server.compaction = False
        server.release_compaction = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.release_compaction.set()
            server.shutdown()
            thread.join()


class Peer:
    def __init__(self, process):
        self.process = process
        self.incoming = queue.Queue()
        self.saved = []
        self.serial = 0
        assert process.stdout is not None
        self.reader = threading.Thread(target=self.read, args=(process.stdout,), daemon=True)
        self.reader.start()

    def read(self, stream):
        for line in stream:
            self.incoming.put(json.loads(line))
        self.incoming.put(None)

    def await_message(self, predicate, *, seconds=15):
        for index, message in enumerate(self.saved):
            if predicate(message):
                return self.saved.pop(index)
        deadline = time.monotonic() + seconds
        while True:
            message = self.incoming.get(timeout=max(0, deadline - time.monotonic()))
            if message is None:
                raise AssertionError("app-server stopped")
            if predicate(message):
                return message
            self.saved.append(message)

    def send(self, message):
        assert self.process.stdin is not None
        self.process.stdin.write(json.dumps(message) + "\n")
        self.process.stdin.flush()

    def request(self, method, params, *, failure=False):
        self.serial += 1
        serial = self.serial
        self.send({"id": serial, "method": method, "params": params})
        reply = self.await_message(lambda message: message.get("id") == serial and "method" not in message)
        outcome = "error" if failure else "result"
        assert outcome in reply, (method, reply)
        return reply[outcome]


@contextlib.contextmanager
def app_server(binary, home, name):
    minimal = {"SYSTEMROOT", "WINDIR", "PATH", "COMSPEC", "SYSTEMDRIVE"}
    env = {key: value for key, value in os.environ.items() if key.upper() in minimal}
    env.update({key: str(home) for key in ("CODEX_HOME", "USERPROFILE", "HOME", "TEMP", "TMP")})
    with (home / (name + ".log")).open("w+b") as log, subprocess.Popen(
        [str(binary), "app-server"], cwd=home, env=env, encoding="utf-8",
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log,
    ) as process:
        peer = Peer(process)
        try:
            peer.request("initialize", {
                "clientInfo": {"name": name, "version": "1.0"},
                "capabilities": {"experimentalApi": True},
            })
            peer.send({"method": "initialized"})
            yield peer
        except Exception:
            log.seek(0)
            print(log.read().decode("utf-8", errors="replace"))
            raise
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.terminate()
                process.wait(timeout=5)
            peer.reader.join(timeout=1)


def verify(binary, *, terminal=False, compact=False):
    with responses(terminal) as model, tempfile.TemporaryDirectory(prefix="kd4-shared-queue-") as tmp:
        home = Path(tmp)
        catalog_preface = ""
        if terminal:
            catalog_source = Path(__file__).resolve().parents[2] / "codex-rs/models-manager/models.json"
            selected = json.loads(catalog_source.read_text(encoding="utf-8"))["models"][0]
            selected.update(slug="fixture-model", tool_mode="direct", use_responses_lite=False)
            catalog = home / "catalog.json"
            catalog.write_text(json.dumps({"models": [selected]}), encoding="utf-8")
            catalog_preface = f"model_catalog_json = {json.dumps(str(catalog))}\n"
        (home / "config.toml").write_text(
            catalog_preface +
            'model = "fixture-model"\n'
            'model_provider = "fixture"\n'
            'compact_prompt = "Summarize this isolated fixture."\n'
            'cli_auth_credentials_store = "file"\n'
            'approval_policy = "never"\n'
            'sandbox_mode = "danger-full-access"\n'
            '[features]\n'
            'plugins = false\n'
            'apps = false\n'
            'unified_exec = true\n'
            '[model_providers.fixture]\n'
            'name = "fixture"\n'
            f'base_url = "http://127.0.0.1:{model.server_port}/v1"\n'
            'supports_websockets = false\n'
            'request_max_retries = 0\n'
            'stream_max_retries = 0\n',
            encoding="utf-8",
        )
        with app_server(binary, home, "owner") as owner:
            thread = owner.request("thread/start", {"cwd": str(home)})["thread"]["id"]
            params = {"threadId": thread}
            def text(value):
                return [{"type": "text", "text": value, "textElements": []}]

            # Materialize and flush the session before a different process
            # accesses it. Only the isolated loopback fixture can be contacted.
            owner.request("turn/start", {**params, "input": text("materialize queue fixture")})
            completed = owner.await_message(lambda m: m.get("method") == "turn/completed")
            assert completed["params"]["turn"]["status"] == "completed", completed
            assert model.requests == (2 if terminal else 1), model.requests
            if terminal:
                active = owner.request("thread/backgroundTerminals/list", params)["data"]
                assert len(active) == 1 and "ping.exe" in active[0]["command"], active
                assert owner.request("thread/backgroundTerminals/clean", params) == {}
                assert owner.request("thread/backgroundTerminals/list", params)["data"] == []
                assert owner.request("thread/backgroundTerminals/clean", params) == {}
                return
            if compact:
                model.compaction = True
                for startup in (False, True):
                    submitted = owner.request("thread/compact/start", params)["turnId"]
                    owner.request("turn/interrupt", {**params, "turnId": "" if startup else submitted})
                    completed = owner.await_message(lambda m: m.get("method") == "turn/completed"
                        and m["params"]["turn"]["id"] == submitted)
                    assert completed["params"]["turn"]["status"] == "interrupted", completed
                model.compaction = False
                accepted = owner.request("thread/compact/start", params)["turnId"]
                completed = owner.await_message(lambda m: m.get("method") == "turn/completed"
                    and m["params"]["turn"]["id"] == accepted)
                assert completed["params"]["turn"]["status"] == "completed", completed
                assert model.requests == 2, model.requests
                return
            baseline = owner.request("thread/queue/list", params)
            assert baseline["data"] == [], baseline

            # Do not load the thread on the writer: its role is storage mutation,
            # not automatic follow-up execution.
            with app_server(binary, home, "writer") as writer:
                assert writer.process.pid != owner.process.pid
                added = writer.request("thread/queue/add", {**params, "input": text("cross-process fixture")})
                revision = added["revision"]

            changed = owner.await_message(lambda m: m.get("method") == "thread/queue/changed"
                and m["params"]["threadId"] == thread and m["params"].get("revision") == revision)
            assert changed
            durable = owner.request("thread/queue/list", params)
            assert [item["id"] for item in durable["data"]] == [added["queuedSubmission"]["id"]]


def verify_logout(binary):
    with tempfile.TemporaryDirectory(prefix="kd4-account-logout-") as tmp:
        home = Path(tmp)
        config = home / "config.toml"
        config.write_text('cli_auth_credentials_store = "file"\n[features]\nplugins = false\n', encoding="utf-8")
        with app_server(binary, home, "account-fixture") as peer:
            credentials = home / "auth.json"
            peer.request("account/login/start", {"type": "apiKey", "apiKey": "disposable-fixture-not-a-key"})
            assert credentials.is_file()
            config.write_text("[invalid\n", encoding="utf-8")
            # The config owner caches successful loads for 250 ms.
            time.sleep(0.4)
            peer.request("account/login/start", {"type": "apiKey", "apiKey": "still-not-a-key"}, failure=True)
            assert credentials.is_file()
            assert peer.request("account/logout", None) == {}
            assert not credentials.exists()
            peer.request("account/login/start", {"type": "apiKey", "apiKey": "still-not-a-key"}, failure=True)
            assert not credentials.exists()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("scenario", choices=["queue", "terminal", "logout", "compact"], default="queue", nargs="?")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    if args.scenario == "logout":
        verify_logout(binary)
        print("Logout removed isolated credentials even though config and login were unavailable")
    elif args.scenario == "compact":
        verify(binary, compact=True)
        print("Exact-ID and startup Stop each interrupted the acknowledged compaction turn")
    elif args.scenario == "terminal":
        verify(binary, terminal=True)
        print("Background terminal clean settled and returned an empty inventory; repeated clean was harmless")
    else:
        verify(binary)
        print("Shared SQLite queue change reached a different Windows app-server process after writer exit")
