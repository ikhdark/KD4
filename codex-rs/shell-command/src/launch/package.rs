//! Owns which script of its `package.json` a command starts, and the commands of that script.

use super::Package;
use super::arguments::node_command_index;
use super::arguments::node_options;
use super::tools::is_own_command;
use crate::cmd_lexer;

pub(super) struct PackageCall<'a> {
    name: &'a str,
    /// Another folder that the options choose.
    pub(super) folder: Option<&'a str>,
    /// Added to the script.
    arguments: Vec<String>,
    /// Whether `pretest` and `posttest` run around `test`.
    has_hooks: bool,
}

/// The script that a package manager or Node itself is asked for. Nothing where the options choose
/// other packages than the one of the folder.
pub(super) fn package_call<'a>(binary: &str, args: &'a [String]) -> Option<PackageCall<'a>> {
    const ELSEWHERE: &[&str] =
        &["--filter", "--filter-prod", "--recursive", "--workspace", "--workspaces", "-F", "-r", "-w", "-ws"];
    if binary == "node" {
        let options = node_options(args);
        let at = options.iter().position(|option| option == "--run")?;
        let arguments = args.get(at + 2..).unwrap_or_default().iter().skip_while(|arg| *arg == "--").cloned().collect();
        return Some(PackageCall { name: options.get(at + 1)?, folder: None, arguments, has_hooks: false });
    }
    if !matches!(binary, "npm" | "pnpm" | "yarn" | "bun") {
        return None;
    }
    let mut at = node_command_index(binary, args)?;
    if matches!(args[at].as_str(), "run" | "run-script") {
        at += 1 + node_command_index(binary, &args[at + 1..])?;
    } else if is_own_command(binary, &args[at]) {
        return None;
    }
    let name = match args[at].as_str() {
        "t" | "tst" if binary != "bun" => "test",
        name => name,
    };
    let tail = &args[at + 1..];
    // npm takes options up to `--`, the others only in front of the name.
    let own = if binary == "npm" { args.split(|arg| arg == "--").next().unwrap_or_default() } else { &args[..at] };
    if own.iter().any(|arg| ELSEWHERE.contains(&arg.split('=').next().unwrap_or(arg))) {
        return None;
    }
    let folder = own.iter().enumerate().find_map(|(index, arg)| {
        let (option, value) = arg.split_once('=').map_or((arg.as_str(), None), |(option, value)| (option, Some(value)));
        matches!(option, "--prefix" | "--dir" | "--cwd" | "-C").then(|| value.or_else(|| own.get(index + 1).map(String::as_str)))?
    });
    let arguments = match tail.iter().position(|arg| arg == "--") {
        Some(end) => tail[..end].iter().filter(|arg| binary != "npm" || !arg.starts_with('-')).chain(&tail[end + 1..]).cloned().collect(),
        None if binary == "npm" => {
            let mut words = Vec::new();
            let mut tail = tail.iter();
            while let Some(arg) = tail.next() {
                if !arg.starts_with('-') {
                    words.push(arg.clone());
                } else if matches!(arg.as_str(), "--prefix" | "-C") {
                    tail.next();
                }
            }
            words
        }
        None => tail.to_vec(),
    };
    Some(PackageCall { name, folder, arguments, has_hooks: binary != "pnpm" })
}

/// Tools that start several scripts, named by their arguments.
pub(super) fn lists_scripts(binary: &str) -> bool {
    matches!(binary, "concurrently" | "npm-run-all" | "npm-run-all2" | "run-p" | "run-s")
}

impl Package {
    /// The commands behind the call, with those of its hooks. Nothing without such a script.
    pub(super) fn commands(&self, call: &PackageCall<'_>) -> Option<Vec<Vec<String>>> {
        let hook = |when: &str| {
            let script = self.scripts.get(&format!("{when}{}", call.name)).filter(|_| call.has_hooks);
            script.and_then(|script| line_commands(script)).unwrap_or_default()
        };
        let mut commands = line_commands(self.scripts.get(call.name)?)?;
        commands.last_mut()?.extend(call.arguments.iter().cloned());
        Some([hook("pre"), commands, hook("post")].concat())
    }

    /// The commands that `run-s`, `run-p` or `concurrently` starts, each as its own line.
    pub(super) fn listed_commands(&self, binary: &str, args: &[String]) -> Option<Vec<Vec<String>>> {
        let named = binary != "concurrently";
        let mut commands = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg.starts_with('-') {
                if matches!(arg.as_str(), "-n" | "--names" | "-c" | "--prefix-colors" | "-p" | "--prefix" | "-m" | "-l" | "--max-parallel") && !named {
                    args.next();
                }
                continue;
            }
            let manager = ["npm:", "pnpm:", "yarn:", "bun:"].iter().find_map(|manager| arg.strip_prefix(manager));
            match manager.or(named.then_some(arg)) {
                Some(names) => commands.extend(self.matching(names).map(|name| ["npm", "run", name].map(str::to_owned).to_vec())),
                None => commands.extend(line_commands(arg)?),
            }
        }
        (!commands.is_empty()).then_some(commands)
    }

    /// `build:*` stands for every script of that kind.
    fn matching<'a>(&'a self, names: &'a str) -> impl Iterator<Item = &'a str> {
        // Arguments can follow the name in the same word.
        let names = names.split(' ').next().unwrap_or(names);
        let start = names.trim_end_matches('*');
        let is_kind = start.len() < names.len();
        let kinds = self.scripts.keys().map(String::as_str).filter(move |name| is_kind && name.starts_with(start) && *name != start.trim_end_matches(':'));
        kinds.chain((!is_kind).then_some(names))
    }
}

fn line_commands(line: &str) -> Option<Vec<Vec<String>>> {
    let commands = cmd_lexer::possible_commands(line)?;
    let is_assignment = |word: &String| {
        word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    };
    // `CI=1 jest`, as other systems write it.
    let commands = commands.into_iter().map(|command| command.into_iter().skip_while(is_assignment).collect::<Vec<_>>());
    Some(commands.filter(|command| !command.is_empty()).collect())
}
