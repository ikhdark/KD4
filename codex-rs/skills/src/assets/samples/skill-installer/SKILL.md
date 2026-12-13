---
name: skill-installer
description: Install Codex skills into $CODEX_HOME/skills from a curated list or a GitHub repo path. Use when a user asks to list installable skills, install a curated skill, or install a skill from another repo (including private repos).
metadata:
  short-description: Install curated skills from openai/skills or other repos
---

# Skill Installer

Helps install skills. By default these are from https://github.com/openai/skills/tree/main/skills/.curated, but users can also provide other locations. Experimental skills live in https://github.com/openai/skills/tree/main/skills/.experimental and can be installed the same way.

Use the helper scripts based on the task:
- List skills when the user asks what is available, or if the user uses this skill without specifying what to do. Default listing is `.curated`, but you can pass `--path skills/.experimental` when they ask about experimental skills.
- Install from the curated list when the user provides a skill name.
- Install from another repo when the user provides a GitHub repo/path (including private repos).

Install skills with the helper scripts.

ZIP downloads stream to temporary storage and validate the archive, including
unselected members, before installing. Archive size and acquisition time are
bounded; use `--method git` for a repository that exceeds the archive budget.
GitHub listing requests have a 30-second response deadline. On Windows, Git
acquisition requires a Job Object. If Windows refuses containment, the
installer stops without launching Git; use ZIP installation where available.
For a GitHub tree or blob URL whose ref contains slashes, provide the complete
ref with `--ref` to disambiguate it from the skill path.

## Communication

When listing skills, output approximately as follows, depending on the context of the user's request. If they ask about experimental skills, list from `.experimental` instead of `.curated` and label the source accordingly:
"""
Skills from {repo}:
1. skill-1
2. skill-2 (already installed)
3. ...
Which ones would you like installed?
"""

After installing a skill, tell the user it will be available on their next turn.

## Scripts

These scripts use the network. Use already-permitted network access; request additional permissions only when needed and allowed by the active policy. Never request escalation when the policy forbids it.

- `python scripts/list-skills.py` (prints skills list with installed annotations)
- `python scripts/list-skills.py --format json`
- Example (experimental list): `python scripts/list-skills.py --path skills/.experimental`
- `python scripts/install-skill-from-github.py --repo <owner>/<repo> --path <path/to/skill> [<path/to/skill> ...]`
- `python scripts/install-skill-from-github.py --url https://github.com/<owner>/<repo>/tree/<ref>/<path>`
- Example (experimental skill): `python scripts/install-skill-from-github.py --repo openai/skills --path skills/.experimental/<skill-name>`

## Behavior and Options

- `--method auto` tries direct download first and falls back to Git sparse checkout on HTTP 401, 403, or 404.
- Aborts if the destination skill directory already exists.
- The helper defaults to the legacy `$CODEX_HOME/skills/<skill-name>` location (`~/.codex/skills` when unset or empty). Pass `--dest` to use the personal `$HOME/.agents/skills` root instead.
- Multiple `--path` values install multiple skills in one run, each named from its path basename. `--name` overrides the destination name only for a single-path install; it is ignored when multiple paths are supplied.
- Options: `--ref <ref>` (default `main`), `--dest <path>`, `--method auto|download|git`.

## Notes

- Curated listing is fetched from `https://github.com/openai/skills/tree/main/skills/.curated` via the GitHub API. If it is unavailable, explain the error and exit.
- Private GitHub repos can be accessed via existing git credentials or optional `GITHUB_TOKEN`/`GH_TOKEN` for download.
- Git fallback tries HTTPS first, then SSH.
- Bundled skills need no separate installation. For an explicitly requested separate copy, use a non-conflicting `--dest` or `--name`. Do not overwrite the managed `.system` directory; the helper rejects existing destinations.
- The listing's installed annotations come from immediate subdirectories of the legacy `$CODEX_HOME/skills` root; they neither validate those folders nor inventory all discovered skills.
