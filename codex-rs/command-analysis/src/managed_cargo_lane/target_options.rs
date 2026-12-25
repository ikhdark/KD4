//! Owns reading the Cargo options that change where artifacts go.

use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::validation::cargo_option;
use codex_shell_command::validation::cargo_option_args;

use super::cargo_command::cargo_builtin;
use super::rejection::rejected;

pub(super) struct TargetOptions<'a> {
    pub(super) cwd: PathBuf,
    pub(super) target: Option<String>,
    pub(super) overrides: Vec<String>,
    pub(super) manifest: Option<String>,
    pub(super) install_path: Option<&'a str>,
}

pub(super) fn read_target_options<'a>(
    args: &'a [String],
    subcommand_index: usize,
    subcommand: &str,
    cwd: &Path,
    alias_expanded: bool,
) -> Result<TargetOptions<'a>, String> {
    let mut cwd = cwd.to_path_buf();
    let mut target = None;
    let mut overrides = Vec::new();
    let mut manifest = None;
    let mut install_path = None;
    let mut tokens = cargo_option_args(args, subcommand_index).iter().enumerate();
    while let Some((index, arg)) = tokens.next() {
        let (key, inline) = cargo_option(arg);
        // -C is a global switch, not a trailing argument of an alias.
        if key == "-C" && index > subcommand_index {
            continue;
        }
        // An external plugin can give -m unrelated semantics. Preserve the
        // long-form check for every plugin; expand configured aliases below.
        if key == "--manifest-path" && !arg.starts_with("--")
            && !cargo_builtin(subcommand)
            && !matches!(subcommand, "b" | "c" | "d" | "r" | "t" | "clippy")
        {
            continue;
        }
        if matches!(key, "--target-dir" | "--config" | "--manifest-path" | "-C")
            || (key == "--path" && subcommand == "install")
        {
            let value = inline
                .or_else(|| tokens.next().map(|(_, value)| value.as_str()))
                .ok_or_else(|| rejected("A target-affecting Cargo option has no value."))?;
            match key {
                "--target-dir" => target = Some(value.to_string()),
                "--config" => overrides.push(value.to_string()),
                "--manifest-path" => manifest = Some(value.to_string()),
                "--path" => install_path = Some(value),
                // Cargo changes cwd before expanding aliases, not again for -C
                // options introduced by an alias.
                "-C" if !alias_expanded => cwd = cwd.join(value),
                "-C" => {}
                _ => unreachable!(),
            }
        }
    }
    Ok(TargetOptions { cwd, target, overrides, manifest, install_path })
}
