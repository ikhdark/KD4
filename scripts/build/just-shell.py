#!/usr/bin/env python3
"""Windows PowerShell launcher for `just` recipes.

This keeps recipe bodies as normal shell snippets while giving the justfile one
placeholder, `{args}`, for forwarding variadic recipe arguments.
"""

from __future__ import annotations

# Support direct execution (including python -I) from any working directory.
if __package__ in (None, ""):
    import sys as _sys
    from pathlib import Path as _Path

    _sys.path.insert(0, str(_Path(__file__).resolve().parents[2]))


import os
import re
import shutil
import subprocess
import sys
import time
from collections.abc import Callable
from collections.abc import Mapping
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parents[2]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import scripts.build.rust_tool_env as shared_rust_tool_env  # noqa: E402


ARGS_TOKEN = "{args}"
PYTHON_RECIPE_MARKER = "{python-recipe}"
PYTHON_RECIPE_ACTIONS = {
    "target-disk": ("disk",),
    "target-prune": ("prune",),
    "target-optimize": (
        "optimize", "--keep-warm-per-base", "2", "--max-age-days", "14", "--max-lane-gib", "25",
    ),
    "target-optimize-dry-run": (
        "optimize", "--dry-run", "--keep-warm-per-base", "2", "--max-age-days", "14",
        "--max-lane-gib", "25",
    ),
    "lanes": ("lanes",),
}
POWERSHELL_ARGS = "@($args | Select-Object -Skip 1)"
PROBE_CACHE_TTL_SECONDS = 60 * 60
PYTHON_CPU_COUNT_ENV_VAR = "PYTHON_CPU_COUNT"
MAX_DEFAULT_PYTHON_CPU_COUNT = 30
DISABLE_SCRIPT_VENV_VALUES = frozenset({"1", "true", "yes", "on"})
RUST_COMMAND_PATTERN = re.compile(
    r"(?<![\w.-])(?:cargo|rustc|rustup)(?:\.exe)?(?![\w.-])", re.IGNORECASE
)


def main() -> int:
    if len(sys.argv) < 2:
        print("just shell adapter expected a recipe command.", file=sys.stderr)
        return 1

    command = sys.argv[1]
    recipe_name = sys.argv[2] if len(sys.argv) > 2 else ""
    recipe_args = sys.argv[3:]
    try:
        if command.startswith(PYTHON_RECIPE_MARKER):
            action = PYTHON_RECIPE_ACTIONS.get(recipe_name)
            if action is None:
                raise ValueError(f"unknown structured Python recipe: {recipe_name}")
            return run_python(
                str(SCRIPT_DIR / "scripts" / "build" / "rust_build_status.py"),
                [*action, *recipe_args],
                program=command.removeprefix(PYTHON_RECIPE_MARKER).strip(),
            )
        which = prepare_recipe_environment(command)
        return run_powershell(command, recipe_name, recipe_args, which=which)
    except ValueError as exc:
        print(f"just shell adapter: {exc}", file=sys.stderr)
        return 1


def prepare_recipe_environment(
    command: str,
    *,
    needs_rust: bool | None = None,
) -> Callable[[str], str | None]:
    """Set up Python and, for Rust recipes, the compiler environment."""
    repo_root = Path(__file__).resolve().parents[2]
    cache_dir = probe_cache_dir(repo_root)
    os.environ.update(python_cpu_env(os.environ))
    python_updates = python_tool_env(
        os.environ,
        repo_root=repo_root,
        cache_dir=cache_dir,
    )
    if python_updates:
        os.environ.update(python_updates)
        os.environ.pop("PYTHONHOME", None)
    which = memoized_which(shutil.which)
    if needs_rust is None:
        needs_rust = command_needs_rust_tooling(command)
    if needs_rust:
        # New installs may not be on the parent shell's PATH yet. Keep this
        # preference local to the recipe and its children.
        dispatcher = shared_rust_tool_env.installed_kd4_cargo(os.environ)
        if dispatcher is not None:
            path = os.environ.get("PATH", "")
            directory = str(dispatcher.parent)
            if Path(path.split(os.pathsep, 1)[0]) != dispatcher.parent:
                os.environ["PATH"] = directory + os.pathsep + path if path else directory
        os.environ.update(
            shared_rust_tool_env.local_rust_env(
                os.environ,
                which=which,
            )
        )

    return which


def run_python(script: str, arguments: list[str], *, program: str = "python") -> int:
    """Run an explicit Python recipe without parsing or launching a shell.

    Keep interpreter selection after environment setup: a local scripts venv or
    caller's active venv must be used just as it is by the PowerShell adapter.
    Inherit streams and process ownership; do not buffer, retry, or detach.
    """
    # Structured actions are disk/maintenance only. Preserve heuristic setup
    # for an explicitly overridden shell expression, whose work is unknown.
    which = prepare_recipe_environment(
        f"{program} {script}", needs_rust=False if program == "python" else None
    )
    if program != "python":
        # The Just `python` variable historically accepts a shell expression
        # (for example `python -I`). Preserve explicit overrides unchanged;
        # only the known default takes the structured fast path.
        quoted_script = "'" + script.replace("'", "''") + "'"
        return run_powershell(
            f"{program} {quoted_script} {{args}}; exit $LASTEXITCODE",
            "python-recipe",
            arguments,
            which=which,
        )
    try:
        return subprocess.run(
            [which("python") or "python", script, *arguments], check=False
        ).returncode
    except OSError as exc:
        print(f"Failed to launch Python recipe: {exc}", file=sys.stderr)
        return 1


def command_needs_rust_tooling(command: str) -> bool:
    """Return whether a recipe command needs Rust compiler/cache setup."""

    return bool(
        RUST_COMMAND_PATTERN.search(command)
        or "rust_build_status.py" in command
        or "cargo-lane" in command
    )


def python_tool_env(
    env: Mapping[str, str],
    *,
    repo_root: Path,
    cache_dir: Path | None = None,
    stderr=sys.stderr,
) -> dict[str, str]:
    if is_ci(env):
        return {}
    if env.get("VIRTUAL_ENV"):
        return {}
    if env.get("CODEXKD_DISABLE_SCRIPT_VENV", "").lower() in DISABLE_SCRIPT_VENV_VALUES:
        return {}

    venv = repo_root / "scripts" / ".venv"
    bin_dir = venv / "Scripts"
    python_exe = bin_dir / "python.exe"
    if not python_exe.is_file():
        if (repo_root / "scripts" / "uv.lock").exists():
            warn_once(
                "scripts-venv-missing",
                "scripts/.venv is missing; run `uv sync --directory scripts` "
                "before Python-backed just recipes.",
                cache_dir=cache_dir,
                stderr=stderr,
            )
        return {}

    if not script_venv_has_base_python(venv):
        warn_once(
            "scripts-venv-invalid",
            "scripts/.venv has a missing base Python; recreate it with "
            "`uv sync --locked --directory scripts`. Falling back to PATH.",
            cache_dir=cache_dir,
            stderr=stderr,
        )
        return {}

    return {
        "PATH": prepend_path(env.get("PATH", ""), str(bin_dir)),
        "VIRTUAL_ENV": str(venv),
        "VIRTUAL_ENV_DISABLE_PROMPT": "1",
    }


def script_venv_has_base_python(venv: Path) -> bool:
    # The Windows redirector can exist in a copied venv although its base
    # interpreter is missing. Check the config without launching another Python.
    try:
        with (venv / "pyvenv.cfg").open(encoding="utf-8-sig") as config:
            for line in config:
                key, separator, value = line.partition("=")
                if separator and key.strip().casefold() == "home":
                    home = Path(value.strip())
                    return home.is_absolute() and (home / "python.exe").is_file()
    except (OSError, UnicodeError, ValueError):
        pass
    return False


def python_cpu_env(env: Mapping[str, str]) -> dict[str, str]:
    if is_ci(env) or env.get(PYTHON_CPU_COUNT_ENV_VAR):
        return {}
    logical_cpus = os.cpu_count() or 1
    return {
        PYTHON_CPU_COUNT_ENV_VAR: str(min(MAX_DEFAULT_PYTHON_CPU_COUNT, logical_cpus))
    }


def prepend_path(path: str, entry: str) -> str:
    parts = [part for part in path.split(os.pathsep) if part]
    normalized_entry = normalize_path_for_compare(entry)
    filtered = [
        part for part in parts if normalize_path_for_compare(part) != normalized_entry
    ]
    return os.pathsep.join([entry, *filtered])


def normalize_path_for_compare(path: str) -> str:
    return os.path.normcase(os.path.normpath(path))


def is_ci(env: Mapping[str, str]) -> bool:
    value = env.get("CI", "")
    return value.lower() not in ("", "0", "false", "no")


def probe_cache_dir(repo_root: Path) -> Path:
    return repo_root / "codex-rs" / "target" / "just-shell"


def sanitize_cache_part(part: str) -> str:
    safe = []
    for char in part:
        if char.isalnum() or char in ("-", "_", "."):
            safe.append(char)
        else:
            safe.append("_")
    return "".join(safe).strip("_")[:64] or "empty"


def warn_once(
    key: str,
    message: str,
    *,
    cache_dir: Path | None,
    stderr=sys.stderr,
) -> None:
    if cache_dir is not None:
        path = cache_dir / f"{sanitize_cache_part(key)}.warn"
        try:
            age = time.time() - path.stat().st_mtime
            if -0.001 <= age <= PROBE_CACHE_TTL_SECONDS:
                return
        except OSError:
            pass
        try:
            cache_dir.mkdir(parents=True, exist_ok=True)
            path.write_text("warned", encoding="utf-8")
        except OSError:
            pass
    print(message, file=stderr)


def memoized_which(
    which: Callable[[str], str | None],
) -> Callable[[str], str | None]:
    cache: dict[str, str | None] = {}

    def lookup(program: str) -> str | None:
        if program not in cache:
            cache[program] = which(program)
        return cache[program]

    return lookup


def run_powershell(
    command: str,
    recipe_name: str,
    recipe_args: list[str],
    *,
    which: Callable[[str], str | None] = shutil.which,
    stderr=sys.stderr,
) -> int:
    pwsh = which("pwsh.exe") or which("pwsh")
    if pwsh is None:
        print(
            "PowerShell ('pwsh') is required for Windows just recipes. "
            "Install PowerShell 7.5 or newer, then rerun the recipe.",
            file=stderr,
        )
        return 1
    # A missing tool or failed cmdlet must not fall through to a later
    # success or an unset $LASTEXITCODE. Native commands keep their exit codes.
    command = "$ErrorActionPreference = 'Stop'; " + command.replace(
        ARGS_TOKEN, POWERSHELL_ARGS
    )
    try:
        return subprocess.run(
            [
                pwsh,
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-CommandWithArgs",
                command,
                recipe_name,
                *recipe_args,
            ],
            check=False,
        ).returncode
    except OSError as exc:
        print(f"Failed to launch PowerShell ('pwsh'): {exc}", file=stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
