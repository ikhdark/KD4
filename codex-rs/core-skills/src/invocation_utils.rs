use std::collections::HashMap;
use std::path::Path;

use crate::SkillLoadOutcome;
use crate::SkillMetadata;
use codex_protocol::parse_command::ParsedCommand;
use codex_shell_command::parse_command::parse_command_impl;
use codex_utils_absolute_path::AbsolutePathBuf;

pub(crate) fn build_implicit_skill_path_indexes<'a>(
    skills: impl Iterator<Item = (usize, &'a SkillMetadata)>,
) -> (
    HashMap<AbsolutePathBuf, usize>,
    HashMap<AbsolutePathBuf, usize>,
) {
    let mut by_scripts_dir = HashMap::new();
    let mut by_skill_doc_path = HashMap::new();
    for (index, skill) in skills {
        by_skill_doc_path.entry(skill.path_to_skills_md.clone()).or_insert(index);
        for alias in &skill.discovery_paths {
            by_skill_doc_path.entry(alias.clone()).or_insert(index);
        }

        if let Some(skill_dir) = skill.path_to_skills_md.parent() {
            let scripts_dir = canonicalize_if_exists(&skill_dir.join("scripts"));
            by_scripts_dir.entry(scripts_dir).or_insert(index);
        }
    }

    (by_scripts_dir, by_skill_doc_path)
}

pub fn detect_implicit_skill_invocation_for_command(
    outcome: &SkillLoadOutcome,
    command: &str,
    workdir: &AbsolutePathBuf,
) -> Option<SkillMetadata> {
    let detect = |tokens: Vec<String>| {
        detect_skill_script_run(outcome, tokens.as_slice(), workdir)
            .or_else(|| detect_skill_doc_read(outcome, tokens.as_slice(), workdir))
    };

    detect(tokenize_command(command)).or_else(|| {
        (cfg!(windows) && command.contains('\\'))
            .then(|| detect(tokenize_keeping_backslashes(command)))
            .flatten()
    })
}

fn tokenize_command(command: &str) -> Vec<String> {
    shlex::split(command)
        .unwrap_or_else(|| command.split_whitespace().map(str::to_string).collect())
}

/// Splits on unquoted whitespace and drops the quotes. POSIX splitting treats a
/// backslash as an escape, which consumes the separators of a Windows path in
/// PowerShell script text such as `python .\scripts\run.py`.
fn tokenize_keeping_backslashes(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut in_token = false;
    for ch in command.chars() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn script_run_token(tokens: &[String]) -> Option<&str> {
    const RUNNERS: [&str; 10] = [
        "python", "python3", "bash", "zsh", "sh", "node", "deno", "ruby", "perl", "pwsh",
    ];
    const SCRIPT_EXTENSIONS: [&str; 7] = [".py", ".sh", ".js", ".ts", ".rb", ".pl", ".ps1"];

    let runner_token = tokens.first()?;
    let runner = command_basename(runner_token).to_ascii_lowercase();
    let runner = runner.strip_suffix(".exe").unwrap_or(&runner);
    if !RUNNERS.contains(&runner) {
        return None;
    }

    let mut arguments = tokens.iter().skip(1);
    let mut deno_subcommand = runner != "deno";
    let script_token = loop {
        let token = arguments.next()?.as_str();
        if runner == "pwsh" && token.eq_ignore_ascii_case("-file") {
            break arguments.next()?.as_str();
        }
        if token == "--" && deno_subcommand {
            break arguments.next()?.as_str();
        }
        if !token.starts_with('-') {
            if !deno_subcommand {
                if token != "run" {
                    return None;
                }
                deno_subcommand = true;
                continue;
            }
            break token;
        }
        // Unknown switches can consume the next token or select a non-file
        // mode. Only skip recognized options with no separate operand.
        let no_operand = match runner {
            "python" | "python3" => matches!(token, "-B" | "-E" | "-I" | "-O" | "-OO" | "-s" | "-S" | "-u" | "-v" | "-q"),
            "bash" | "zsh" | "sh" => matches!(token, "-e" | "-u" | "-x" | "--noprofile" | "--norc"),
            "node" => matches!(token, "--no-warnings" | "--enable-source-maps"),
            "deno" => matches!(token, "-A" | "--allow-all" | "--quiet")
                || token.split_once('=').is_some_and(|(flag, _)| matches!(flag, "--allow-read" | "--allow-write" | "--allow-env" | "--allow-net" | "--config")),
            "pwsh" => ["-NoProfile", "-NoLogo", "-NonInteractive"].iter().any(|flag| token.eq_ignore_ascii_case(flag)),
            _ => false,
        };
        if !no_operand {
            return None;
        }
    };
    if SCRIPT_EXTENSIONS
        .iter()
        .any(|extension| script_token.to_ascii_lowercase().ends_with(extension))
    {
        return Some(script_token);
    }

    None
}

fn detect_skill_script_run(
    outcome: &SkillLoadOutcome,
    tokens: &[String],
    workdir: &AbsolutePathBuf,
) -> Option<SkillMetadata> {
    let script_token = script_run_token(tokens)?;
    let script_path = Path::new(script_token);
    let script_path = canonicalize_if_exists(&workdir.join(script_path));

    for path in script_path.ancestors() {
        if let Some(index) = outcome.implicit_skills_by_scripts_dir.get(&path) {
            return outcome.skills.get(*index).cloned();
        }
    }

    None
}

fn detect_skill_doc_read(
    outcome: &SkillLoadOutcome,
    tokens: &[String],
    workdir: &AbsolutePathBuf,
) -> Option<SkillMetadata> {
    for command in parse_command_impl(tokens) {
        if let ParsedCommand::Read { path, .. } = command {
            let candidate_path = canonicalize_if_exists(&workdir.join(path.as_path()));
            if let Some(index) = outcome.implicit_skills_by_doc_path.get(&candidate_path) {
                return outcome.skills.get(*index).cloned();
            }
        }
    }

    None
}

fn command_basename(command: &str) -> String {
    Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
        .to_string()
}

fn canonicalize_if_exists(path: &AbsolutePathBuf) -> AbsolutePathBuf {
    path.canonicalize().unwrap_or_else(|_| path.clone())
}
