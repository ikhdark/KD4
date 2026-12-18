use clap::Parser;
use codex_core::config::ConfigBuilder;
use codex_core::config::edit::ConfigEditsBuilder;
use codex_core::config::find_codex_home_async;
use codex_features::Stage;
use codex_features::feature_for_key;
use codex_features::user_settable_features;
use codex_utils_cli::CliConfigOverrides;

use crate::FeatureToggles;

#[derive(Debug, Parser)]
pub(super) struct FeaturesCli {
    #[command(subcommand)]
    pub(super) sub: FeaturesSubcommand,
}

#[derive(Debug, Parser)]
pub(super) enum FeaturesSubcommand {
    /// List known features with their stage and effective state.
    List,
    /// Enable a feature in config.toml.
    Enable(FeatureSetArgs),
    /// Disable a feature in config.toml.
    Disable(FeatureSetArgs),
}

#[derive(Debug, Parser)]
pub(super) struct FeatureSetArgs {
    /// Feature key to update (see `codex features list`).
    feature: String,
}

fn stage_str(stage: Stage) -> &'static str {
    match stage {
        Stage::UnderDevelopment => "under development",
        Stage::Experimental { .. } => "experimental",
        Stage::Stable => "stable",
        Stage::Deprecated => "deprecated",
        Stage::Internal => "internal",
    }
}

pub(super) async fn run(
    sub: FeaturesSubcommand,
    root_config_overrides: CliConfigOverrides,
) -> anyhow::Result<()> {
    match sub {
        FeaturesSubcommand::List => {
            let cli_kv_overrides = root_config_overrides
                .parse_overrides()
                .map_err(anyhow::Error::msg)?;

            let config = ConfigBuilder::default()
                .cli_overrides(cli_kv_overrides)
                .build()
                .await?;
            let mut rows = Vec::new();
            let mut name_width = 0;
            let mut stage_width = 0;
            for def in user_settable_features() {
                let name = def.key;
                let stage = stage_str(def.stage);
                let enabled = config.features.enabled(def.id);
                name_width = name_width.max(name.len());
                stage_width = stage_width.max(stage.len());
                rows.push((name, stage, enabled));
            }
            rows.sort_unstable_by_key(|(name, _, _)| *name);

            for (name, stage, enabled) in rows {
                out_println!("{name:<name_width$}  {stage:<stage_width$}  {enabled}")?;
            }
        }
        FeaturesSubcommand::Enable(FeatureSetArgs { feature }) => {
            enable_feature_in_config(&feature, &root_config_overrides).await?;
        }
        FeaturesSubcommand::Disable(FeatureSetArgs { feature }) => {
            disable_feature_in_config(&feature).await?;
        }
    }
    Ok(())
}

async fn enable_feature_in_config(
    feature: &str,
    overrides: &CliConfigOverrides,
) -> anyhow::Result<()> {
    FeatureToggles::validate_feature(feature)?;
    let codex_home = find_codex_home_async().await?;
    ConfigEditsBuilder::new(&codex_home)
        .set_feature_enabled(feature, /*enabled*/ true)
        .apply()
        .await?;
    out_println!("Enabled feature `{feature}` in config.toml.")?;
    maybe_print_under_development_feature_warning(&codex_home, feature, overrides).await;
    Ok(())
}

async fn disable_feature_in_config(feature: &str) -> anyhow::Result<()> {
    FeatureToggles::validate_feature(feature)?;
    let codex_home = find_codex_home_async().await?;
    ConfigEditsBuilder::new(&codex_home)
        .set_feature_enabled(feature, /*enabled*/ false)
        .apply()
        .await?;
    out_println!("Disabled feature `{feature}` in config.toml.")?;
    Ok(())
}

async fn maybe_print_under_development_feature_warning(
    codex_home: &std::path::Path,
    feature: &str,
    overrides: &CliConfigOverrides,
) {
    let Some(feature) = feature_for_key(feature) else {
        return;
    };
    if !matches!(feature.stage(), Stage::UnderDevelopment) {
        return;
    }
    let config = match async {
        let overrides = overrides.parse_overrides().map_err(anyhow::Error::msg)?;
        ConfigBuilder::default()
            .cli_overrides(overrides)
            .build()
            .await
            .map_err(anyhow::Error::from)
    }
    .await
    {
        Ok(config) => config,
        Err(error) => {
            eprintln!(
                "Feature was enabled, but its warning configuration could not be loaded: {error:#}"
            );
            return;
        }
    };
    let config_path = codex_home.join(codex_config::CONFIG_TOML_FILE);
    let effective = config.config_layer_stack.effective_config();
    if let Some(event) = codex_features::unstable_features_warning_event(
        effective.get("features").and_then(toml::Value::as_table),
        config.suppress_unstable_features_warning,
        &config.features,
        &config_path.display().to_string(),
    ) && let codex_protocol::protocol::EventMsg::Warning(warning) = event.msg
    {
        eprintln!("{}", warning.message);
    }
}
