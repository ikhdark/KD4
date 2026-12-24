//! Parse the multitool command line and preserve argument order across command levels.

use clap::Args;
use clap::CommandFactory;
use clap::FromArgMatches;
use clap::Parser;
use codex_features::user_settable_feature_for_key;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::SharedCliOptions;

use crate::MultitoolCli;
use crate::SandboxAction;
use crate::Subcommand;
use crate::debug_cmd::DebugCommand;
use crate::debug_cmd::DebugSubcommand;

#[derive(Debug, Default, Parser, Clone)]
pub(super) struct FeatureToggles {
    /// Enable a feature (repeatable). Equivalent to `-c features.<name>=true`.
    #[arg(long = "enable", value_name = "FEATURE", action = clap::ArgAction::Append, global = true)]
    enable: Vec<String>,

    /// Disable a feature (repeatable). Equivalent to `-c features.<name>=false`.
    #[arg(long = "disable", value_name = "FEATURE", action = clap::ArgAction::Append, global = true)]
    disable: Vec<String>,
}

impl FeatureToggles {
    fn scope_to_each_command_level(command: clap::Command) -> clap::Command {
        let mut command = if command.get_arguments().any(|arg| arg.get_id() == "enable") {
            command
        } else {
            Self::augment_args(command)
        }
        .mut_arg("enable", |arg| arg.global(false))
        .mut_arg("disable", |arg| arg.global(false));
        for subcommand in command.get_subcommands_mut() {
            *subcommand = Self::scope_to_each_command_level(std::mem::take(subcommand));
        }
        command
    }

    fn ordered_config_overrides(
        matches: &clap::ArgMatches,
    ) -> Result<CliConfigOverrides, clap::Error> {
        let mut raw_overrides = Vec::new();
        let mut level = Some(matches);
        while let Some(matches) = level {
            let mut occurrences = Vec::new();
            for (id, enabled) in [
                ("raw_overrides", None),
                ("enable", Some(true)),
                ("disable", Some(false)),
            ] {
                if let (Some(indices), Some(values)) =
                    (matches.indices_of(id), matches.get_many::<String>(id))
                {
                    for (index, value) in indices.zip(values) {
                        let value = if let Some(enabled) = enabled {
                            Self::validate_feature(value).map_err(|error| {
                                clap::Error::raw(
                                    clap::error::ErrorKind::ValueValidation,
                                    error.to_string(),
                                )
                            })?;
                            format!("features.{value}={enabled}")
                        } else {
                            value.clone()
                        };
                        occurrences.push((index, value));
                    }
                }
            }
            occurrences.sort_by_key(|(index, _)| *index);
            raw_overrides.extend(occurrences.into_iter().map(|(_, value)| value));
            level = matches.subcommand().map(|(_, matches)| matches);
        }
        Ok(CliConfigOverrides { raw_overrides })
    }

    pub(super) fn validate_feature(feature: &str) -> anyhow::Result<()> {
        if user_settable_feature_for_key(feature).is_some() {
            return Ok(());
        }
        anyhow::bail!("Unknown feature flag: {feature}")
    }
}

/// Parses the command line, keeping config overrides at their original command
/// levels before applying precedence.
///
/// Raw config and feature spellings share last-occurrence precedence, and are
/// handed to consumers exactly once instead of replaying propagated child copies.
pub(super) fn parse_multitool_cli(args: impl IntoIterator<Item = std::ffi::OsString>) -> MultitoolCli {
    try_parse_multitool_cli(args).unwrap_or_else(|error| error.exit())
}

fn try_parse_multitool_cli(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<MultitoolCli, clap::Error> {
    let args: Vec<std::ffi::OsString> = args.into_iter().collect();
    let setup_child_delimited = args
        .iter()
        .position(|arg| arg == "--")
        .is_some_and(|index| args.get(index + 1).is_some_and(|arg| arg == "setup"));
    let command = MultitoolCli::command();
    let matches = command.clone().try_get_matches_from(&args)?;
    if let Some(exec) = matches.subcommand_matches("exec") {
        codex_exec::Cli::validate_command(exec, &args)?;
    }
    let has_overrides = matches.get_many::<String>("raw_overrides").is_some()
        || matches.get_many::<String>("enable").is_some()
        || matches.get_many::<String>("disable").is_some();
    let config_overrides = if has_overrides {
        let scoped_command = FeatureToggles::scope_to_each_command_level(
            CliConfigOverrides::scope_to_each_command_level(command.clone()),
        );
        let scoped_matches = scoped_command.try_get_matches_from(&args)?;
        FeatureToggles::ordered_config_overrides(&scoped_matches)?
    } else {
        CliConfigOverrides::default()
    };
    let matches = if has_overrides {
        let trailing_child_values = trailing_child_value_count(&command, &matches);
        command.try_get_matches_from(without_config_flags(args, trailing_child_values))?
    } else {
        matches
    };
    let mut cli = MultitoolCli::from_arg_matches(&matches)?;
    cli.config_overrides = config_overrides;
    match &mut cli.subcommand {
        Some(Subcommand::Exec(exec)) => {
            let (_, exec_matches) = matches.subcommand().ok_or_else(|| {
                MultitoolCli::command().error(clap::error::ErrorKind::MissingSubcommand, "expected exec")
            })?;
            exec.apply_cli_image_order(exec_matches);
        }
        Some(Subcommand::Debug(DebugCommand {
            subcommand: DebugSubcommand::PromptInput(prompt),
        })) => {
            let (_, prompt_matches) = matches
                .subcommand()
                .and_then(|(_, debug_matches)| debug_matches.subcommand())
                .ok_or_else(|| MultitoolCli::command().error(
                    clap::error::ErrorKind::MissingSubcommand,
                    "expected debug prompt-input",
                ))?;
            SharedCliOptions::merge_image_paths_in_arg_order(
                prompt_matches,
                &mut prompt.images,
                &mut prompt.image_paths,
            );
        }
        _ if !cli.root.images.is_empty() || !cli.root.image_paths.is_empty() => {
            return Err(MultitoolCli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "root -i/--image and --image-path are supported with exec and debug prompt-input",
            ));
        }
        _ => {}
    }
    SharedCliOptions::merge_image_paths_in_arg_order(
        &matches,
        &mut cli.root.shared.images,
        &mut cli.root.image_paths,
    );
    if cli.root.permissions.is_some()
        && !matches!(
            cli.subcommand.as_ref(),
            Some(
                Subcommand::Exec(_)
                    | Subcommand::Doctor(_)
                    | Subcommand::Debug(DebugCommand {
                        subcommand: DebugSubcommand::PromptInput(_),
                    })
            )
        )
    {
        return Err(MultitoolCli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "root --permissions is supported with exec, doctor, and debug prompt-input; for sandbox pass --permissions after the subcommand",
        ));
    }
    // Clap intentionally permits inherited global args on subcommands, so
    // args_conflicts_with_subcommands does not enforce this setup-only boundary.
    if let Some(Subcommand::Sandbox(sandbox)) = &cli.subcommand
        && ((!setup_child_delimited
            && sandbox
                .execution
                .command
                .first()
                .is_some_and(|command| command == "setup"))
            || (matches!(&sandbox.action, Some(SandboxAction::Setup(_)))
                && (cli.root.config_profile_v2.is_some()
                    || cli.root.cwd.is_some()
                    || sandbox.execution.config_profile.is_some()
                    || sandbox.execution.cwd.is_some())))
    {
        return Err(MultitoolCli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "sandbox setup does not support execution flags; use `sandbox [OPTIONS] -- setup ...` to run a child named setup",
        ));
    }
    Ok(cli)
}

/// Counts the argv suffix captured by a trailing var-arg positional, such as the
/// child command of `sandbox`, `mcp add`, or `execpolicy check`. Clap treats
/// every token after its first value as a value, never as a Codex flag.
fn trailing_child_value_count(command: &clap::Command, matches: &clap::ArgMatches) -> usize {
    let mut command = command;
    let mut matches = matches;
    loop {
        if let Some(count) = command
            .get_positionals()
            .filter(|arg| arg.is_trailing_var_arg_set())
            .find_map(|arg| matches.get_raw(arg.get_id().as_str()))
            .map(Iterator::count)
        {
            return count;
        }
        let Some((name, sub_matches)) = matches.subcommand() else {
            return 0;
        };
        let Some(sub_command) = command.find_subcommand(name) else {
            return 0;
        };
        command = sub_command;
        matches = sub_matches;
    }
}

fn without_config_flags(
    mut args: Vec<std::ffi::OsString>,
    trailing_child_values: usize,
) -> Vec<std::ffi::OsString> {
    // Clap exposes no mutable subcommand matches. Reparse the already-validated
    // argv without globals after preserving their canonical, ordered values.
    // Child-command values (for example `sandbox bash -c ...`) stay verbatim.
    let child_args = args.split_off(args.len().saturating_sub(trailing_child_values));
    let mut args = args.into_iter();
    let mut filtered: Vec<_> = args.next().into_iter().collect();
    while let Some(arg) = args.next() {
        let text = arg.to_str().unwrap_or_default();
        if text == "--" {
            filtered.push(arg);
            filtered.extend(args);
            break;
        }
        if matches!(text, "-c" | "--config" | "--enable" | "--disable") {
            let _ = args.next();
        } else if !(text.starts_with("-c")
            || text.starts_with("--config=")
            || text.starts_with("--enable=")
            || text.starts_with("--disable="))
        {
            filtered.push(arg);
        }
    }
    filtered.extend(child_args);
    filtered
}
