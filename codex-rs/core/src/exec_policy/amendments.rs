use codex_execpolicy::Decision;
use codex_execpolicy::Evaluation;
use codex_execpolicy::MatchOptions;
use codex_execpolicy::Policy;
use codex_execpolicy::RuleMatch;
use codex_protocol::approvals::ExecPolicyAmendment;

static BANNED_PREFIX_SUGGESTIONS: &[&[&str]] = &[
    &["python3"],
    &["python3", "-"],
    &["python3", "-c"],
    &["python"],
    &["python", "-"],
    &["python", "-c"],
    &["py"],
    &["py", "-3"],
    &["pythonw"],
    &["pyw"],
    &["pypy"],
    &["pypy3"],
    &["git"],
    &["bash"],
    &["bash", "-lc"],
    &["sh"],
    &["sh", "-c"],
    &["sh", "-lc"],
    &["zsh"],
    &["zsh", "-lc"],
    &["/bin/zsh"],
    &["/bin/zsh", "-lc"],
    &["/bin/bash"],
    &["/bin/bash", "-lc"],
    &["pwsh"],
    &["pwsh", "-Command"],
    &["pwsh", "-c"],
    &["powershell"],
    &["powershell", "-Command"],
    &["powershell", "-c"],
    &["powershell.exe"],
    &["powershell.exe", "-Command"],
    &["powershell.exe", "-c"],
    &["env"],
    &["sudo"],
    &["node"],
    &["node", "-e"],
    &["perl"],
    &["perl", "-e"],
    &["ruby"],
    &["ruby", "-e"],
    &["php"],
    &["php", "-r"],
    &["lua"],
    &["lua", "-e"],
    &["osascript"],
    &["deno"],
    &["deno", "run"],
    &["deno", "eval"],
    &["bun"],
    &["bun", "run"],
    &["bun", "-e"],
    &["bun", "--eval"],
    &["uv"],
    &["uv", "run"],
    &["uv", "tool", "run"],
    &["uvx"],
    &["pipx"],
    &["pipx", "run"],
    &["julia"],
    &["julia", "-e"],
    &["Rscript"],
    &["Rscript", "-e"],
    &["go"],
    &["go", "run"],
    &["awk"],
    &["gawk"],
    &["mawk"],
    &["tclsh"],
    &["dotnet"],
    &["dotnet", "run"],
    &["dotnet", "exec"],
    &["cmd"],
    &["cmd", "/c"],
    &["cmd", "/C"],
    &["mshta"],
    &["rundll32"],
    &["regsvr32"],
    &["wscript"],
    &["cscript"],
    &["msbuild"],
    &["installutil"],
    &["wsl"],
    &["wsl", "-e"],
    &["wsl", "--exec"],
];

pub(super) fn approval_prefix_is_broad(prefix: &[String]) -> bool {
    let Some(program) = prefix.first() else {
        return true;
    };
    // A runtime remains broad when addressed by an absolute path or its Windows
    // executable spelling. Preserve argument matching for specific scripts.
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    // A cmd prefix containing only switches still permits an arbitrary command
    // body. Recognize combinations and casing without banning a fixed body.
    if program == "cmd"
        && prefix[1..].iter().all(|arg| {
            matches!(
                arg.to_ascii_lowercase().as_str(),
                "/c" | "/k"
                    | "/d"
                    | "/q"
                    | "/s"
                    | "/a"
                    | "/u"
                    | "/e:on"
                    | "/e:off"
                    | "/f:on"
                    | "/f:off"
                    | "/v:on"
                    | "/v:off"
            )
        })
    {
        return true;
    }
    let args = &prefix[1..];
    let python = matches!(program, "python" | "python3" | "pythonw" | "py" | "pyw" | "pypy" | "pypy3")
        || program.strip_prefix("python3.").is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit()));
    let shell = matches!(program, "bash" | "sh" | "zsh");
    let powershell = matches!(program, "powershell" | "pwsh");
    let script_runtime = python || shell || powershell
        || matches!(program, "node" | "perl" | "ruby" | "php" | "lua" | "julia" | "rscript" | "bun");
    if script_runtime && args.iter().all(|arg| arg.starts_with('-')) {
        return true;
    }
    // An interpreter prefix is not fixed when its last option introduces
    // the script/command and the operand has not yet been bound.
    if let Some(last) = args.last() {
        let lower = last.to_ascii_lowercase();
        if (python && matches!(last.as_str(), "-c" | "-m" | "-"))
            || (shell && last.starts_with('-') && !last.starts_with("--") && last.contains('c'))
            || (powershell && matches!(lower.as_str(), "-command" | "-c" | "-commandwithargs"
                | "-encodedcommand" | "-e" | "-ec" | "-enc" | "-file" | "-f"))
            || (script_runtime && matches!(last.as_str(), "-e" | "--eval" | "-r" | "--require"))
        {
            return true;
        }
    }
    BANNED_PREFIX_SUGGESTIONS.iter().any(|banned| {
        prefix.len() == banned.len()
            && program.eq_ignore_ascii_case(banned[0])
            && prefix[1..]
                .iter()
                .map(String::as_str)
                .zip(banned[1..].iter().copied())
                .all(|(actual, banned)| {
                    if matches!(program, "pwsh" | "powershell") {
                        actual.eq_ignore_ascii_case(banned)
                    } else {
                        actual == banned
                    }
                })
    })
}

/// For a heuristic decision, propose the first command that produced it.
/// A requested prefix takes precedence only for prompts without any explicit
/// matches. An explicit allow on another segment still permits the precise
/// heuristic prompt amendment, but not a model-suggested prefix.
pub(super) fn derive_heuristic_amendment(
    evaluation: &Evaluation,
    prefix_rule: Option<&[String]>,
    exec_policy: &Policy,
    commands: &[Vec<String>],
    exec_policy_fallback: &impl Fn(&[String]) -> Decision,
    match_options: &MatchOptions,
) -> Option<ExecPolicyAmendment> {
    if evaluation.decision == Decision::Prompt
        && let Some(prefix) = prefix_rule
        && !evaluation.is_match()
        && !approval_prefix_is_broad(prefix)
        && prefix_rule_would_approve_all_commands(
            exec_policy,
            prefix,
            commands,
            exec_policy_fallback,
            match_options,
        )
    {
        return Some(ExecPolicyAmendment::new(prefix.to_vec()));
    }

    evaluation.matched_rules.iter().find_map(|rule_match| match rule_match {
        RuleMatch::HeuristicsRuleMatch { command, decision } if *decision == evaluation.decision => {
            Some(ExecPolicyAmendment::from(command.clone()))
        }
        _ => None,
    })
}

fn prefix_rule_would_approve_all_commands(
    exec_policy: &Policy,
    prefix_rule: &[String],
    commands: &[Vec<String>],
    exec_policy_fallback: &impl Fn(&[String]) -> Decision,
    match_options: &MatchOptions,
) -> bool {
    let mut policy_with_prefix_rule = exec_policy.clone();
    if policy_with_prefix_rule
        .add_prefix_rule(prefix_rule, Decision::Allow)
        .is_err()
    {
        return false;
    }

    commands.iter().all(|command| {
        policy_with_prefix_rule
            .check_with_options(command, exec_policy_fallback, match_options)
            .decision
            == Decision::Allow
    })
}
