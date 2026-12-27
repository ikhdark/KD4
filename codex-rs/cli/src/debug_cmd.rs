mod run_turn;

use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_core::build_models_manager;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_home::CodexHomeUserInstructionsProvider;
use codex_login::AuthManager;
use codex_protocol::user_input::UserInput;
use codex_utils_cli::CliConfigOverrides;
use std::path::PathBuf;
use std::sync::Arc;

use crate::RootOptions;
use crate::loader_overrides_for_profile;
use crate::write_stdout_with;
pub(super) use run_turn::DebugRunTurnCommand;
pub(super) use run_turn::run_debug_run_turn_command;

#[derive(Debug, Parser)]
pub(super) struct DebugCommand {
    #[command(subcommand)]
    pub(super) subcommand: DebugSubcommand,
}

#[derive(Debug, clap::Subcommand)]
pub(super) enum DebugSubcommand {
    /// Render the authenticated model catalog as JSON.
    Models,

    /// Render the model-visible prompt input list as JSON.
    PromptInput(DebugPromptInputCommand),

    /// Run one real turn offline with a scripted or recorded model and print what happened as JSON.
    RunTurn(DebugRunTurnCommand),
}

#[derive(Debug, Parser)]
pub(super) struct DebugPromptInputCommand {
    /// Optional user prompt to append after session context.
    #[arg(value_name = "PROMPT")]
    prompt: Option<String>,

    /// Image(s) to attach to the user prompt. Repeat -i or use comma-separated paths.
    /// For a filename containing a comma, use --image-path.
    #[arg(
        long = "image",
        short = 'i',
        value_name = "FILE",
        value_delimiter = ',',
        num_args = 1
    )]
    pub(super) images: Vec<PathBuf>,

    /// Attach one literal image path per occurrence, without comma splitting.
    #[arg(long = "image-path", value_name = "FILE", num_args = 1)]
    pub(super) image_paths: Vec<PathBuf>,
}

pub(super) async fn run_debug_prompt_input_command(
    cmd: DebugPromptInputCommand,
    root_config_overrides: CliConfigOverrides,
    root: RootOptions,
    arg0_paths: Arg0DispatchPaths,
) -> anyhow::Result<()> {
    let loader_overrides =
        loader_overrides_for_profile(root.shared.config_profile_v2.as_ref()).await?;
    let shared = root.shared;
    let cli_kv_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;

    let overrides = ConfigOverrides {
        model: shared.model,
        approval_policy: root.approval_policy.map(Into::into),
        default_permissions: shared.permissions,
        cwd: shared.cwd,
        codex_self_exe: arg0_paths.codex_self_exe,
        bypass_hook_trust: shared.bypass_hook_trust.then_some(true),
        additional_writable_roots: shared.add_dir,
        ..Default::default()
    };
    let config = ConfigBuilder::default()
        .cli_overrides(cli_kv_overrides)
        .harness_overrides(overrides)
        .loader_overrides(loader_overrides)
        .build()
        .await?;

    let mut input = shared
        .images
        .into_iter()
        .chain(cmd.images)
        .map(|path| UserInput::LocalImage { path, detail: None })
        .collect::<Vec<_>>();
    if let Some(prompt) = cmd.prompt {
        input.push(UserInput::Text {
            text: codex_utils_string::normalize_newlines(prompt).into_owned(),
            text_elements: Vec::new(),
        });
    }

    let user_instructions_provider = Arc::new(CodexHomeUserInstructionsProvider::new(
        config.codex_home.clone(),
    ));
    let prompt_input = codex_core::build_prompt_input(
        config,
        input,
        /*state_db*/ None,
        user_instructions_provider,
    )
    .await?;
    out_println!("{}", serde_json::to_string_pretty(&prompt_input)?)?;

    Ok(())
}

pub(super) async fn run_debug_models_command(
    root_config_overrides: CliConfigOverrides,
) -> anyhow::Result<()> {
    let cli_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;
    let config = ConfigBuilder::default()
        .cli_overrides(cli_overrides)
        .build()
        .await?;
    let auth_manager = AuthManager::shared_from_config(&config).await;
    let models_manager = build_models_manager(&config, auth_manager);
    let catalog = models_manager
        .raw_model_catalog(config.http_client_factory())
        .await?;

    use std::io::Write as _;
    write_stdout_with(|stdout| {
        serde_json::to_writer(&mut *stdout, &catalog)?;
        stdout.write_all(b"\n")
    })?;
    Ok(())
}
