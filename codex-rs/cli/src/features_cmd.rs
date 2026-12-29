use clap::Parser;
use codex_config::ConfigEditsBuilder;
use codex_core::config::ConfigBuilder;
use codex_core::config::find_codex_home_async;
use codex_features::FEATURES;
use codex_utils_cli::CliConfigOverrides;

use crate::FeatureToggles;

#[derive(Debug, Parser)]
pub(super) struct FeaturesCli {
    #[command(subcommand)]
    pub(super) sub: FeaturesSubcommand,
}

#[derive(Debug, Parser)]
pub(super) enum FeaturesSubcommand {
    /// List known features with their effective state.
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
            for def in FEATURES {
                let name = def.key;
                let enabled = config.features.enabled(def.id);
                name_width = name_width.max(name.len());
                rows.push((name, enabled));
            }
            rows.sort_unstable_by_key(|(name, _)| *name);

            for (name, enabled) in rows {
                out_println!("{name:<name_width$}  {enabled}")?;
            }
        }
        FeaturesSubcommand::Enable(FeatureSetArgs { feature }) => {
            enable_feature_in_config(&feature).await?;
        }
        FeaturesSubcommand::Disable(FeatureSetArgs { feature }) => {
            disable_feature_in_config(&feature).await?;
        }
    }
    Ok(())
}

async fn enable_feature_in_config(feature: &str) -> anyhow::Result<()> {
    FeatureToggles::validate_feature(feature)?;
    let codex_home = find_codex_home_async().await?;
    ConfigEditsBuilder::new(&codex_home)
        .set_feature_enabled(feature, /*enabled*/ true)
        .apply()
        .await?;
    out_println!("Enabled feature `{feature}` in config.toml.")?;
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
