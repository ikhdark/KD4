//! Apply KD4's formatter pin only to its own Rust workspace. Never select a
//! toolchain for builds, modify rustup defaults or request installation.
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_pty::environment_receipt::prepared_environment_value;

use super::CommandInvocation;
use super::CommandPreflightError;
use super::CommandPreflightOutcome;
use super::local_search_path;
use super::matches_ignore_ascii_case;

pub(super) struct Formatter {
    home: PathBuf,
}

fn format_command(program: &str, args: &[String]) -> bool {
    matches_ignore_ascii_case(program, &["rustfmt", "rustfmt.exe"])
        || (matches_ignore_ascii_case(program, &["cargo", "cargo.exe"])
            && args.first().is_some_and(|arg| arg == "fmt"))
}

/// Only unwrap our exact non-installing launch for mutation and exit analysis.
/// This is not a safety exemption for rustup or arbitrary wrapper children.
pub(crate) fn rustup_child(argv: &[String]) -> Option<&[String]> {
    let [launcher, run, name, program, args @ ..] = argv else {
        return None;
    };
    (launcher == "rustup"
        && run == "run"
        && (name == "nightly" || dated(name))
        && format_command(program, args))
    .then_some(&argv[3..])
}

fn dated(name: &str) -> bool {
    name.strip_prefix("nightly-").is_some_and(|date| {
        date.len() == 10
            && date.bytes().enumerate().all(|(i, byte)| match i {
                4 | 7 => byte == b'-',
                _ => byte.is_ascii_digit(),
            })
    })
}

pub(super) fn candidate(
    invocation: &CommandInvocation,
    env: &HashMap<String, String>,
) -> Option<Formatter> {
    let head = match invocation {
        CommandInvocation::Argv { program, args } => {
            let operands = match args.as_slice() {
                [first, rest @ ..] if first.starts_with('+') => rest,
                all => all,
            };
            if !format_command(program, operands) {
                return None;
            }
            program.as_str()
        }
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            script.split_whitespace().next()?
        }
    };
    if !matches_ignore_ascii_case(head, &["rustfmt", "rustfmt.exe", "cargo", "cargo.exe"])
        || prepared_environment_value(env, "RUSTUP_TOOLCHAIN").is_some()
        || prepared_environment_value(env, "RUSTFMT").is_some()
    {
        return None;
    }
    let home = prepared_environment_value(env, "RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            Some(Path::new(prepared_environment_value(env, "USERPROFILE")?).join(".rustup"))
        })?;
    Some(Formatter { home })
}

fn prefix(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(1024)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn workspace(cwd: &Path, cargo: bool, args: &[String]) -> Option<PathBuf> {
    let root = cwd
        .ancestors()
        .find(|dir| {
            dir.file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case("codex-rs"))
        })
        .map(Path::to_owned)
        .unwrap_or_else(|| cwd.join("codex-rs"));
    let root = local_search_path(&root)?;
    if !root.join("rustfmt.toml").is_file() || !root.join("rust-toolchain.toml").is_file() {
        return None;
    }
    let mut explicit = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let target = match arg {
            "--config-path" => args.next()?,
            "--manifest-path" if cargo => args.next()?,
            _ if arg.starts_with("--config-path=")
                || (cargo && arg.starts_with("--manifest-path=")) =>
            {
                arg.split_once('=')?.1
            }
            "--edition" | "--style-edition" | "--config" | "--color" | "--emit"
            | "--file-lines" | "--print-config"
                if !cargo =>
            {
                args.next()?;
                continue;
            }
            _ if cargo || arg.starts_with('-') => continue,
            _ => arg,
        };
        if !local_search_path(&cwd.join(target))?.starts_with(&root) {
            return None;
        }
        explicit = true;
    }
    (explicit || local_search_path(cwd)?.starts_with(&root)).then_some(root)
}

impl Formatter {
    fn installed<'a>(&self, pin: &'a str) -> Option<&'a str> {
        let home = local_search_path(&self.home)?.join("toolchains");
        let host = format!("{}-pc-windows-msvc", std::env::consts::ARCH);
        for name in [pin, "nightly"] {
            let dir = home.join(format!("{name}-{host}"));
            if !dir.join("bin/rustfmt.exe").is_file() {
                continue;
            }
            if !dir.join("bin/cargo.exe").is_file() || !dir.join("bin/cargo-fmt.exe").is_file() {
                continue;
            }
            if name == pin
                || prefix(&dir.join("lib/rustlib/multirust-channel-manifest.toml"))?
                    .lines()
                    .take(3)
                    .any(|line| line == format!("date = \"{}\"", &pin[8..]))
            {
                return Some(name);
            }
        }
        None
    }

    pub(super) fn select(
        &self,
        invocation: &CommandInvocation,
        command: &[String],
        cwd: &Path,
    ) -> Result<Option<CommandPreflightOutcome>, CommandPreflightError> {
        let candidate;
        let argv = if invocation.is_argv() {
            command
        } else {
            let Some(parsed) = codex_shell_command::powershell::parse_noprofile_powershell_command_into_direct_argv(command) else {
                return Ok(None);
            };
            candidate = parsed;
            &candidate.argv
        };
        let Some((program, args)) = argv.split_first() else {
            return Ok(None);
        };
        let (selector, args) = match args {
            [first, tail @ ..] if first.starts_with('+') => (Some(&first[1..]), tail),
            _ => (None, args),
        };
        if !format_command(program, args) || args.iter().any(|arg| arg.starts_with('@')) {
            return Ok(None);
        }
        let cargo = matches_ignore_ascii_case(program, &["cargo", "cargo.exe"]);
        let Some(root) = workspace(cwd, cargo, args) else {
            return Ok(None);
        };
        let Some(versions) = root
            .parent()
            .and_then(|repo| prefix(&repo.join("scripts/common/tool_versions.py")))
        else {
            return Ok(None);
        };
        let Some(pin) = versions.lines().find_map(|line| {
            line.strip_prefix("RUSTFMT_TOOLCHAIN = \"")?
                .strip_suffix('"')
                .filter(|s| dated(s))
        }) else {
            return Ok(None);
        };
        // A copied compiler pin is the common failing invocation. Preserve
        // deliberate requests for a different version or a custom toolchain.
        if let Some(name) = selector
            && name != "stable"
            && name != pin
            && name != "nightly"
            && !prefix(&root.join("rust-toolchain.toml")).is_some_and(|config| {
                config
                    .lines()
                    .any(|line| line == format!("channel = \"{name}\""))
            })
        {
            return Ok(None);
        }
        let selected = self.installed(pin).ok_or_else(|| CommandPreflightError {
            issue: None,
            message: format!("KD4 requires {pin} with rustfmt. No matching installed formatter found; nothing was installed or run."),
        })?;
        let mut arguments = vec!["run".to_owned(), selected.to_owned(), program.clone()];
        arguments.extend_from_slice(args);
        let direct = CommandInvocation::Argv {
            program: "rustup".into(),
            args: arguments,
        };
        let rewritten = if invocation.is_argv() {
            direct
        } else {
            let Some(script) = direct
                .direct_argv()
                .and_then(|argv| super::powershell_invocation(invocation, &argv))
            else {
                return Ok(None);
            };
            script
        };
        Ok(Some(CommandPreflightOutcome {
            validation_invocations: vec![rewritten.clone()],
            invocation: rewritten,
            repair_notice: Some(format!(
                "KD4 formatting uses {pin} (rustup run {selected}); build toolchain unchanged."
            )),
            advisory: None,
        }))
    }
}
