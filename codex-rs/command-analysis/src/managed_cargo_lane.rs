//! Containment for recognizable raw Cargo launches, not an OS sandbox or a
//! claim about Cargo freshness. Managed Python/Just children are not tool calls.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::program_name;
use codex_shell_command::validation::is_execution_wrapper;

mod alias_expansion;
mod cargo_command;
mod configuration;
mod package_graph;
mod package_scope;
mod rejection;
mod shell_launch;
mod source_selection;
mod target_options;
mod visible_build;
mod wrapped_launch;

use alias_expansion::AliasExpansion;
use alias_expansion::expand_alias;
use configuration::CargoDirectories;
use configuration::ConfigReadBudget;
use configuration::ConfigWalk;
use configuration::artifact_directories;
use configuration::cargo_home;
use configuration::config_directories;
use configuration::managed_target;
use configuration::read_discovered_config;
pub use package_scope::cargo_package_scope;
pub use source_selection::CargoCompilationSources;
pub use source_selection::compilation_sources;
pub use cargo_command::cargo_operation;
pub(crate) use cargo_command::requests_source_changes;
use cargo_command::cargo_builtin;
use cargo_command::cargo_subcommand;
use cargo_command::is_cargo_program;
use cargo_command::raw_build;
use rejection::lane_entrypoint;
use rejection::rejected;
use shell_launch::check_shell_launch;
use target_options::read_target_options;
use visible_build::visibly_builds;
use wrapped_launch::check_wrapped_launch;

const SHELL_LAUNCH_UNRESOLVED: &str =
    "Cannot resolve Cargo's target through a process-launching shell builtin; use standalone argv.";
const READ_PERMISSION_REQUIRED: &str =
    "Cargo target admission requires unrestricted host filesystem read permissions; no configuration was read and no command was started.";
const RESERVE_THROUGH_ENTRYPOINT: &str =
    "Use that workspace's documented managed build/test entrypoint to reserve it before launching Cargo.";

#[derive(Debug)]
pub enum CargoAdmissionError {
    Refused(String),
    Worker(String),
}

pub async fn check_managed_cargo_admission(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    allow_native_filesystem_reads: bool,
) -> Result<(), CargoAdmissionError> {
    // Decode identity before taking the non-Cargo path: shell quoting and
    // EncodedCommand can hide even a literal Cargo program from a raw scan.
    if direct_shell_syntax(command).is_none()
        && command.first().is_none_or(|program| {
            let binary = program_name(program).to_ascii_lowercase();
            !is_execution_wrapper(&binary)
                && !matches!(
                    binary.as_str(),
                    "cargo" | "cargo-real" | "call" | "start-process" | "invoke-expression" | "iex" | "start"
                )
        })
    {
        return Ok(());
    }
    let (command, cwd, env) = (command.to_vec(), cwd.to_path_buf(), env.clone());
    crate::run_blocking_command_analysis(move || {
        let launch = Launch { cwd: &cwd, env: &env, depth: 0, allow_native_filesystem_reads, aliases: None };
        check(&command, launch, &mut AdmissionConfig::default())
    })
        .await
        .map_err(|error| CargoAdmissionError::Worker(rejected(&format!("Target admission worker failed: {error}"))))?
        .map_err(CargoAdmissionError::Refused)
}

#[derive(Default)]
struct AdmissionConfig {
    budget: ConfigReadBudget,
    discovered: HashMap<(PathBuf, Option<PathBuf>), (CargoDirectories, ConfigWalk)>,
}

/// Where one command of a launch runs, and what it was unwrapped from.
#[derive(Clone, Copy)]
struct Launch<'a> {
    cwd: &'a Path,
    env: &'a HashMap<String, String>,
    depth: usize,
    allow_native_filesystem_reads: bool,
    aliases: Option<&'a AliasExpansion<'a>>,
}

impl Launch<'_> {
    /// The command inside this one: a shell stage, a wrapped child or an
    /// expanded alias.
    fn inner(self) -> Self {
        Self { depth: self.depth + 1, ..self }
    }
}

fn check(command: &[String], launch: Launch<'_>, config: &mut AdmissionConfig) -> Result<(), String> {
    let Launch { cwd, env, depth, allow_native_filesystem_reads, aliases } = launch;
    if depth > 8 {
        return Err(rejected(
            "Too many indirect command wrappers to resolve the target.",
        ));
    }
    let Some((program, args)) = command.split_first() else {
        return Ok(());
    };
    if matches!(
        program_name(program).to_ascii_lowercase().as_str(),
        "start-process" | "invoke-expression" | "iex" | "start"
    ) && visibly_builds(&args.join(" "))
    {
        return Err(rejected(
            SHELL_LAUNCH_UNRESOLVED,
        ));
    }
    if let Some(shell) = direct_shell_syntax(command) {
        return check_shell_launch(command, args, shell, launch, config);
    }
    let binary = program_name(program).to_ascii_lowercase();
    if is_execution_wrapper(&binary) {
        return check_wrapped_launch(&binary, args, launch, config);
    }
    if program_name(program).eq_ignore_ascii_case("call") {
        return check(
            args.strip_prefix(&["--".to_string()]).unwrap_or(args),
            launch.inner(),
            config,
        );
    }
    if !is_cargo_program(program) {
        return Ok(());
    }
    let Some((subcommand_index, subcommand)) = cargo_subcommand(args) else {
        return Ok(());
    };
    if args[..subcommand_index]
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V"))
    {
        return Ok(());
    }
    if cargo_builtin(subcommand) && !raw_build(command) {
        return Ok(());
    }
    // Configuration, aliases, workspace membership and target identity below
    // use native reads. Refuse rather than skipping mandatory lane admission
    // or treating a sandboxed command as a grant for host-side inspection.
    if !allow_native_filesystem_reads {
        return Err(rejected(READ_PERMISSION_REQUIRED));
    }
    let options = read_target_options(args, subcommand_index, subcommand, cwd, aliases.is_some())?;
    let cwd = &options.cwd;
    // Even an explicit final-artifact directory does not override build-dir.
    // Unknown plugins use the same directory admission, not a name allowlist.
    let home = cargo_home(cwd, env);
    // install reloads configuration at --path or Cargo home, but resolves
    // relative CLI and environment overrides against the invocation cwd.
    let install_root = options.install_path.map(|path| cwd.join(path));
    let config_root = if subcommand == "install" {
        install_root.as_ref().or(home.as_ref())
            .ok_or_else(|| rejected("Cannot determine Cargo home for install configuration."))?
    } else {
        cwd
    };
    let (configured, walk) = match config.discovered.entry((config_root.clone(), home.clone())) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let mut configured = CargoDirectories::default();
            let mut walk = ConfigWalk::default();
            for dir in config_directories(config_root, home.as_deref()) {
                if let Some(layer) = read_discovered_config(&dir, &mut config.budget, &mut walk)? {
                    configured.merge(layer);
                }
            }
            entry.insert((configured, walk))
        }
    };
    // Cargo expands file/environment aliases before applying CLI --config.
    // Metadata probes also confirm that aliases can shadow external plugins.
    if !cargo_builtin(subcommand) {
        let active = AliasExpansion { command, parent: aliases };
        if let Some(expanded) = expand_alias(&active, args, subcommand_index, subcommand, env, configured)? {
            return check(&expanded, Launch { cwd, aliases: Some(&active), ..launch.inner() }, config);
        }
    }
    // The argv policy saw the user's alias, not this resolved Cargo leaf.
    // Recover prohibitions only: expansion is not execution or receipt proof.
    if aliases.is_some() {
        let (policy, _) = codex_shell_command::validation::analyze_validation_policy_argv_with_runners(
            program, args, &[],
        );
        if let Some(reason) = policy.full_dot_five_refusal() {
            return Err(rejected(reason));
        }
    }
    if !raw_build(command) {
        return Ok(());
    }
    let (target, build) = artifact_directories(
        configured,
        *walk,
        &options,
        install_root.as_deref(),
        home.as_deref(),
        env,
        &mut config.budget,
    )?;
    for (kind, path) in std::iter::once(("target", &target))
        .chain((build != target).then_some(("build", &build)))
    {
        if let Some(managed) = managed_target(path)? {
            return Err(rejected(&format!(
                "Effective {kind} directory: {}. It belongs to managed Cargo directory {}. {RESERVE_THROUGH_ENTRYPOINT}{}",
                path.display(),
                managed.display(),
                lane_entrypoint(cwd),
            )));
        }
    }
    Ok(())
}
