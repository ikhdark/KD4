//! Keeps recognizable raw Cargo launches out of managed build directories. It is no OS
//! sandbox and no claim about Cargo freshness. Managed Python/Just children are not tool calls.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::program_name;
use codex_shell_command::launch::is_execution_wrapper;

mod alias_expansion;
mod build_jobs;
mod cargo_command;
mod cargo_inputs;
mod configuration;
mod local_packages;
mod package_graph;
mod package_scope;
mod reach;
mod refusal;
mod shell_launch;
mod target_options;
mod visible_build;
mod wrapped_launch;

use alias_expansion::AliasExpansion;
pub(crate) use alias_expansion::cargo_alias;
pub use build_jobs::CARGO_BUILD_JOBS;
pub use build_jobs::CargoBuild;
pub use build_jobs::cargo_build;
use alias_expansion::expand_alias;
use configuration::CargoDirectories;
use configuration::ConfigReadBudget;
use configuration::ConfigWalk;
use configuration::artifact_directories;
use configuration::cargo_home;
use configuration::discovered_config;
use configuration::managed_target;
pub use package_scope::cargo_package_scope;
pub(crate) use cargo_inputs::cargo_inputs;
pub use cargo_command::is_cargo_build;
pub use cargo_command::is_cargo_program;
pub(crate) use cargo_command::requests_source_changes;
use cargo_command::cargo_builtin;
use cargo_command::cargo_subcommand;
use cargo_command::raw_build;
use refusal::Occupied;
use shell_launch::check_shell_launch;
use target_options::read_target_options;
use visible_build::visibly_builds;
use wrapped_launch::check_wrapped_launch;

const STARTED_INDIRECTLY: &str =
    "A command that starts other commands hides the directory Cargo would build into.";
const TOO_MANY_WRAPPERS: &str = "Cargo is started through too many other commands.";

#[derive(Debug)]
pub enum CargoAdmissionError {
    Refused(String),
    Worker(String),
}

/// The host reads Cargo's configuration for this, which needs a command that may read everything.
pub async fn check_managed_cargo_admission(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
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
        let launch = Launch { cwd: &cwd, env: &env, depth: 0, aliases: None };
        check(&command, launch, &mut AdmissionConfig::default())
    })
        .await
        .map_err(|error| CargoAdmissionError::Worker(format!(
            "Cargo was not started because the check of its build directory failed: {error}"
        )))?
        .map_err(|occupied| CargoAdmissionError::Refused(occupied.refusal))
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
    aliases: Option<&'a AliasExpansion<'a>>,
}

impl Launch<'_> {
    /// The command inside this one: a shell stage, a wrapped child or an
    /// expanded alias.
    fn inner(self) -> Self {
        Self { depth: self.depth + 1, ..self }
    }
}

/// What keeps a launch from passing as it stands.
enum Obstacle {
    Occupied(Occupied),
    /// What hides the directory it would build into.
    Unresolved(String),
}

impl From<Occupied> for Obstacle {
    fn from(occupied: Occupied) -> Self {
        Self::Occupied(occupied)
    }
}

impl From<String> for Obstacle {
    fn from(detail: String) -> Self {
        Self::Unresolved(detail)
    }
}

/// Cargo runs freely in ordinary projects. A launch that hides its build directory is
/// refused only where a managed one is in its reach.
fn check(command: &[String], launch: Launch<'_>, config: &mut AdmissionConfig) -> Result<(), Occupied> {
    match resolve(command, launch, config) {
        Ok(()) => Ok(()),
        Err(Obstacle::Occupied(occupied)) => Err(occupied),
        Err(Obstacle::Unresolved(detail)) => reach::named(command, launch)
            .or_else(|| reach::by_default(launch.cwd, launch.env))
            .map_or(Ok(()), |managed| Err(Occupied::possible(&detail, managed, launch.cwd))),
    }
}

fn resolve(command: &[String], launch: Launch<'_>, config: &mut AdmissionConfig) -> Result<(), Obstacle> {
    let Launch { cwd, env, depth, aliases } = launch;
    if depth > 8 {
        return Err(TOO_MANY_WRAPPERS.to_owned().into());
    }
    let Some((program, args)) = command.split_first() else {
        return Ok(());
    };
    if matches!(
        program_name(program).to_ascii_lowercase().as_str(),
        "start-process" | "invoke-expression" | "iex" | "start"
    ) && visibly_builds(&args.join(" "))
    {
        return Err(STARTED_INDIRECTLY.to_owned().into());
    }
    if let Some(shell) = direct_shell_syntax(command) {
        return check_shell_launch(command, args, shell, launch, config);
    }
    let binary = program_name(program).to_ascii_lowercase();
    if is_execution_wrapper(&binary) {
        return check_wrapped_launch(&binary, args, launch, config);
    }
    if program_name(program).eq_ignore_ascii_case("call") {
        return Ok(check(
            args.strip_prefix(&["--".to_string()]).unwrap_or(args),
            launch.inner(),
            config,
        )?);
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
            .ok_or_else(|| "Cannot determine Cargo home for install configuration.".to_owned())?
    } else {
        cwd
    };
    let (configured, walk) = match config.discovered.entry((config_root.clone(), home.clone())) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(discovered_config(config_root, home.as_deref(), &mut config.budget)?)
        }
    };
    // Cargo expands file/environment aliases before applying CLI --config.
    // Metadata probes also confirm that aliases can shadow external plugins.
    if !cargo_builtin(subcommand) {
        let active = AliasExpansion { command, parent: aliases };
        if let Some(expanded) = expand_alias(&active, args, subcommand_index, subcommand, env, configured)? {
            return Ok(check(&expanded, Launch { cwd, aliases: Some(&active), ..launch.inner() }, config)?);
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
            return Err(Occupied::certain(kind, path, managed, cwd, command.get(1..).unwrap_or_default()).into());
        }
    }
    Ok(())
}
