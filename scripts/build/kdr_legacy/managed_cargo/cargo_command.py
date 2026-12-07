"""Parse Cargo commands, choose lane affinity, and pin forwarded build options."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
from typing import Sequence


def _cargo_profile_options(command: Sequence[str]) -> list[str]:
    """Cargo artifact profile only; never Nextest policy or program arguments."""
    if len(command) >= 4 and Path(command[0]).stem.lower() == "rustup" and command[1] == "run":
        cargo_index = 4 if command[2] == "--install" else 3
        if cargo_index < len(command) and Path(command[cargo_index]).stem.lower() == "cargo":
            return _cargo_profile_options(command[cargo_index:])
    cargo_index = _cargo_subcommand_index(command) if command and Path(command[0]).stem.lower() == "cargo" else None
    subcommand = command[cargo_index] if cargo_index is not None else None
    nextest = subcommand == "nextest"
    profile: list[str] = []
    tokens = iter(command[(cargo_index + 1) if cargo_index is not None else 1:])
    for token in tokens:
        if token == "--":
            break
        if subcommand == "watch" and token.startswith("-") and not token.startswith("--"):
            short = token[1:]
            flags = len(short) - len(short.lstrip("cqNhV"))
            if short[flags:flags + 1] == "x":
                token = "-" + short[flags:]
        if subcommand == "watch" and (token in {"--exec", "-x"} or token.startswith(("--exec=", "-x"))):
            value = next(tokens, "") if token in {"--exec", "-x"} else token.split("=", 1)[1] if token.startswith("--exec=") else token[2:].removeprefix("=")
            # Affinity is advisory; the forwarding path validates the shell and
            # preserves the original command spans instead of requoting them.
            try:
                embedded = [arg for _, _, arg in _cargo_watch_words(value)]
            except ValueError:
                continue
            profile = _cargo_profile_options(["cargo", *embedded]) or profile
        elif token in {"--release", "-r"}:
            profile = ["--profile", "release"]
        elif token == ("--cargo-profile" if nextest else "--profile"):
            profile = ["--profile", next(tokens, "")]
        elif token.startswith(("--cargo-profile=" if nextest else "--profile=")):
            profile = ["--profile", token.split("=", 1)[1]]
        elif token in {"--profile", "-P", "--config", "--target", "--features", "-F", "-p", "--package", "--target-dir", "--manifest-path", "-C", "-Z", "--watch", "-w", "--shell", "-s", "--workdir", "--ignore", "-i", "--env", "-E", "--env-file", "--delay", "-d"}:
            next(tokens, None)
    return profile


def _auto_lane_base(command: Sequence[str]) -> str:
    signature = " ".join(command).strip()
    release = _cargo_profile_options(command) == ["--profile", "release"]
    from scripts.build.rust_tool_env import CORE_BUILD_PACKAGES, cargo_package_specs

    # Affinity also covers Cargo watch's embedded --exec/-x command strings.
    packages = cargo_package_specs(signature.split())
    if packages:
        base = (
            "core-tests"
            if any(package in packages for package in CORE_BUILD_PACKAGES)
            else packages[0]
        )
    elif command:
        program = Path(command[0]).stem
        # Job limits and runtime arguments do not select compiled artifacts.
        # Keep compiler/plugin arguments in the affinity signature.
        subcommand = _cargo_subcommand_index(command)
        if (
            program == "cargo"
            and subcommand is not None
            and command[subcommand]
            in {
                "build",
                "b",
                "check",
                "c",
                "test",
                "t",
                "clippy",
                "doc",
                "d",
                "rustc",
                "rustdoc",
                "bench",
                "run",
                "r",
            }
        ):
            normalized = []
            tokens = iter(command)
            for token in tokens:
                if token == "--":
                    if command[subcommand] not in {"test", "t", "bench", "run", "r"}:
                        normalized.extend([token, *tokens])
                    break
                if token in {"--jobs", "-j"}:
                    next(tokens, None)
                    continue
                if token.startswith("--jobs=") or re.fullmatch(r"-j=?(?:[+-]?\d+|default)", token):
                    continue
                if token in {"--quiet", "-q", "--verbose", "-v", "-vv"}:
                    continue
                if token == "--color":
                    next(tokens, None)
                    continue
                if token.startswith("--color="):
                    continue
                normalized.append(token)
                if token in {
                    "--config",
                    "-C",
                    "-Z",
                    "--manifest-path",
                    "--target-dir",
                    "--target",
                    "--profile",
                    "--features",
                    "-F",
                    "--bin",
                    "--example",
                    "--test",
                    "--bench",
                    "--message-format",
                    "--exclude",
                    "--package",
                    "-p",
                }:
                    normalized.append(next(tokens, ""))
            signature = " ".join(normalized).strip()
        digest = hashlib.sha1(signature.encode("utf-8")).hexdigest()[:8]
        base = f"{program}-{digest}"
    else:
        base = "auto"
    safe = re.sub(r"[^A-Za-z0-9_.-]", "-", base).strip("-") or "auto"
    return f"{safe}-release" if release else safe


def _cargo_invocation_index(command: Sequence[str]) -> int | None:
    if not command:
        return None
    index = 0
    if Path(command[0]).stem.lower() == "rustup" and list(command[1:2]) == ["run"]:
        index = 4 if list(command[2:3]) == ["--install"] else 3
    if index < len(command) and Path(command[index]).stem.lower() == "cargo":
        return index
    return None


def _cargo_working_directory(command: Sequence[str], cwd: Path | None = None) -> Path:
    """Interpret Cargo's global -C, not subcommand or rustup-wrapper arguments."""
    working_dir = Path.cwd() if cwd is None else cwd
    start = _cargo_invocation_index(command)
    if start is None:
        return working_dir.resolve()
    cargo = command[start:]
    end = _cargo_subcommand_index(cargo)
    for option, value in _cargo_global_values(cargo, end):
        if option == "-C":
            working_dir /= value
    return working_dir.resolve()


def _cargo_global_values(command: Sequence[str], end: int | None):
    index = 2 if len(command) > 1 and command[1].startswith("+") else 1
    while index < (len(command) if end is None else end) and command[index] != "--":
        option = _cargo_global_option(command, index, _CARGO_GLOBAL_OPTIONS_WITH_VALUES)
        if option is None:
            index += 1
            continue
        flag, value, width = option
        yield flag, value
        index += width


def _normalized_target_dir(path: str | Path, *, cwd: Path | None = None) -> str:
    if not str(path).strip():
        raise ValueError("Cargo --target-dir requires a non-empty path")
    try:
        resolved = ((cwd or Path.cwd()) / path).resolve(strict=False)
    except (OSError, RuntimeError, ValueError) as exc:
        raise ValueError(f"Cargo --target-dir {str(path)!r} is invalid: {exc}") from exc
    return os.path.normcase(str(resolved))


def _require_reserved_target_dir(candidate: str, target_dir: Path, *, cwd: Path | None = None) -> None:
    if _normalized_target_dir(candidate, cwd=cwd) != _normalized_target_dir(target_dir):
        raise ValueError(
            f"Cargo --target-dir {candidate!r} does not match reserved lane "
            f"target {str(target_dir)!r}"
        )


def _require_cargo_watch_shell(selected: str | None) -> None:
    if selected is not None and Path(selected).stem.casefold() != "cmd":
        raise ValueError(f"Cargo watch --use-shell {selected!r} cannot enforce a reserved lane; use cmd.exe")


def _cargo_watch_cmd_words(command: str) -> list[tuple[int, int, str]]:
    """Inspect CRT argument values without changing their cmd.exe spelling."""
    words = []
    at = 0
    cmd_quote = False
    while at < len(command):
        if command[at] in " \t":
            at += 1
            continue
        start = at
        argv_quote = False
        value = []
        while at < len(command):
            ch = command[at]
            if not argv_quote and ch in " \t":
                break
            if ch in "^%!" or not cmd_quote and ch in "&|<>()":
                raise ValueError("Cargo watch exec cannot use cmd.exe operators or expansions in a reserved lane")
            if ch == "\\":
                end = at
                while end < len(command) and command[end] == "\\":
                    end += 1
                count = end - at
                if end < len(command) and command[end] == '"':
                    value.append("\\" * (count // 2))
                    cmd_quote = not cmd_quote
                    if count % 2:
                        value.append('"')
                    else:
                        argv_quote = not argv_quote
                    at = end + 1
                    continue
                value.append("\\" * count)
                at = end
                continue
            if ch == '"':
                cmd_quote = not cmd_quote
                argv_quote = not argv_quote
            else:
                value.append(ch)
            at += 1
        if argv_quote:
            raise ValueError("Cargo watch exec has an unterminated Windows argument")
        words.append((start, at, "".join(value)))
    if cmd_quote:
        raise ValueError("Cargo watch exec has unbalanced cmd.exe quoting")
    return words


def _cargo_watch_words(command: str) -> list[tuple[int, int, str]]:
    if any(ord(ch) < 32 and ch != "\t" for ch in command):
        raise ValueError("Cargo watch exec must contain one Cargo command on one line")
    return _cargo_watch_cmd_words(command)


def _cargo_watch_cmd_join(args: Sequence[str]) -> str:
    # list2cmdline handles the Windows argv parser, not the enclosing cmd.exe.
    # Escaped CRT quotes still toggle cmd quoting; escape cmd metacharacters
    # only when outside its quotes so they arrive literally at the CRT.
    command = subprocess.list2cmdline(args)
    if any(ch in command for ch in "%!\r\n"):
        raise ValueError("reserved Cargo lane path cannot be represented safely by cmd.exe")
    quoted = False
    result = []
    for ch in command:
        if ch == '"':
            quoted = not quoted
        elif not quoted and ch in "^&|<>()":
            result.append("^")
        result.append(ch)
    return "".join(result)


def _cargo_watch_exec_with_target_dir(
    command: str, target_dir: Path, *, working_dir: Path | None = None, shell: str | None = None,
) -> str:
    _require_cargo_watch_shell(shell)
    words = _cargo_watch_words(command)
    if not words:
        raise ValueError("Cargo watch exec command is empty")
    argv = [value for _, _, value in words]
    separator = argv.index("--") if "--" in argv else len(argv)
    build_commands = {
        "b", "c", "t", "r", "d", "clean", "rustdoc", "package", "install",
        "publish", "bench", "build", "check", "clippy", "doc", "fix",
        "llvm-cov", "run", "rustc", "test",
    }
    if not separator or argv[0] not in build_commands:
        raise ValueError("Unsupported Cargo watch exec command in a reserved lane")
    removed = []
    i = 1
    while i < separator:
        key, equals, value = argv[i].partition("=")
        if key != "--target-dir":
            i += 1
            continue
        end = i + (1 if equals else 2)
        candidate = value if equals else argv[i + 1] if end <= separator else ""
        if not candidate or candidate.startswith("--"):
            raise ValueError("Cargo watch exec command has a malformed --target-dir option")
        if working_dir is None and not Path(candidate).is_absolute():
            raise ValueError("relative Cargo watch --target-dir requires an explicit --workdir")
        _require_reserved_target_dir(candidate, target_dir, cwd=working_dir)
        removed.append((words[i][0], words[end - 1][1]))
        i = end
    target_dir = target_dir.absolute()
    pinned = _pin_native_cargo_build_dir(["--target-dir", str(target_dir)], target_dir)
    rendered = _cargo_watch_cmd_join(pinned)
    cursor = 0
    head = []
    for start, end in removed:
        head.append(command[cursor:start])
        cursor = end
    boundary = words[separator][0] if separator < len(words) else len(command)
    head.append(command[cursor:boundary])
    return "".join(head) + " " + rendered + (" " + command[boundary:] if boundary < len(command) else "")


# Nextest's -P/--profile selects test execution policy; its Cargo build profile
# is --cargo-profile.
NEXTEST_GLOBAL_OPTIONS_WITH_VALUES = {
    "--color",
    "--manifest-path",
    "--config-file",
    "--user-config-file",
    "--tool-config-file",
    "-P",
    "--profile",
}


_CARGO_GLOBAL_OPTIONS_WITH_VALUES = {"--color", "--config", "-C", "-Z"}


def _cargo_global_option(command, index, global_options_with_values, *, short_flags="qvhV"):
    """Return (option, value, width) for a recognized value-taking option."""
    token = command[index]

    def separated(option):
        if index + 1 >= len(command) or command[index + 1] == "--":
            raise ValueError(f"Cargo option {option} requires a value")
        return option, command[index + 1], 2

    if token.startswith("--"):
        option, equals, value = token.partition("=")
        if option in global_options_with_values:
            return (option, value, 1) if equals else separated(option)
    elif token.startswith("-"):
        for offset, short in enumerate(token[1:], start=1):
            option = f"-{short}"
            if option in global_options_with_values:
                attached = token[offset + 1:]
                return (option, attached.removeprefix("="), 1) if attached else separated(option)
            if short not in short_flags:
                break
    return None


def _cargo_subcommand_index(
    command: Sequence[str],
    *,
    start_index: int = 1,
    global_options_with_values: set[str] | None = None,
) -> int | None:
    index = start_index
    if index == 1 and index < len(command) and command[index].startswith("+"):
        index += 1
    if global_options_with_values is None:
        global_options_with_values = _CARGO_GLOBAL_OPTIONS_WITH_VALUES
    while index < len(command):
        argument = command[index]
        if argument == "--":
            return None
        if not argument.startswith("-"):
            return index
        option = _cargo_global_option(command, index, global_options_with_values)
        index += option[2] if option is not None else 1
    return None


def _cargo_target_dir_is_present(
    command: list[str],
    *,
    start_index: int,
    target_dir: Path,
    working_dir: Path | None = None,
) -> bool:
    """Validate explicit selectors and pin accepted spellings to the locked path."""
    present = False
    index = start_index
    while index < len(command):
        argument = command[index]
        if argument == "--":
            break
        if argument == "--target-dir":
            if index + 1 >= len(command) or command[index + 1] == "--":
                raise ValueError("Cargo --target-dir requires a path value")
            _require_reserved_target_dir(command[index + 1], target_dir, cwd=working_dir)
            command[index + 1] = str(target_dir)
            present = True
            index += 2
            continue
        if argument.startswith("--target-dir="):
            _require_reserved_target_dir(
                argument.removeprefix("--target-dir="),
                target_dir,
                cwd=working_dir,
            )
            command[index] = f"--target-dir={target_dir}"
            present = True
        index += 1
    return present


def _pin_native_cargo_build_dir(command: list[str], target_dir: Path) -> list[str]:
    # Native --config scopes the reservation to this Cargo invocation. An
    # exported build directory would make nested Cargo wait on the parent's lock.
    separator = command.index("--") if "--" in command else len(command)
    config = f"build.build-dir={json.dumps(target_dir.as_posix(), ensure_ascii=False)}"
    return [*command[:separator], "--config", config, *command[separator:]]


def _cargo_command_with_target_dir(
    command: Sequence[str],
    target_dir: Path,
    *,
    cwd: Path | None = None,
) -> list[str]:
    result = list(command)
    cargo_index = _cargo_invocation_index(result)
    if cargo_index is None:
        return result
    if cargo_index:
        return result[:cargo_index] + _cargo_command_with_target_dir(
            result[cargo_index:], target_dir, cwd=cwd,
        )
    # resolve() on user spellings validates their effective destination. The
    # injected spelling is the owner's absolute reservation, not the alias.
    target_dir = target_dir.absolute()
    cargo_cwd = _cargo_working_directory(result, cwd)
    subcommand_index = _cargo_subcommand_index(result)
    if subcommand_index is None:
        return result
    subcommand = result[subcommand_index]
    target_arg = str(target_dir)
    if subcommand == "nextest":
        nextest_index = _cargo_subcommand_index(
            result,
            start_index=subcommand_index + 1,
            global_options_with_values=NEXTEST_GLOBAL_OPTIONS_WITH_VALUES,
        )
        if nextest_index is None:
            return result
        if result[nextest_index] not in {"archive", "run", "r", "list", "bench", "b"}:
            if result[nextest_index] in {"help", "show-config", "self"}:
                return result
            raise ValueError("Unsupported Cargo nextest command in a reserved lane")
        if not _cargo_target_dir_is_present(
            result,
            start_index=nextest_index + 1,
            target_dir=target_dir,
            working_dir=cargo_cwd,
        ):
            result[nextest_index + 1:nextest_index + 1] = ["--target-dir", target_arg]
        return _pin_native_cargo_build_dir(result, target_dir)
    if subcommand == "watch":
        index = subcommand_index + 1
        has_exec = False
        exec_arguments: list[tuple[int, str, str]] = []
        working_dir = None
        shell = None
        value_options = {
            "-d",
            "--delay",
            "--env-file",
            "-E",
            "--env",
            "--features",
            "-i",
            "--ignore",
            "-B",
            "-L",
            "--use-shell",
            "-w",
            "--watch",
            "-C",
            "--workdir",
        }
        while index < len(result):
            argument = result[index]
            # Clap also accepts -qxcheck and -qscommand. Split flag prefixes
            # before inspecting the value-taking option, preserving the flags.
            if argument.startswith("-") and not argument.startswith("--"):
                short = argument[1:]
                flags = len(short) - len(short.lstrip("cqNhV"))
                if flags and short[flags : flags + 1] in {
                    "x",
                    "s",
                    "d",
                    "i",
                    "E",
                    "B",
                    "L",
                    "w",
                    "C",
                }:
                    result[index : index + 1] = [
                        "-" + short[:flags],
                        "-" + short[flags:],
                    ]
                    index += 1
                    argument = result[index]
            if argument == "--":
                if index + 1 < len(result):
                    raise ValueError(
                        "Cargo watch positional commands cannot enforce a reserved target; use --exec/-x"
                    )
                break
            if (
                argument.startswith("-s")
                or argument == "--shell"
                or argument.startswith("--shell=")
            ):
                raise ValueError(
                    "Cargo watch --shell/-s is not allowed inside a reserved lane; use --exec/-x so --target-dir can be enforced"
                )
            if argument in {"-x", "--exec"}:
                if index + 1 >= len(result):
                    raise ValueError("Cargo watch --exec/-x requires a command")
                index += 1
                exec_arguments.append((index, "", result[index]))
                has_exec = True
            elif argument.startswith("--exec="):
                exec_arguments.append(
                    (index, "--exec=", argument.removeprefix("--exec="))
                )
                has_exec = True
            elif argument.startswith("-x"):
                exec_arguments.append((index, "-x", argument[2:].removeprefix("=")))
                has_exec = True
            elif argument in value_options:
                if index + 1 >= len(result):
                    raise ValueError(f"Cargo watch {argument} requires a value")
                index += 1
                if argument in {"-C", "--workdir"}:
                    working_dir = cargo_cwd / result[index]
                elif argument == "--use-shell":
                    shell = result[index]
            elif argument.startswith("--workdir="):
                working_dir = cargo_cwd / argument.removeprefix("--workdir=")
            elif argument.startswith("--use-shell="):
                shell = argument.removeprefix("--use-shell=")
            elif argument.startswith("-C"):
                working_dir = cargo_cwd / argument[2:].removeprefix("=")
            elif not argument.startswith("-"):
                raise ValueError(
                    "Cargo watch positional commands cannot enforce a reserved target; use --exec/-x"
                )
            index += 1
        for exec_index, prefix, exec_command in exec_arguments:
            result[exec_index] = prefix + _cargo_watch_exec_with_target_dir(
                exec_command, target_dir, working_dir=working_dir, shell=shell
            )
        if not has_exec:
            result[index:index] = [
                "-x",
                _cargo_watch_exec_with_target_dir("check", target_dir, shell=shell),
            ]
        return result
    if subcommand not in {
        "b",
        "c",
        "t",
        "r",
        "d",
        "clean",
        "rustdoc",
        "package",
        "install",
        "publish",
        "bench",
        "build",
        "check",
        "clippy",
        "doc",
        "fix",
        "llvm-cov",
        "run",
        "rustc",
        "test",
    }:
        if subcommand in {
            "add",
            "remove",
            "rm",
            "fetch",
            "fmt",
            "generate-lockfile",
            "locate-project",
            "login",
            "logout",
            "metadata",
            "new",
            "init",
            "owner",
            "search",
            "tree",
            "update",
            "vendor",
            "verify-project",
            "version",
            "help",
            "report",
            "read-manifest",
            "uninstall",
            "info",
        }:
            return result
        raise ValueError(
            f"Unsupported Cargo command {subcommand!r} in a reserved lane; use an explicit build command"
        )
    if not _cargo_target_dir_is_present(
        result,
        start_index=subcommand_index + 1,
        target_dir=target_dir,
        working_dir=cargo_cwd,
    ):
        result[subcommand_index + 1:subcommand_index + 1] = ["--target-dir", target_arg]
    return _pin_native_cargo_build_dir(result, target_dir)


FREEZE_MESSAGE_FORMAT = "--message-format=json-render-diagnostics"


def _cargo_command_with_message_format(command: Sequence[str], *, structured_diagnostics=False) -> list[str]:
    result = list(command)
    options = result[: result.index("--")] if "--" in result else result
    if any(token == "--message-format" or token.startswith("--message-format=") for token in options):
        raise ValueError("--freeze-bundle sets Cargo's --message-format; remove it from the command")
    index = _cargo_subcommand_index(result) if result and Path(result[0]).stem.lower() == "cargo" else None
    if index is None:
        raise ValueError("--freeze-bundle requires a direct Cargo build command")
    message_format = "--message-format=json" if structured_diagnostics else FREEZE_MESSAGE_FORMAT
    return [*result[: index + 1], message_format, *result[index + 1 :]]
