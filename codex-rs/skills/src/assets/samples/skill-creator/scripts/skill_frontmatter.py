"""Read the YAML frontmatter shared by the skill creation and validation tools."""


def read_frontmatter(path):
    try:
        import yaml
    except ModuleNotFoundError as exc:
        if exc.name != "yaml":
            raise
        raise ValueError("PyYAML is required to read skill frontmatter") from exc

    try:
        with path.open(encoding="utf-8-sig") as stream:
            if stream.readline().rstrip(" \t\n") != "---":
                raise ValueError("No YAML frontmatter found")
            lines = []
            for line in stream:
                # Document delimiters start in column one. An indented '---' is YAML content.
                if line.rstrip(" \t\n") == "---":
                    break
                lines.append(line)
            else:
                raise ValueError("Invalid frontmatter format: missing closing delimiter")
    except FileNotFoundError as exc:
        raise ValueError("SKILL.md not found") from exc
    except (OSError, UnicodeError) as exc:
        raise ValueError(f"Unable to read SKILL.md: {exc}") from exc

    try:
        document = yaml.safe_load("".join(lines))
    except yaml.YAMLError as exc:
        raise ValueError(f"Invalid YAML in frontmatter: {exc}") from exc
    except (RecursionError, ValueError) as exc:
        raise ValueError("Invalid YAML in frontmatter: unsupported nesting or scalar value") from exc
    if not isinstance(document, dict):
        raise ValueError("Frontmatter must be a YAML dictionary")
    return document
