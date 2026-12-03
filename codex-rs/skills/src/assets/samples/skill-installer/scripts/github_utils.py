#!/usr/bin/env python3
"""Shared GitHub helpers for skill install scripts."""

from __future__ import annotations

import http.client
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

_LIST_TIMEOUT = 30
_DOWNLOAD_IDLE_TIMEOUT = 15
_REQUEST_ERROR_EXIT = 2


def _request(url: str, user_agent: str):
    headers = {"User-Agent": user_agent}
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    if token:
        headers["Authorization"] = f"token {token}"
    return urllib.request.Request(url, headers=headers)


def _remaining(deadline: float, operation: str) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError(f"GitHub {operation} exceeded its time budget")
    return remaining


def _read_response(url, user_agent, output, deadline, size_limit):
    operation = "listing" if size_limit is None else "download"
    idle_timeout = _LIST_TIMEOUT if size_limit is None else _DOWNLOAD_IDLE_TIMEOUT
    timeout = min(idle_timeout, _remaining(deadline, operation))
    with urllib.request.urlopen(_request(url, user_agent), timeout=timeout) as resp:
        if size_limit is None:
            output.write(resp.read())
            return
        total = 0
        while True:
            _remaining(deadline, operation)
            chunk = resp.read1(64 * 1024)
            if not chunk:
                break
            total += len(chunk)
            if total > size_limit:
                raise OSError("GitHub archive exceeds the download-size budget")
            output.write(chunk)


def _request_worker(request_path: str, error_path: str) -> int:
    with open(request_path, encoding="utf-8") as request_file:
        url, user_agent, output_path, deadline, size_limit = json.load(request_file)
    try:
        with open(output_path, "wb") as output:
            _read_response(url, user_agent, output, deadline, size_limit)
    except urllib.error.HTTPError as exc:
        failure = ["http", str(exc.reason), exc.code]
    except OSError as exc:
        failure = ["os", str(exc)]
    except http.client.HTTPException as exc:
        failure = ["protocol", str(exc)]
    else:
        return 0
    with open(error_path, "w", encoding="utf-8") as error_file:
        json.dump(failure, error_file)
    return _REQUEST_ERROR_EXIT


def _fetch(url, user_agent, output_path, deadline, size_limit, work_dir):
    operation = "listing" if size_limit is None else "download"
    request_path = os.path.join(work_dir, "request.json")
    error_path = os.path.join(work_dir, "error.json")
    with open(request_path, "w", encoding="utf-8") as request_file:
        # Authorization is added by the worker from its inherited environment.
        json.dump([url, user_agent, output_path, deadline, size_limit], request_file)

    # A socket timeout only bounds inactivity. Supervise the entire request,
    # including connection setup, redirects and header parsing, from outside it.
    _remaining(deadline, operation)
    with subprocess.Popen(
        [sys.executable, __file__, request_path, error_path],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    ) as worker:
        try:
            status = worker.wait(timeout=_remaining(deadline, operation))
        except subprocess.TimeoutExpired:
            raise TimeoutError(f"GitHub {operation} exceeded its time budget") from None
        finally:
            if worker.returncode is None:
                worker.kill()
    _remaining(deadline, operation)

    if status == 0:
        return
    if status != _REQUEST_ERROR_EXIT:
        raise OSError(f"GitHub request helper exited with status {status}")
    with open(error_path, encoding="utf-8") as error_file:
        kind, message, *details = json.load(error_file)
    if kind == "http":
        raise urllib.error.HTTPError(url, details[0], message, None, None)
    if kind == "protocol":
        raise http.client.HTTPException(message)
    raise OSError(message)


def github_request(url: str, user_agent: str) -> bytes:
    deadline = time.monotonic() + _LIST_TIMEOUT
    with tempfile.TemporaryDirectory(prefix="skill-github-") as work_dir:
        output_path = os.path.join(work_dir, "response")
        _fetch(url, user_agent, output_path, deadline, None, work_dir)
        with open(output_path, "rb") as response:
            return response.read()


def github_download(url, user_agent, output_path, deadline, size_limit):
    with tempfile.TemporaryDirectory(prefix="skill-github-") as work_dir:
        _fetch(url, user_agent, output_path, deadline, size_limit, work_dir)


def github_api_contents_url(repo: str, path: str, ref: str) -> str:
    repo = urllib.parse.quote(repo, safe="/")
    path = urllib.parse.quote(path, safe="/")
    query = urllib.parse.urlencode({"ref": ref})
    return f"https://api.github.com/repos/{repo}/contents/{path}?{query}"


if __name__ == "__main__":
    raise SystemExit(_request_worker(*sys.argv[1:]))
