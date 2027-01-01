//! Parse the multitool command line and preserve argument order across command levels.

use clap::Args;
use clap::CommandFactory;
use clap::FromArgMatches;
use clap::Parser;
use clap::builder::Resettable;
use codex_features::feature_for_key;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::SharedCliOptions;

use crate::MultitoolCli;
use crate::Subcommand;
use crate::debug_cmd::DebugCommand;
use crate::debug_cmd::DebugSubcommand;
use crate::root_options::reject_unread_root_options;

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
    /// Declares `-c`, `--enable` and `--disable` as non-global arguments on every
    /// level, so each level's matches keep only that level's values. Plain clap
    /// globals would keep only the deepest level's. Only the root declares them.
    fn scope_to_each_command_level(mut command: clap::Command) -> clap::Command {
        for id in ["raw_overrides", "enable", "disable"] {
            command = command.mut_arg(id, |arg| arg.global(false));
        }
        for subcommand in command.get_subcommands_mut() {
            // `augment_args` also replaces the description that help shows.
            let about = Resettable::from(subcommand.get_about().cloned());
            let long_about = Resettable::from(subcommand.get_long_about().cloned());
            let with_options = Self::augment_args(CliConfigOverrides::augment_args(
                std::mem::take(subcommand),
            ));
            *subcommand = Self::scope_to_each_command_level(
                with_options.about(about).long_about(long_about),
            );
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
        if feature_for_key(feature).is_some() {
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
    let command = FeatureToggles::scope_to_each_command_level(MultitoolCli::command());
    let matches = command.try_get_matches_from(args)?;
    let mut cli = MultitoolCli::from_arg_matches(&matches)?;
    cli.config_overrides = FeatureToggles::ordered_config_overrides(&matches)?;
    reject_unread_root_options(&cli.root, &cli.subcommand).map_err(|message| {
        MultitoolCli::command().error(clap::error::ErrorKind::ArgumentConflict, message)
    })?;
    match &mut cli.subcommand {
        Subcommand::Exec(exec) => {
            let (_, exec_matches) = matches.subcommand().ok_or_else(|| {
                MultitoolCli::command().error(clap::error::ErrorKind::MissingSubcommand, "expected exec")
            })?;
            exec.apply_cli_image_order(exec_matches);
        }
        Subcommand::Debug(DebugCommand {
            subcommand: DebugSubcommand::PromptInput(prompt),
        }) => {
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
        _ => {}
    }
    SharedCliOptions::merge_image_paths_in_arg_order(
        &matches,
        &mut cli.root.shared.images,
        &mut cli.root.image_paths,
    );
    Ok(cli)
}
