//! Containment for recognizable raw Cargo launches, not an OS sandbox or a
//! claim about Cargo freshness. Managed Python/Just children are not tool calls.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use crate::command_syntax::CommandSyntax;
use crate::command_syntax::argv_commands;
use crate::command_syntax::direct_shell_syntax;
use crate::command_syntax::program_name;
use codex_shell_command::validation::cargo_option;
use codex_shell_command::validation::cargo_option_args;
use codex_shell_command::validation::is_execution_wrapper;

mod cargo_command;
mod configuration;
mod rejection;
mod source_selection;
mod visible_build;

use configuration::CargoDirectories;
use configuration::ConfigDirectory;
use configuration::ConfigReadBudget;
use configuration::ConfigWalk;
use configuration::cargo_home;
use configuration::cargo_manifest;
use configuration::config_directories;
use configuration::env_value;
use configuration::managed_target;
use configuration::read_admission_toml;
use configuration::read_config_override;
use configuration::read_discovered_config;
use configuration::workspace_root;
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
use rejection::rejected_build;
use visible_build::shell_visibly_builds;
use visible_build::visibly_builds;
use visible_build::visibly_builds_argv;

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
        check(&command, &cwd, &env, 0, allow_native_filesystem_reads, &mut AdmissionConfig::default(), None)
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

struct AliasExpansion<'a> {
    command: &'a [String],
    parent: Option<&'a Self>,
}

fn check(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    depth: usize,
    allow_native_filesystem_reads: bool,
    config: &mut AdmissionConfig,
    aliases: Option<&AliasExpansion<'_>>,
) -> Result<(), String> {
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
            "Cannot resolve Cargo's target through a process-launching shell builtin; use standalone argv.",
        ));
    }
    if let Some(shell) = direct_shell_syntax(command) {
        if shell == CommandSyntax::PowerShell
            && let Some(index) = args
                .iter()
                .take_while(|arg| {
                    !matches!(arg.to_ascii_lowercase().as_str(), "-command" | "-c" | "-file" | "-f")
                })
                .position(|arg| {
                    matches!(arg.to_ascii_lowercase().as_str(), "-encodedcommand" | "-enc" | "-ec" | "-e")
                })
        {
            use base64::Engine as _;
            let [encoded] = &args[index + 1..] else {
                return Err(rejected("Cannot resolve PowerShell EncodedCommand arguments."));
            };
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| rejected("Cannot decode PowerShell EncodedCommand."))?;
            const INVALID_UTF16: &str = "PowerShell EncodedCommand is not UTF-16LE.";
            if bytes.len() % 2 != 0 {
                return Err(rejected(INVALID_UTF16));
            }
            let units = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect::<Vec<_>>();
            let script = String::from_utf16(&units).map_err(|_| rejected(INVALID_UTF16))?;
            let mut decoded = command[..index + 1].to_vec();
            decoded.extend(["-Command".into(), script]);
            return check(&decoded, cwd, env, depth + 1, allow_native_filesystem_reads, config, aliases);
        }
        let parsed = std::cell::OnceCell::new();
        let parsed = || parsed.get_or_init(|| argv_commands(command, Some(shell)));
        // A flattened command list cannot model assignments, cd, functions or
        // expansion. Only a standalone literal command proves its environment.
        let standalone = match shell {
            CommandSyntax::PowerShell => codex_shell_command::powershell::extract_powershell_command(
                command,
            )
            .and_then(|(_, script)| {
                codex_shell_command::powershell::standalone_powershell_inspection_argv(script)
            }),
            // Only the exact `shell -c script` shape names the script. A later
            // positional parameter is $0/$1 data, not the command that runs.
            CommandSyntax::Posix => {
                codex_shell_command::bash::extract_bash_command(command).and_then(|(_, script)| {
                    codex_shell_command::validation::standalone_argv(script)
                })
            }
            CommandSyntax::Cmd => parsed()
                .as_ref()
                .filter(|stages| stages.len() == 1)
                .and_then(|stages| stages.first().cloned())
                .filter(|stage| !stage.iter().any(|arg| arg.contains(['%', '!']))),
        };
        if let Some(argv) = standalone {
            return check(&argv, cwd, env, depth + 1, allow_native_filesystem_reads, config, aliases);
        }
        // Flattening cannot prove the effective cwd/environment of a build.
        // A failed precise lowering must not turn a visible build into admission.
        if shell_visibly_builds(command, shell, 0)
            || parsed().as_ref().is_some_and(|stages| {
                stages.iter().any(|stage| visibly_builds_argv(stage, 0))
            })
        {
            return Err(rejected_build(
                "Cannot resolve Cargo's effective shell state; use standalone literal argv.",
                cwd,
                allow_native_filesystem_reads,
            ));
        }
        // Read-only commands remain admissible.
        if let Some(stages) = parsed() {
            for stage in stages {
                check(stage, cwd, env, depth + 1, allow_native_filesystem_reads, config, aliases)?;
            }
        }
        return Ok(());
    }
    let binary = program_name(program).to_ascii_lowercase();
    if is_execution_wrapper(&binary) {
        use codex_shell_command::validation::ExecutionWrapper;
        let start = match codex_shell_command::validation::decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => index,
            ExecutionWrapper::NonExecution => return Ok(()),
            ExecutionWrapper::Opaque => {
                if args
                    .iter()
                    .any(|arg| arg.to_ascii_lowercase().contains("cargo"))
                {
                    return Err(rejected("Unsupported execution wrapper; use literal Cargo argv."));
                }
                return Ok(());
            }
        };
        let mut child = env.clone();
        let mut child_cwd = cwd.to_path_buf();
        let mut index = 0;
        if binary == "exec" && args[..start].iter().any(|arg| arg == "-c") {
            child.clear();
        }
        let mut options = true;
        while binary == "env" && index < start {
            let arg = &args[index];
            if options && matches!(arg.as_str(), "-i" | "--ignore-environment" | "-") {
                child.clear();
                index += 1;
                continue;
            }
            if options
                && (matches!(arg.as_str(), "-u" | "--unset")
                    || arg.starts_with("--unset=")
                    || (arg.starts_with("-u") && arg.len() > 2))
            {
                let key = if let Some(key) = arg
                    .strip_prefix("--unset=")
                    .or_else(|| arg.strip_prefix("-u").filter(|key| !key.is_empty()))
                {
                    key
                } else {
                    index += 1;
                    args.get(index)
                        .map(String::as_str)
                        .ok_or_else(|| rejected("env --unset has no name."))?
                };
                child.retain(|name, _| {
                    if cfg!(windows) {
                        !name.eq_ignore_ascii_case(key)
                    } else {
                        name != key
                    }
                });
                index += 1;
                continue;
            }
            if options
                && (matches!(arg.as_str(), "-C" | "--chdir")
                    || arg.starts_with("--chdir=")
                    || (arg.starts_with("-C") && arg.len() > 2))
            {
                let path = if let Some(path) = arg
                    .strip_prefix("--chdir=")
                    .or_else(|| arg.strip_prefix("-C").filter(|path| !path.is_empty()))
                {
                    path
                } else {
                    index += 1;
                    &args[index]
                };
                child_cwd = child_cwd.join(path);
                index += 1;
                continue;
            }
            if options && arg == "--" {
                options = false;
                index += 1;
                continue;
            }
            if let Some((key, value)) = arg.split_once('=') {
                options = false;
                if cfg!(windows) {
                    child.retain(|name, _| !name.eq_ignore_ascii_case(key));
                }
                child.insert(key.to_string(), value.to_string());
                index += 1;
            } else if arg.starts_with('-') {
                return Err(rejected("Unsupported env wrapper; use literal Cargo argv."));
            } else {
                break;
            }
        }
        return check(&args[start..], &child_cwd, &child, depth + 1, allow_native_filesystem_reads, config, aliases);
    }
    if program_name(program).eq_ignore_ascii_case("call") {
        return check(
            args.strip_prefix(&["--".to_string()]).unwrap_or(args),
            cwd,
            env,
            depth + 1,
            allow_native_filesystem_reads,
            config,
            aliases,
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
        return Err(rejected("Cargo target admission requires unrestricted host filesystem read permissions; no configuration was read and no command was started."));
    }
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
                "-C" if aliases.is_none() => cwd = cwd.join(value),
                "-C" => {}
                _ => unreachable!(),
            }
        }
    }
    // Even an explicit final-artifact directory does not override build-dir.
    // Unknown plugins use the same directory admission, not a name allowlist.
    let home = cargo_home(&cwd, env);
    // install reloads configuration at --path or Cargo home, but resolves
    // relative CLI and environment overrides against the invocation cwd.
    let install_root = install_path.map(|path| cwd.join(path));
    let config_root = if subcommand == "install" {
        install_root.as_ref().or(home.as_ref())
            .ok_or_else(|| rejected("Cannot determine Cargo home for install configuration."))?
    } else {
        &cwd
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
        let environment_key = format!(
            "CARGO_ALIAS_{}",
            subcommand.to_ascii_uppercase().replace('-', "_")
        );
        let alias = env_value(env, &environment_key)
            .map(|value| toml::Value::String(value.to_string()))
            .or_else(|| configured.aliases.get(subcommand).cloned());
        if let Some(alias) = alias {
            let words = match alias {
                // Cargo strings split on whitespace, not shell quoting. Arrays
                // are required to preserve a single argument containing spaces.
                toml::Value::String(value) => value
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                toml::Value::Array(values) => values
                    .into_iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .ok_or_else(|| rejected("Cargo alias arguments must be strings."))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(rejected("Cargo alias must be a string or string array.")),
            };
            if words.is_empty() {
                return Err(rejected("Cargo alias is empty."));
            }
            let mut expanded = command[..subcommand_index + 1].to_vec();
            expanded.extend(words);
            expanded.extend_from_slice(&args[subcommand_index + 1..]);
            // Detect cycles before descending through the wrapper depth limit.
            let active = AliasExpansion { command, parent: aliases };
            if std::iter::successors(Some(&active), |entry| entry.parent)
                .any(|entry| entry.command == expanded.as_slice())
            {
                return Err(rejected("Cargo alias expansion cycle."));
            }
            return check(
                &expanded, &cwd, env, depth + 1, allow_native_filesystem_reads,
                config, Some(&active),
            );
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
    let mut walk = *walk;
    let mut configured = CargoDirectories {
        target: configured.target.clone(),
        build: configured.build.clone(),
        ..Default::default()
    };
    for (key, destination) in [
        ("CARGO_BUILD_TARGET_DIR", &mut configured.target),
        ("CARGO_BUILD_BUILD_DIR", &mut configured.build),
    ] {
        if let Some(value) = env_value(env, key) {
            *destination = Some(ConfigDirectory::new(value, &cwd));
        }
    }
    for value in overrides {
        configured.merge(read_config_override(&value, &cwd, &mut config.budget, &mut walk)?);
    }
    // Independently verified with Cargo 1.98.1 metadata: the dedicated variable
    // beats --config build.target-dir, unlike CARGO_BUILD_TARGET_DIR.
    if let Some(value) = env_value(env, "CARGO_TARGET_DIR") {
        configured.target = Some(ConfigDirectory::new(value, &cwd));
    }
    if let Some(value) = target {
        configured.target = Some(ConfigDirectory::new(&value, &cwd));
    }
    let needs_workspace = configured.target.is_none()
        || configured
            .build
            .as_ref()
            .is_some_and(|value| value.value.contains("{workspace-root}"));
    let workspace = if needs_workspace {
        let manifest = install_root.as_ref().map(|root| root.join("Cargo.toml"))
            .or_else(|| cargo_manifest(&cwd, manifest.as_deref()));
        workspace_root(&cwd, manifest.as_deref(), &mut |path| {
            read_admission_toml(path, &mut config.budget, &mut walk)
        })?
    } else {
        cwd.clone()
    };
    let target = configured
        .target
        .map(|value| value.base.join(value.value))
        .unwrap_or_else(|| workspace.join("target"));
    let build = match configured.build {
        Some(value) => value.build_path(&workspace, home.as_deref())?,
        None => target.clone(),
    };
    for (kind, path) in std::iter::once(("target", &target))
        .chain((build != target).then_some(("build", &build)))
    {
        if let Some(managed) = managed_target(path)? {
            return Err(rejected(&format!(
                "Effective {kind} directory: {}. It belongs to managed Cargo directory {}. Use that workspace's documented managed build/test entrypoint to reserve it before launching Cargo.{}",
                path.display(),
                managed.display(),
                lane_entrypoint(&cwd),
            )));
        }
    }
    Ok(())
}
