//! Recognize Cargo Watch's default check and visible check children for refusal only.

use super::{ValidationPolicyClassification as Policy, combine_policy_classifications};
use super::{policy_argv, policy_cmd_script, policy_script};

pub(super) fn policy_cargo_watch(
    args: &[String], depth: usize, leaves: &mut Vec<Vec<String>>,
) -> Policy {
    const VALUES: &[&str] = &[
        "-d", "--delay", "--env-file", "-E", "--env", "--features", "-i", "--ignore",
        "-B", "-L", "-w", "--watch", "-C", "--workdir",
    ];
    let mut children = Vec::new();
    let mut shell = "cmd";
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            // A trailing positional command overrides the default Cargo check.
            if args.next().is_some() { return Policy::Opaque; }
            break;
        }
        let (mut flag, mut value) = arg.split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        if let Some(short) = flag.strip_prefix('-').filter(|s| !s.starts_with('-')) {
            let switches = short.trim_start_matches(['c', 'q', 'N']);
            if matches!(switches, "h" | "V") { return Policy::ReadOnly; }
            if let Some(name) = switches.get(..1) && matches!(name, "x" | "s" | "d" | "i" | "E" | "B" | "L" | "w" | "C") {
                value = switches.get(1..).filter(|rest| !rest.is_empty()).or(value);
                flag = match name {
                    "x" => "-x", "s" => "-s", "d" => "-d", "i" => "-i", "E" => "-E",
                    "B" => "-B", "L" => "-L", "w" => "-w", "C" => "-C",
                    _ => unreachable!(),
                };
            }
        }
        match flag {
            "--help" | "--version" => return Policy::ReadOnly,
            "-x" | "--exec" | "-s" | "--shell" => {
                let Some(body) = value.or_else(|| args.next()) else { return Policy::Opaque; };
                children.push((matches!(flag, "-x" | "--exec"), body));
            }
            "--use-shell" => {
                let Some(value) = value.or_else(|| args.next()) else { return Policy::Opaque; };
                shell = value;
            }
            flag if VALUES.contains(&flag) => {
                if value.is_none() && args.next().is_none() { return Policy::Opaque; }
            }
            flag if !flag.starts_with('-') => return Policy::Opaque,
            _ => {}
        }
    }
    if children.is_empty() {
        return Policy::Checks;
    }
    combine_policy_classifications(children.into_iter().map(|(cargo, body)| {
        let command = if cargo { format!("cargo {body}") } else { body.to_owned() };
        let binary = shell.rsplit(['/', '\\']).next().unwrap_or(shell).to_ascii_lowercase();
        match binary.trim_end_matches(".exe") {
            "cmd" => policy_cmd_script(&command, &[], depth + 1, leaves),
            "powershell" | "pwsh" => policy_script(&command, &[], true, depth + 1, leaves),
            "bash" | "sh" | "zsh" | "dash" | "ash" | "ksh" => {
                policy_script(&command, &[], false, depth + 1, leaves)
            }
            "none" => shlex::split(&command)
                .and_then(|words| words.split_first().map(|(program, args)| {
                    policy_argv(program, args, &[], depth + 1, leaves)
                })).unwrap_or(Policy::Opaque),
            _ => Policy::Opaque,
        }.refusal_only()
    })).refusal_only()
}
