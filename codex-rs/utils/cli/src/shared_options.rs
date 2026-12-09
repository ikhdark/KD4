//! Shared command-line flags used by both interactive and non-interactive Codex entry points.

use clap::Args;
use codex_protocol::config_types::ProfileV2Name;
use std::path::PathBuf;

#[derive(Args, Clone, Debug, Default)]
pub struct SharedCliOptions {
    /// Image(s) to attach to the initial prompt. Repeat -i or use comma-separated paths.
    /// For a filename containing a comma, use --image-path.
    #[arg(
        long = "image",
        short = 'i',
        value_name = "FILE",
        value_delimiter = ',',
        num_args = 1
    )]
    pub images: Vec<PathBuf>,

    /// Model the agent should use.
    #[arg(long, short = 'm')]
    pub model: Option<String>,

    /// Layer $CODEX_HOME/<name>.config.toml on top of the base user config.
    #[arg(long = "profile", short = 'p')]
    pub config_profile_v2: Option<ProfileV2Name>,

    /// Select a named permissions profile instead of the configured default.
    #[arg(long = "permissions", value_name = "PROFILE")]
    pub permissions: Option<String>,

    /// Run enabled hooks without requiring persisted hook trust for this invocation.
    /// DANGEROUS. Intended only for automation that already vets hook sources.
    #[arg(long = "dangerously-bypass-hook-trust", default_value_t = false)]
    pub bypass_hook_trust: bool,

    /// Tell the agent to use the specified directory as its working root.
    #[clap(long = "cd", short = 'C', value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Additional workspace roots, materialized into `:workspace_roots` permission entries.
    #[arg(long = "add-dir", value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
    pub add_dir: Vec<PathBuf>,
}

impl SharedCliOptions {
    /// Combine image flags at a single command level in command-line order.
    /// Clap gives each comma-split value its own index, preserving list order.
    pub fn merge_image_paths_in_arg_order(
        matches: &clap::ArgMatches,
        images: &mut Vec<PathBuf>,
        literal_paths: &mut Vec<PathBuf>,
    ) {
        if images.is_empty() || literal_paths.is_empty() {
            images.append(literal_paths);
            return;
        }
        let mut paths: Vec<_> = ["images", "image_paths"]
            .into_iter()
            .flat_map(|id| {
                matches
                    .indices_of(id)
                    .into_iter()
                    .flatten()
                    .zip(matches.get_many::<PathBuf>(id).into_iter().flatten())
            })
            .collect();
        paths.sort_unstable_by_key(|(index, _)| *index);
        *images = paths.into_iter().map(|(_, path)| path.clone()).collect();
        literal_paths.clear();
    }

    /// [`Self::apply_subcommand_overrides`] does for resumed sessions.
    pub fn inherit_exec_root_options(&mut self, root: &Self) {
        let subcommand = std::mem::replace(self, root.clone());
        self.apply_subcommand_overrides(subcommand);
    }

    /// Layers options given after a subcommand over these root options.
    ///
    /// Values set on the subcommand win, flags stay enabled if either level
    /// set them, and lists append the subcommand's entries after the root's.
    pub fn apply_subcommand_overrides(&mut self, subcommand: Self) {
        let Self {
            images,
            model,
            config_profile_v2,
            permissions,
            bypass_hook_trust,
            cwd,
            add_dir,
        } = subcommand;

        if let Some(model) = model {
            self.model = Some(model);
        }
        if let Some(config_profile_v2) = config_profile_v2 {
            self.config_profile_v2 = Some(config_profile_v2);
        }
        if let Some(permissions) = permissions {
            self.permissions = Some(permissions);
        }
        if bypass_hook_trust {
            self.bypass_hook_trust = true;
        }
        if let Some(cwd) = cwd {
            self.cwd = Some(cwd);
        }
        if !images.is_empty() {
            self.images.extend(images);
        }
        if !add_dir.is_empty() {
            self.add_dir.extend(add_dir);
        }
    }
}

