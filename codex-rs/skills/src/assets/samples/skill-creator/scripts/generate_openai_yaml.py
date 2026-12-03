#!/usr/bin/env python3
"""
OpenAI YAML Generator - Creates agents/openai.yaml for a skill folder.

Usage:
    generate_openai_yaml.py <skill_dir> [--name <skill_name>] [--interface key=value]
"""

import argparse
import json
import os
import re
import stat
import sys
import tempfile
from pathlib import Path

from skill_frontmatter import read_frontmatter

ACRONYMS = {
    "GH",
    "MCP",
    "API",
    "CI",
    "CLI",
    "LLM",
    "PDF",
    "PR",
    "UI",
    "URL",
    "SQL",
}

BRANDS = {
    "openai": "OpenAI",
    "openapi": "OpenAPI",
    "github": "GitHub",
    "pagerduty": "PagerDuty",
    "datadog": "DataDog",
    "sqlite": "SQLite",
    "fastapi": "FastAPI",
}

SMALL_WORDS = {"and", "or", "to", "up", "with"}

ALLOWED_INTERFACE_KEYS = {
    "display_name",
    "short_description",
    "icon_small",
    "icon_large",
    "brand_color",
    "default_prompt",
}


def yaml_quote(value):
    encoded = json.dumps(value, ensure_ascii=False)
    # YAML also treats these Unicode characters as breaks or nonprintable.
    return re.sub(r"[\x7f-\x9f\u2028\u2029\ud800-\udfff\ufffe\uffff]",
                  lambda match: f"\\u{ord(match[0]):04x}", encoded)


def format_display_name(skill_name):
    words = [word for word in skill_name.split("-") if word]
    formatted = []
    for index, word in enumerate(words):
        lower = word.lower()
        upper = word.upper()
        if upper in ACRONYMS:
            formatted.append(upper)
            continue
        if lower in BRANDS:
            formatted.append(BRANDS[lower])
            continue
        if index > 0 and lower in SMALL_WORDS:
            formatted.append(lower)
            continue
        formatted.append(word.capitalize())
    return " ".join(formatted)


def generate_short_description(display_name):
    description = f"Help with {display_name} tasks"

    if len(description) < 25:
        description = f"Help with {display_name} tasks and workflows"
    if len(description) < 25:
        description = f"Help with {display_name} tasks with guidance"

    if len(description) > 64:
        description = f"Help with {display_name}"
    if len(description) > 64:
        description = f"{display_name} helper"
    if len(description) > 64:
        description = f"{display_name} tools"
    if len(description) > 64:
        suffix = " helper"
        max_name_length = 64 - len(suffix)
        trimmed = display_name[:max_name_length].rstrip()
        description = f"{trimmed}{suffix}"
    if len(description) > 64:
        description = description[:64].rstrip()

    if len(description) < 25:
        description = f"{description} workflows"
        if len(description) > 64:
            description = description[:64].rstrip()

    return description


def read_frontmatter_name(skill_dir):
    try:
        frontmatter = read_frontmatter(Path(skill_dir) / "SKILL.md")
    except ValueError as exc:
        print(f"[ERROR] {exc}")
        return None
    name = frontmatter.get("name", "")
    if not isinstance(name, str) or not name.strip():
        print("[ERROR] Frontmatter 'name' is missing or invalid.")
        return None
    return name.strip()


def parse_interface_overrides(raw_overrides):
    overrides = {}
    optional_order = []
    for item in raw_overrides:
        if "=" not in item:
            print(f"[ERROR] Invalid interface override '{item}'. Use key=value.")
            return None, None
        key, value = item.split("=", 1)
        key = key.strip()
        value = value.strip()
        if not key:
            print(f"[ERROR] Invalid interface override '{item}'. Key is empty.")
            return None, None
        if key not in ALLOWED_INTERFACE_KEYS:
            allowed = ", ".join(sorted(ALLOWED_INTERFACE_KEYS))
            print(f"[ERROR] Unknown interface field '{key}'. Allowed: {allowed}")
            return None, None
        overrides[key] = value
        if (
            key not in ("display_name", "short_description")
            and key not in optional_order
        ):
            optional_order.append(key)
    return overrides, optional_order


def replace_metadata(output_path, contents):
    # Preserve symlinked metadata targets and the old file's permission bits.
    output_path = output_path.resolve()
    try:
        mode = stat.S_IMODE(output_path.stat().st_mode)
    except FileNotFoundError:
        mode = None
    with tempfile.TemporaryDirectory(prefix=".openai-yaml-", dir=output_path.parent) as scratch:
        staged = Path(scratch) / output_path.name
        staged.write_text(contents, encoding="utf-8")
        if mode is not None:
            staged.chmod(mode)
        os.replace(staged, output_path)


def write_openai_yaml(skill_dir, skill_name, raw_overrides):
    overrides, optional_order = parse_interface_overrides(raw_overrides)
    if overrides is None:
        return None

    output_path = Path(skill_dir) / "agents" / "openai.yaml"
    payload = None
    existing_interface = {}
    if output_path.exists():
        try:
            import yaml
        except ModuleNotFoundError as exc:
            if exc.name != "yaml":
                raise
            print("[ERROR] PyYAML is required to update existing agents/openai.yaml.")
            return None

        try:
            payload = yaml.safe_load(output_path.read_text(encoding="utf-8"))
        except (OSError, ValueError, RecursionError, OverflowError, yaml.YAMLError) as exc:
            print(f"[ERROR] Cannot read existing agents/openai.yaml: {exc}")
            return None
        if not isinstance(payload, dict) or not isinstance(
            payload.get("interface", {}), dict
        ):
            print("[ERROR] Existing agents/openai.yaml and interface must be mappings.")
            return None
        existing_interface = payload.get("interface", {})

    for field in ("display_name", "short_description"):
        if not overrides.get(field) and field in existing_interface and not isinstance(
            existing_interface[field], str
        ):
            print(f"[ERROR] Existing interface.{field} must be a string.")
            return None

    display_name = (
        overrides.get("display_name")
        or existing_interface.get("display_name")
        or format_display_name(skill_name)
    )
    short_description = (
        overrides.get("short_description")
        or existing_interface.get("short_description")
        or generate_short_description(display_name)
    )

    if not (25 <= len(short_description) <= 64):
        print(
            "[ERROR] short_description must be 25-64 characters "
            f"(got {len(short_description)})."
        )
        return None

    interface_lines = [
        "interface:",
        f"  display_name: {yaml_quote(display_name)}",
        f"  short_description: {yaml_quote(short_description)}",
    ]

    for key in optional_order:
        value = overrides.get(key)
        if value is not None:
            interface_lines.append(f"  {key}: {yaml_quote(value)}")

    # Codex reads skill metadata as UTF-8 regardless of the platform locale.
    if payload is None:
        contents = "\n".join(interface_lines) + "\n"
    else:
        # Regeneration updates UI fields, not invocation policy or dependencies.
        payload["interface"] = {
            **existing_interface,
            **overrides,
            "display_name": display_name,
            "short_description": short_description,
        }
        contents = yaml.safe_dump(payload, allow_unicode=True, sort_keys=False)
    try:
        output_path.parent.mkdir(parents=True, exist_ok=True)
        replace_metadata(output_path, contents)
    except (OSError, UnicodeError, RuntimeError) as exc:
        print(f"[ERROR] Cannot write agents/openai.yaml: {exc}")
        return None
    print("[OK] Created agents/openai.yaml")
    return output_path


def main():
    parser = argparse.ArgumentParser(
        description="Create agents/openai.yaml for a skill directory.",
    )
    parser.add_argument("skill_dir", help="Path to the skill directory")
    parser.add_argument(
        "--name",
        help="Skill name override (defaults to SKILL.md frontmatter)",
    )
    parser.add_argument(
        "--interface",
        action="append",
        default=[],
        help="Interface override in key=value format (repeatable)",
    )
    args = parser.parse_args()

    skill_dir = Path(args.skill_dir).resolve()
    if not skill_dir.exists():
        print(f"[ERROR] Skill directory not found: {skill_dir}")
        sys.exit(1)
    if not skill_dir.is_dir():
        print(f"[ERROR] Path is not a directory: {skill_dir}")
        sys.exit(1)

    skill_name = args.name or read_frontmatter_name(skill_dir)
    if not skill_name:
        sys.exit(1)

    result = write_openai_yaml(skill_dir, skill_name, args.interface)
    if result:
        sys.exit(0)
    sys.exit(1)


if __name__ == "__main__":
    main()
