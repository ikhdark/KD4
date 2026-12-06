//! Containment for recognizable raw Cargo launches, not an OS sandbox or a
//! claim about Cargo freshness. Managed Python/Just children are not tool calls.
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::argv_commands;
use super::infer_direct_shell_type;
use super::program_name;
use codex_shell_command::shell_detect::ShellType;

fn rejected(detail: &str) -> String {
    format!(
        "Raw Cargo launch rejected; no build started. {detail} Cargo admission resolves the command's effective target/build directories; ordinary Rust workspaces do not require a repository-specific runner."
    )
}

/// Build rejection whose remediation matches the tree the command ran in.
/// Inside a tree that publishes a lane marker, the neutral "no repository-specific
/// runner" advice contradicts that tree's own managed entrypoint, so name the
/// marker instead and let the caller consult its documented runner.
fn rejected_build(detail: &str, cwd: &Path, allow_native_filesystem_reads: bool) -> String {
    if !allow_native_filesystem_reads {
        return rejected("Cannot inspect managed target ownership under restricted filesystem read permissions.");
    }
    match managed_target(cwd) {
        Ok(Some(root)) => format!(
            "Raw Cargo launch rejected; no build started. {detail} Cargo admission resolves the command's effective target/build directories; this tree is reserved by a lane marker under {}, so use the managed test/build entrypoint documented for it rather than a raw Cargo command.{}",
            root.display(),
            lane_entrypoint(cwd),
        ),
        _ => rejected(detail),
    }
}

/// The lane owner's runner recipe when the checkout publishes one, so a
/// rejected launch can be reissued directly instead of searching build
/// scripts for it. Observation only: admission is unchanged, and a checkout
/// without the recipe keeps the neutral remediation.
fn lane_entrypoint(cwd: &Path) -> String {
    const RECIPE: &str = "cargo-lane";
    const MAX_JUSTFILE_BYTES: u64 = 512 * 1024;
    for root in cwd.ancestors() {
        let justfile = root.join("justfile");
        let Ok(file) = std::fs::File::open(&justfile) else {
            continue;
        };
        let mut text = String::new();
        if file.take(MAX_JUSTFILE_BYTES).read_to_string(&mut text).is_err() {
            return String::new();
        }
        let published = text.lines().any(|line| {
            line.strip_prefix(RECIPE)
                .is_some_and(|rest| rest.starts_with([' ', ':']))
        });
        return if published {
            format!(
                " This checkout publishes it as a just recipe: from {}, run `just {RECIPE} auto cargo <the same Cargo arguments>`.",
                root.display()
            )
        } else {
            String::new()
        };
    }
    String::new()
}

pub async fn check_managed_cargo_lane(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    allow_native_filesystem_reads: bool,
) -> Result<(), String> {
    check_managed_cargo_admission(command, cwd, env, allow_native_filesystem_reads)
        .await
        .map_err(|error| match error {
            CargoAdmissionError::Refused(message) | CargoAdmissionError::Worker(message) => message,
        })
}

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
    if infer_direct_shell_type(command).is_none()
        && command.first().is_none_or(|program| {
            !matches!(
                program_name(program).to_ascii_lowercase().as_str(),
                "cargo" | "env" | "command" | "time" | "exec" | "call" | "rustup"
                    | "start-process" | "invoke-expression" | "iex" | "start"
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
    if let Some(shell) = infer_direct_shell_type(command) {
        if shell == ShellType::PowerShell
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
            if bytes.len() % 2 != 0 {
                return Err(rejected("PowerShell EncodedCommand is not UTF-16LE."));
            }
            let units = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect::<Vec<_>>();
            let script = String::from_utf16(&units)
                .map_err(|_| rejected("PowerShell EncodedCommand is not UTF-16LE."))?;
            let mut decoded = command[..index + 1].to_vec();
            decoded.extend(["-Command".into(), script]);
            return check(&decoded, cwd, env, depth + 1, allow_native_filesystem_reads, config, aliases);
        }
        let parsed = std::cell::OnceCell::new();
        let parsed = || parsed.get_or_init(|| argv_commands(command, Some(shell)));
        // A flattened command list cannot model assignments, cd, functions or
        // expansion. Only a standalone literal command proves its environment.
        let standalone = match shell {
            ShellType::PowerShell => codex_shell_command::powershell::extract_powershell_command(
                command,
            )
            .and_then(|(_, script)| {
                codex_shell_command::powershell::standalone_powershell_inspection_argv(script)
            }),
            // Only the exact `shell -c script` shape names the script. A later
            // positional parameter is $0/$1 data, not the command that runs.
            ShellType::Bash | ShellType::Sh | ShellType::Zsh => {
                codex_shell_command::bash::extract_bash_command(command).and_then(|(_, script)| {
                    codex_shell_command::validation::standalone_argv(script)
                })
            }
            ShellType::Cmd => parsed()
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
    if matches!(binary.as_str(), "env" | "command" | "time" | "exec" | "rustup") {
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
    if !program_name(program).eq_ignore_ascii_case("cargo") {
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
    let original_cwd = cwd;
    let mut cwd = cwd.to_path_buf();
    let mut target = None;
    let mut overrides = Vec::new();
    let mut manifest = None;
    let mut tokens = args.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = tokens.next() {
        let (key, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        if matches!(key, "--target-dir" | "--config" | "--manifest-path" | "-C") {
            let value = inline
                .or_else(|| tokens.next().map(String::as_str))
                .ok_or_else(|| rejected("A target-affecting Cargo option has no value."))?;
            match key {
                "--target-dir" => target = Some(value.to_string()),
                "--config" => overrides.push(value.to_string()),
                "--manifest-path" => manifest = Some(value.to_string()),
                "-C" => cwd = cwd.join(value),
                _ => unreachable!(),
            }
        } else if let Some(value) = arg.strip_prefix("-C").filter(|v| !v.is_empty()) {
            cwd = cwd.join(value);
        }
    }
    // Even an explicit final-artifact directory does not override build-dir.
    // Unknown plugins use the same directory admission, not a name allowlist.
    let home = cargo_home(&cwd, env);
    let (configured, walk) = match config.discovered.entry((cwd.clone(), home.clone())) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let mut configured = CargoDirectories::default();
            let mut walk = ConfigWalk::default();
            for dir in config_directories(&cwd, home.as_deref()) {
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
            // A repeated argv under the unchanged incoming cwd/env is a
            // cycle. A repeated name alone may refer to a different alias
            // after expansion inserts target-affecting options such as -C.
            let active = AliasExpansion { command, parent: aliases };
            if std::iter::successors(Some(&active), |entry| entry.parent)
                .any(|entry| entry.command == expanded.as_slice())
            {
                return Err(rejected("Cargo alias expansion cycle."));
            }
            return check(
                &expanded, original_cwd, env, depth + 1, allow_native_filesystem_reads,
                config, Some(&active),
            );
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
        let manifest = cargo_manifest(&cwd, manifest.as_deref());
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

fn env_value<'a>(env: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(key)
            } else {
                name.as_str() == key
            }
        })
        .map(|(_, value)| value.as_str())
}

#[derive(Default)]
struct CargoDirectories {
    target: Option<ConfigDirectory>,
    build: Option<ConfigDirectory>,
    aliases: HashMap<String, toml::Value>,
}

impl CargoDirectories {
    fn merge(&mut self, layer: Self) {
        if layer.target.is_some() {
            self.target = layer.target;
        }
        if layer.build.is_some() {
            self.build = layer.build;
        }
        for (name, value) in layer.aliases {
            match (self.aliases.get_mut(&name), value) {
                (Some(toml::Value::Array(previous)), toml::Value::Array(later)) => {
                    previous.extend(later)
                }
                (_, value) => {
                    self.aliases.insert(name, value);
                }
            }
        }
    }
}

#[derive(Clone)]
struct ConfigDirectory {
    value: String,
    base: PathBuf,
}

impl ConfigDirectory {
    fn new(value: &str, base: &Path) -> Self {
        Self {
            value: value.to_string(),
            base: base.to_path_buf(),
        }
    }

    fn build_path(self, workspace: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
        let mut value = self
            .value
            .replace("{workspace-root}", &workspace.to_string_lossy());
        if value.contains("{cargo-cache-home}") {
            let home =
                home.ok_or_else(|| rejected("Cannot resolve Cargo home in build.build-dir."))?;
            value = value.replace("{cargo-cache-home}", &home.to_string_lossy());
        }
        // Do not invent Cargo's workspace-path hash or miss a junction at the
        // real expanded path. A literal override can resolve this uncertainty.
        if value.contains(['{', '}']) {
            return Err(rejected(
                "Cannot resolve a build.build-dir template; use a literal directory.",
            ));
        }
        Ok(self.base.join(value))
    }
}

fn cargo_home(cwd: &Path, env: &HashMap<String, String>) -> Option<PathBuf> {
    env_value(env, "CARGO_HOME")
        .map(|path| cwd.join(path))
        .or_else(|| {
            env_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|home| Path::new(home).join(".cargo"))
        })
}

fn config_directories(cwd: &Path, home: Option<&Path>) -> impl Iterator<Item = PathBuf> {
    let ancestors = cwd.ancestors().collect::<Vec<_>>();
    home.map(Path::to_path_buf)
        .into_iter()
        .chain(ancestors.into_iter().rev().map(|path| path.join(".cargo")))
}

#[derive(Default)]
struct ConfigReadBudget {
    files: usize,
    bytes: usize,
    inputs: Option<ConfigInputs>,
    documents: HashMap<PathBuf, (Arc<toml::Value>, usize)>,
}

const CONFIG_MAX_FILES: usize = 64;
const CONFIG_MAX_BYTES: usize = 1024 * 1024;

// A document can be applied repeatedly (e.g. includes or Cargo home layering).
// Preserve the old per-resolution work bounds even on cache hits, independently
// of the admission-wide budget on physical reads.
#[derive(Clone, Copy, Default)]
struct ConfigWalk {
    files: usize,
    bytes: usize,
}

impl ConfigWalk {
    fn check_limit(self) -> Result<(), String> {
        if self.files >= CONFIG_MAX_FILES || self.bytes >= CONFIG_MAX_BYTES {
            return Err(rejected("Cargo configuration exceeds the bounded admission read."));
        }
        Ok(())
    }

    fn cached_application(&mut self, bytes: usize) -> Result<(), String> {
        self.check_limit()?;
        self.files += 1;
        self.bytes += bytes;
        if self.bytes > CONFIG_MAX_BYTES {
            return Err(rejected("Cargo configuration exceeds the bounded admission read."));
        }
        Ok(())
    }
}

#[derive(Default)]
struct ConfigInputs {
    paths: BTreeSet<PathBuf>,
    bytes: usize,
    exhausted: bool,
}

impl ConfigReadBudget {
    fn note_config(&mut self, path: &Path) -> Result<(), String> {
        let Some(inputs) = &mut self.inputs else {
            return Ok(());
        };
        if inputs.paths.contains(path) {
            return Ok(());
        }
        let bytes = inputs.bytes.saturating_add(path.as_os_str().len());
        if inputs.paths.len() >= 16_384 || bytes > 16 * 1024 * 1024 {
            inputs.exhausted = true;
            return Err(rejected("Cargo configuration input inventory exceeds its bound."));
        }
        inputs.bytes = bytes;
        inputs.paths.insert(path.to_path_buf());
        Ok(())
    }
}

fn read_discovered_config(
    directory: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<Option<CargoDirectories>, String> {
    let legacy = directory.join("config");
    let modern = directory.join("config.toml");
    // Retain both candidates, even if absent; only the winning file can
    // contribute includes. Cargo prefers the legacy name when both exist.
    budget.note_config(&legacy)?;
    budget.note_config(&modern)?;
    if config_exists(&legacy)? {
        return read_config(&legacy, budget, walk, &mut Vec::new()).map(Some);
    }
    if config_exists(&modern)? {
        return read_config(&modern, budget, walk, &mut Vec::new()).map(Some);
    }
    Ok(None)
}

fn read_config_override(
    value: &str,
    cwd: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<CargoDirectories, String> {
    if value.contains('=') {
        let value = toml::from_str::<toml::Value>(value)
            .map_err(|_| rejected("Cannot parse Cargo --config override."))?;
        config_values(&value, cwd, cwd, budget, walk, &mut Vec::new())
    } else {
        read_config(&cwd.join(value), budget, walk, &mut Vec::new())
    }
}

fn config_exists(path: &Path) -> Result<bool, String> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(rejected("Cannot inspect Cargo configuration.")),
    }
}

fn read_admission_toml(
    path: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
) -> Result<toml::Value, String> {
    walk.check_limit()?;
    let (files, bytes) = (budget.files, budget.bytes);
    let max_bytes = CONFIG_MAX_BYTES.min(bytes + (CONFIG_MAX_BYTES - walk.bytes));
    let result = read_toml_with_limits(path, budget, CONFIG_MAX_FILES, max_bytes);
    walk.files += budget.files - files;
    walk.bytes += budget.bytes - bytes;
    result
}

fn read_toml_with_limits(
    path: &Path, budget: &mut ConfigReadBudget, max_files: usize, max_bytes: usize,
) -> Result<toml::Value, String> {
    const MAX_FILE_BYTES: usize = 1024 * 1024;
    if budget.files >= max_files || budget.bytes >= max_bytes {
        return Err(rejected(
            "Cargo configuration exceeds the bounded admission read.",
        ));
    }
    budget.files += 1;
    let file =
        std::fs::File::open(path).map_err(|_| rejected("Cannot read Cargo configuration."))?;
    let mut text = String::new();
    let allowance = (max_bytes - budget.bytes).min(MAX_FILE_BYTES) + 1;
    let mut limited = file.take(allowance as u64);
    let read = limited.read_to_string(&mut text);
    budget.bytes += allowance - limited.limit() as usize;
    read.map_err(|_| rejected("Cannot read Cargo configuration."))?;
    if budget.bytes > max_bytes || text.len() > MAX_FILE_BYTES {
        return Err(rejected(
            "Cargo configuration exceeds the bounded admission read.",
        ));
    }
    // Value::from_str parses a single TOML value, not a Cargo document. Even
    // ordinary [env], [package], and [workspace] tables require from_str.
    toml::from_str(&text).map_err(|_| {
        rejected(&format!(
            "Cannot parse Cargo configuration {} to resolve its directories.",
            path.display()
        ))
    })
}

fn read_config(
    path: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
    active: &mut Vec<PathBuf>,
) -> Result<CargoDirectories, String> {
    budget.note_config(path)?;
    let identity = dunce::canonicalize(path)
        .map_err(|_| rejected("Cannot read an included Cargo configuration."))?;
    if active.len() >= 16 || active.contains(&identity) {
        return Err(rejected(
            "Cargo configuration include cycle or depth limit.",
        ));
    }
    active.push(identity.clone());
    let result = (|| {
        let config = if let Some((config, bytes)) = budget.documents.get(&identity) {
            walk.cached_application(*bytes)?;
            Arc::clone(config)
        } else {
            let previous = budget.bytes;
            let config = Arc::new(read_admission_toml(path, budget, walk)?);
            budget.documents.insert(identity, (Arc::clone(&config), budget.bytes - previous));
            config
        };
        let directory = path
            .parent()
            .ok_or_else(|| rejected("Cargo config has no parent directory."))?;
        // Includes resolve beside their including file, but directory values
        // use their own file's parent-of-parent. Confirmed by metadata probes.
        config_values(
            &config,
            directory.parent().unwrap_or(directory),
            directory,
            budget,
            walk,
            active,
        )
    })();
    active.pop();
    result
}

fn config_values(
    config: &toml::Value,
    base: &Path,
    include_dir: &Path,
    budget: &mut ConfigReadBudget,
    walk: &mut ConfigWalk,
    active: &mut Vec<PathBuf>,
) -> Result<CargoDirectories, String> {
    let mut result = CargoDirectories::default();
    if let Some(include) = config.get("include") {
        let includes = include
            .as_array()
            .ok_or_else(|| rejected("Cargo include must be an array."))?;
        for item in includes {
            let (path, optional) = if let Some(path) = item.as_str() {
                (path, false)
            } else {
                let path = item
                    .get("path")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| rejected("Cargo include is missing its path."))?;
                let optional = item
                    .get("optional")
                    .map(|value| {
                        value
                            .as_bool()
                            .ok_or_else(|| rejected("Cargo include.optional must be boolean."))
                    })
                    .transpose()?
                    .unwrap_or(false);
                (path, optional)
            };
            let path = include_dir.join(path);
            if optional {
                budget.note_config(&path)?;
                if !config_exists(&path)? {
                    continue;
                }
            }
            result.merge(read_config(&path, budget, walk, active)?);
        }
    }
    // Later includes override earlier includes; the including file wins last.
    if let Some(aliases) = config.get("alias").and_then(toml::Value::as_table) {
        result.merge(CargoDirectories {
            aliases: aliases
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            ..Default::default()
        });
    }
    for (key, destination) in [
        ("target-dir", &mut result.target),
        ("build-dir", &mut result.build),
    ] {
        if let Some(value) = config.get("build").and_then(|build| build.get(key)) {
            let value = value
                .as_str()
                .ok_or_else(|| rejected(&format!("Cargo build.{key} is not a string.")))?;
            *destination = Some(ConfigDirectory::new(value, base));
        }
    }
    Ok(result)
}

fn cargo_manifest(cwd: &Path, explicit: Option<&str>) -> Option<PathBuf> {
    explicit.map(|path| cwd.join(path)).or_else(|| {
        cwd.ancestors()
            .map(|directory| directory.join("Cargo.toml"))
            .find(|path| path.is_file())
    })
}

fn workspace_root<D: std::borrow::Borrow<toml::Value>>(
    cwd: &Path,
    manifest: Option<&Path>,
    read_manifest: &mut impl FnMut(&Path) -> Result<D, String>,
) -> Result<PathBuf, String> {
    let Some(manifest) = manifest else {
        return Ok(cwd.to_path_buf());
    };
    let package = read_manifest(manifest)?;
    let package = package.borrow();
    let directory = manifest
        .parent()
        .ok_or_else(|| rejected("Cargo manifest has no parent directory."))?;
    if let Some(path) = package.get("package").and_then(|p| p.get("workspace")) {
        return path
            .as_str()
            .map(|path| directory.join(path))
            .ok_or_else(|| rejected("Cargo package.workspace is not a path."));
    }
    if package.get("workspace").is_some() {
        return Ok(directory.to_path_buf());
    }
    for parent in directory.ancestors().skip(1) {
        let manifest = parent.join("Cargo.toml");
        if config_exists(&manifest)?
            && let Some(workspace) = read_manifest(&manifest)?.borrow().get("workspace")
        {
            let parent = resolved(parent)?;
            let directory = resolved(directory)?;
            let relative = directory
                .strip_prefix(&parent)
                .map_err(|_| rejected("Cannot prove Cargo workspace membership."))?;
            let matches = |key| -> Result<bool, String> {
                let Some(patterns) = workspace.get(key) else {
                    return Ok(false);
                };
                let patterns = patterns
                    .as_array()
                    .ok_or_else(|| rejected("Cargo workspace membership is not an array."))?;
                for pattern in patterns {
                    let pattern = pattern
                        .as_str()
                        .ok_or_else(|| rejected("Cargo workspace member is not a path."))?;
                    let pattern = glob::Pattern::new(pattern)
                        .map_err(|_| rejected("Cannot parse Cargo workspace member pattern."))?;
                    if pattern.matches_path_with(
                        relative,
                        glob::MatchOptions {
                            require_literal_separator: true,
                            ..glob::MatchOptions::new()
                        },
                    ) {
                        return Ok(true);
                    }
                }
                Ok(false)
            };
            if matches("exclude")? {
                return Ok(directory);
            }
            if matches("members")? {
                return Ok(parent);
            }
            // Cargo can infer members through path dependencies. Without the
            // dependency graph, an unmatched nested package is not proof that
            // the ancestor owns its default target directory.
            return Err(rejected("Cannot prove this package's Cargo workspace membership; use an explicit target directory."));
        }
    }
    Ok(directory.to_path_buf())
}

pub struct CargoCompilationSources {
    pub manifests: Vec<PathBuf>,
    pub roots: Vec<PathBuf>,
    /// Positive source evidence is usable, but the candidate set is incomplete.
    pub target_enumeration_errors: usize,
}

/// Targeted source ownership, using the same manifest/path resolver as Cargo
/// admission. Follow declared local dependencies, not every workspace file.
pub fn compilation_sources(
    selection: &str,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<CargoCompilationSources> {
    use std::collections::VecDeque;
    let commands = serde_json::from_str::<Vec<Vec<String>>>(selection).ok()?;
    let [command] = commands.as_slice() else { return None; };
    let (program, args) = command.split_first()?;
    if !program_name(program).eq_ignore_ascii_case("cargo") { return None; }
    let mut cwd = cwd.to_path_buf();
    let mut manifest = None;
    let mut packages = Vec::new();
    let mut config_overrides = Vec::new();
    let mut targets = CargoTargetSelection::default();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            break;
        }
        let (key, inline) = arg.split_once('=').map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
        if matches!(key, "--manifest-path" | "-p" | "--package" | "-C" | "--config"
            | "--bin" | "--example" | "--test" | "--bench" | "-F" | "--features"
            | "--target" | "--target-dir" | "--profile" | "-j" | "--jobs" | "--color"
            | "--message-format" | "--exclude" | "-Z" | "--lockfile-path" | "--artifact-dir"
            | "--out-dir" | "--crate-type" | "--print" | "--registry")
        {
            let value = inline.or_else(|| { index += 1; args.get(index).map(String::as_str) })?;
            match key {
                "--manifest-path" => manifest = Some(value),
                "-C" => cwd = cwd.join(value),
                "--config" => config_overrides.push(value),
                "-p" | "--package" => packages.push(value),
                "--bin" => targets.bins.add(value)?,
                "--example" => targets.examples.add(value)?,
                "--test" => targets.tests.add(value)?,
                "--bench" => targets.benches.add(value)?,
                _ => {}
            }
        } else if let Some(value) = arg.strip_prefix("-p").filter(|value| !value.is_empty()) {
            packages.push(value);
        } else if let Some(value) = arg.strip_prefix("-C").filter(|value| !value.is_empty()) {
            cwd = cwd.join(value);
        } else {
            match key {
                "--lib" => targets.library = true,
                "--bins" => targets.bins.all = true,
                "--examples" => targets.examples.all = true,
                "--tests" => targets.tests.all = true,
                "--benches" => targets.benches.all = true,
                "--all-targets" => targets.all = true,
                _ => {}
            }
        }
        index += 1;
    }
    let direct_manifest = cargo_manifest(&cwd, manifest)?;
    let mut workspace_reads = ConfigReadBudget::default();
    let workspace = workspace_root(&cwd, Some(&direct_manifest), &mut |path| {
        read_toml_with_limits(path, &mut workspace_reads, CONFIG_MAX_FILES, CONFIG_MAX_BYTES)
    }).ok()?;
    let workspace_manifest = workspace.join("Cargo.toml");
    let mut graph_reads = ConfigReadBudget::default();
    let mut read_manifest = |path: &Path| {
        read_toml_with_limits(path, &mut graph_reads, 1024, 16 * 1024 * 1024).ok()
    };
    let workspace_doc = read_manifest(&workspace_manifest)?;
    let workspace_dependencies = workspace_doc.get("workspace").and_then(|value| value.get("dependencies"));
    let mut pending = VecDeque::new();
    let direct_doc = (direct_manifest != workspace_manifest)
        .then(|| read_manifest(&direct_manifest))
        .flatten();
    let direct = if direct_manifest == workspace_manifest { Some(&workspace_doc) } else { direct_doc.as_ref() };
    let mut entries_left = 16_384usize;
    let mut path_bytes_left = 16 * 1024 * 1024usize;
    let mut charge = |path: &Path| {
        entries_left = entries_left.checked_sub(1)?;
        path_bytes_left = path_bytes_left.checked_sub(path.as_os_str().len())?;
        Some(())
    };
    for &package in &packages {
        let name = package.split('@').next()?;
        let selected_manifest = if direct.and_then(package_name) == Some(name) {
            direct_manifest.clone()
        } else if package_name(&workspace_doc) == Some(name) {
            workspace_manifest.clone()
        } else {
            let workspace_table = workspace_doc.get("workspace")?;
            let members = workspace_paths(workspace_table, "members")?;
            let exclusions = workspace_paths(workspace_table, "exclude")?;
            let excluded = |manifest: &Path| {
                exclusions.iter().any(|path| manifest.starts_with(workspace.join(path)))
                    // Cargo's literal members take precedence over exclusions.
                    && !members.iter().any(|path| manifest.starts_with(workspace.join(path)))
            };
            // Preserve the shortcut for named workspace path dependencies, but
            // do not mistake a renamed or excluded dependency for this package.
            let shortcut = (|| {
                let path = workspace_dependencies?.get(name)?.get("path")?.as_str()?;
                Some(workspace.join(path).join("Cargo.toml"))
            })();
            let mut found = None;
            if let Some(path) = shortcut
                && !excluded(&path)
            {
                charge(&path)?;
                if read_manifest(&path).as_ref().and_then(package_name) == Some(name) {
                    found = Some(path);
                }
            }
            if found.is_none() {
                for &member in &members {
                    found = find_workspace_member(&workspace, member, &mut charge, &mut |manifest| {
                        !excluded(manifest)
                            && read_manifest(manifest).as_ref().and_then(package_name) == Some(name)
                    })?;
                    if found.is_some() { break; }
                }
            }
            found?
        };
        charge(&selected_manifest)?;
        pending.push_back((selected_manifest, true));
    }
    if packages.is_empty() { pending.push_back((direct_manifest, true)); }
    let mut manifests = BTreeSet::from([workspace_manifest, workspace.join("Cargo.lock")]);
    let mut roots = BTreeSet::new();
    let mut target_enumeration_errors = 0;
    let mut seen = BTreeSet::new();
    while let Some((manifest, selected)) = pending.pop_front() {
        let manifest = resolved(&manifest).ok()?;
        if !seen.insert(manifest.clone()) { continue; }
        let doc = read_manifest(&manifest)?;
        let directory = manifest.parent()?;
        manifests.insert(manifest.clone());
        let library = doc.get("lib").and_then(|value| value.get("path")).and_then(toml::Value::as_str)
            .map(|path| directory.join(path)).unwrap_or_else(|| directory.join("src/lib.rs"));
        if doc.get("lib").is_some() || doc.get("package").and_then(|value| value.get("autolib")).and_then(toml::Value::as_bool) != Some(false) {
            charge(&library)?;
            roots.insert(library);
        }
        if doc.get("package").and_then(|value| value.get("build")).and_then(toml::Value::as_bool) != Some(false) {
            let build = doc.get("package").and_then(|value| value.get("build")).and_then(toml::Value::as_str)
                .map(|path| directory.join(path)).unwrap_or_else(|| directory.join("build.rs"));
            charge(&build)?;
            roots.insert(build);
        }
        if selected {
            collect_target_roots(&doc, &workspace_doc, directory, &targets, &mut charge,
                &mut roots, &mut target_enumeration_errors)?;
        }
        let mut tables = vec![&doc];
        if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) { tables.extend(targets.values()); }
        for table in tables {
            for kind in ["dependencies", "build-dependencies", "dev-dependencies"] {
                if kind == "dev-dependencies" && (!selected || !targets.uses_dev_dependencies()) { continue; }
                let Some(dependencies) = table.get(kind).and_then(toml::Value::as_table) else { continue; };
                for (name, dependency) in dependencies {
                    let inherited = dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                    let value = if inherited { workspace_dependencies.and_then(|deps| deps.get(name))? } else { dependency };
                    if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
                        let path = (if inherited { &workspace } else { directory }).join(path).join("Cargo.toml");
                        charge(&path)?;
                        pending.push_back((path, false));
                    }
                }
            }
        }
    }
    let mut config_reads = ConfigReadBudget {
        inputs: Some(ConfigInputs::default()),
        ..Default::default()
    };
    // Traverse the same configuration layer/file selection as admission, but
    // retain positive path observations if a config needs repair.
    let home = cargo_home(&cwd, environment);
    let mut walk = ConfigWalk::default();
    for directory in config_directories(&cwd, home.as_deref()) {
        let _ = read_discovered_config(&directory, &mut config_reads, &mut walk);
    }
    for value in config_overrides {
        let _ = read_config_override(value, &cwd, &mut config_reads, &mut walk);
    }
    let config_inputs = config_reads.inputs?;
    if config_inputs.exhausted { return None; }
    for config in config_inputs.paths {
        charge(&config)?;
        manifests.insert(config);
    }
    for directory in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let toolchain = directory.join(name);
            charge(&toolchain)?;
            manifests.insert(toolchain);
        }
    }
    Some(CargoCompilationSources {
        manifests: manifests.into_iter().collect(),
        roots: roots.into_iter().collect(),
        target_enumeration_errors,
    })
}

fn package_name(doc: &toml::Value) -> Option<&str> {
    doc.get("package")?.get("name")?.as_str()
}

fn workspace_paths<'a>(workspace: &'a toml::Value, key: &str) -> Option<Vec<&'a str>> {
    match workspace.get(key) {
        Some(paths) => paths.as_array()?.iter().map(toml::Value::as_str).collect(),
        None => Some(Vec::new()),
    }
}

enum MemberComponent<'a> {
    Literal(&'a std::ffi::OsStr),
    Pattern(glob::Pattern),
    Recursive,
}

fn find_workspace_member(
    workspace: &Path,
    member: &str,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if !member.contains(['*', '?', '[']) {
        let manifest = workspace.join(member).join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    }
    // Validate the complete expression, including placement of recursive **.
    glob::Pattern::new(member).ok()?;
    let components = Path::new(member).components().map(|component| {
        let value = component.as_os_str();
        let text = value.to_str()?;
        Some(match text {
            "**" => MemberComponent::Recursive,
            text if text.contains(['*', '?', '[']) => MemberComponent::Pattern(glob::Pattern::new(text).ok()?),
            _ => MemberComponent::Literal(value),
        })
    }).collect::<Option<Vec<_>>>()?;
    // glob::glob buffers/sorts directory entries before yielding a match.
    // Charge entries as they are read (even if they do not match), and stop
    // as soon as the package is found rather than materializing the glob.
    walk_member_glob(workspace, &components, 0, charge, matches)
}

fn walk_member_glob(
    directory: &Path,
    components: &[MemberComponent<'_>],
    depth: usize,
    charge: &mut impl FnMut(&Path) -> Option<()>,
    matches: &mut impl FnMut(&Path) -> bool,
) -> Option<Option<PathBuf>> {
    if depth >= 128 { return None; }
    let Some((component, rest)) = components.split_first() else {
        let manifest = directory.join("Cargo.toml");
        charge(&manifest)?;
        return Some(matches(&manifest).then_some(manifest));
    };
    if let MemberComponent::Literal(part) = component {
        let directory = directory.join(part);
        charge(&directory)?;
        return walk_member_glob(&directory, rest, depth + 1, charge, matches);
    }
    if matches!(component, MemberComponent::Recursive)
        && let Some(found) = walk_member_glob(directory, rest, depth + 1, charge, matches)?
    {
        return Some(Some(found));
    }
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Some(None),
        Err(_) => return None,
    };
    for entry in entries {
        let entry = entry.ok()?;
        let path = entry.path();
        charge(&path)?;
        if let MemberComponent::Pattern(pattern) = component
            && !pattern.matches_path(Path::new(&entry.file_name()))
        {
            continue;
        }
        if !path.is_dir() { continue; }
        let next = if matches!(component, MemberComponent::Recursive) { components } else { rest };
        if let Some(found) = walk_member_glob(&path, next, depth + 1, charge, matches)? {
            return Some(Some(found));
        }
    }
    Some(None)
}

#[derive(Default)]
struct CargoTargetSelection<'a> {
    all: bool,
    library: bool,
    bins: CargoTargetRequest<'a>,
    examples: CargoTargetRequest<'a>,
    tests: CargoTargetRequest<'a>,
    benches: CargoTargetRequest<'a>,
}

impl CargoTargetSelection<'_> {
    fn uses_dev_dependencies(&self) -> bool {
        self.all || self.examples.requested() || self.tests.requested() || self.benches.requested()
    }

    fn all_binaries(&self) -> bool {
        // The plural test/bench selectors also select bin harnesses, and
        // integration tests/benches can use Cargo-built binaries via
        // CARGO_BIN_EXE_<name>.
        self.all || self.bins.all || self.tests.requested() || self.benches.requested()
            || !(self.library || self.bins.requested() || self.examples.requested())
    }
}

#[derive(Default)]
struct CargoTargetRequest<'a> {
    all: bool,
    names: BTreeSet<&'a str>,
    patterns: Vec<glob::Pattern>,
}

impl<'a> CargoTargetRequest<'a> {
    fn add(&mut self, value: &'a str) -> Option<()> {
        if value.contains(['*', '?', '[']) {
            self.patterns.push(glob::Pattern::new(value).ok()?);
        } else {
            self.names.insert(value);
        }
        Some(())
    }

    fn requested(&self) -> bool {
        self.all || !self.names.is_empty() || !self.patterns.is_empty()
    }

    fn matches(&self, name: &str) -> bool {
        self.names.contains(name) || self.patterns.iter().any(|pattern| pattern.matches(name))
    }
}

fn collect_target_roots(
    doc: &toml::Value,
    workspace_doc: &toml::Value,
    directory: &Path,
    selection: &CargoTargetSelection<'_>,
    charge: &mut dyn FnMut(&Path) -> Option<()>,
    roots: &mut BTreeSet<PathBuf>,
    errors: &mut usize,
) -> Option<()> {
    let Some(package) = doc.get("package") else { return Some(()); };
    let name = package_name(doc)?;
    let edition = package.get("edition");
    let inherited_edition = workspace_doc.get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("edition"))
        .and_then(toml::Value::as_str);
    let legacy = edition.and_then(toml::Value::as_str)
        .or_else(|| edition.filter(|value| value.get("workspace").and_then(toml::Value::as_bool) == Some(true)).and(inherited_edition))
        .unwrap_or("2015") == "2015";
    let mut add_root = |path: PathBuf, charge: &mut dyn FnMut(&Path) -> Option<()>| {
        if !roots.contains(&path) {
            charge(&path)?;
            roots.insert(path);
        }
        Some(())
    };
    for (kind, folder, auto_key, request, all) in [
        ("bin", "src/bin", "autobins", &selection.bins, selection.all_binaries()),
        ("example", "examples", "autoexamples", &selection.examples, selection.all || selection.examples.all),
        ("test", "tests", "autotests", &selection.tests, selection.all || selection.tests.all),
        ("bench", "benches", "autobenches", &selection.benches, selection.all || selection.benches.all),
    ] {
        if !all && !request.requested() { continue; }
        let declared = doc.get(kind).and_then(toml::Value::as_array);
        let autodiscover = package.get(auto_key).and_then(toml::Value::as_bool)
            .unwrap_or(!(legacy && declared.is_some()));
        let folder = Path::new(folder);
        let bin = kind == "bin";
        let selected = |name: &str| all || request.matches(name);
        let candidates = |target: &str| {
            let mut paths = vec![folder.join(format!("{target}.rs")), folder.join(target).join("main.rs")];
            if bin && target == name { paths.push(PathBuf::from("src/main.rs")); }
            paths
        };
        let valid_inferred_name = |target: &str| {
            let mut components = Path::new(target).components();
            !target.starts_with('.')
                && matches!(components.next(), Some(Component::Normal(name)) if name == std::ffi::OsStr::new(target))
                && components.next().is_none()
        };
        let mut declared_names = BTreeSet::new();
        let mut declared_paths = BTreeSet::new();
        for target in declared.into_iter().flatten() {
            let target_name = target.get("name").and_then(toml::Value::as_str);
            if let Some(target_name) = target_name { declared_names.insert(target_name); }
            if let Some(path) = target.get("path").and_then(toml::Value::as_str) {
                let path = Path::new(path);
                declared_paths.insert(path);
                if target_name.map_or(all, selected) {
                    add_root(directory.join(path), charge)?;
                }
            } else if let Some(target) = target_name.filter(|target| selected(target) && valid_inferred_name(target)) {
                let paths = candidates(target);
                if legacy && paths.iter().filter(|path| directory.join(path).is_file()).count() != 1 {
                    for path in match kind {
                        "bin" => vec![PathBuf::from("src").join(format!("{target}.rs")), PathBuf::from("src/main.rs"), folder.join("main.rs")],
                        "bench" if target == "bench" => vec![PathBuf::from("src/bench.rs")],
                        _ => Vec::new(),
                    } {
                        if directory.join(&path).is_file() { add_root(directory.join(path), charge)?; }
                    }
                }
                for path in paths { add_root(directory.join(path), charge)?; }
            }
        }
        if !autodiscover { continue; }
        let mut add_inferred = |target: &str, path: PathBuf, charge: &mut dyn FnMut(&Path) -> Option<()>| {
            if !declared_names.contains(target) && !declared_paths.contains(path.as_path()) {
                add_root(directory.join(path), charge)?;
            }
            Some(())
        };
        if bin && selected(name) {
            add_inferred(name, PathBuf::from("src/main.rs"), charge)?;
        }
        // Exact ordinary names have at most two conventional locations. No
        // directory scan is needed; keep missing paths for target repairs.
        if !all && request.patterns.is_empty() {
            for &target in &request.names {
                if !valid_inferred_name(target) || declared_names.contains(target) { continue; }
                for path in candidates(target) { add_inferred(target, path, charge)?; }
            }
            continue;
        }
        let absolute_folder = directory.join(folder);
        match std::fs::read_dir(&absolute_folder) {
            Ok(entries) => for entry in entries {
                let path = match entry {
                    Ok(entry) => entry.path(),
                    Err(_) => {
                        charge(&absolute_folder)?;
                        *errors += 1;
                        continue;
                    }
                };
                charge(&path)?;
                let Some(leaf) = path.file_name().and_then(|leaf| leaf.to_str()) else { continue; };
                if leaf.starts_with('.') { continue; }
                if path.is_dir() {
                    let relative = folder.join(leaf).join("main.rs");
                    if selected(leaf) && directory.join(&relative).is_file() {
                        add_inferred(leaf, relative, charge)?;
                    }
                } else if let Some(stem) = leaf.strip_suffix(".rs").filter(|stem| selected(stem)) {
                    add_inferred(stem, folder.join(leaf), charge)?;
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                charge(&absolute_folder)?;
                *errors += 1;
            }
        }
    }
    Some(())
}

fn resolved(path: &Path) -> Result<PathBuf, String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| rejected("Cannot resolve the current directory."))?
            .join(path)
    };
    // Canonicalize the ORIGINAL existing prefix, before removing any '..'.
    // alias/../absent follows alias first, just as the filesystem does.
    for ancestor in absolute.ancestors() {
        if let Ok(mut base) = dunce::canonicalize(ancestor) {
            let suffix = absolute
                .strip_prefix(ancestor)
                .map_err(|_| rejected("Cannot resolve the Cargo directory suffix."))?;
            for component in suffix.components() {
                match component {
                    // Resolving through an absent component would require
                    // creating it first. Do not guess away a later symlink.
                    Component::ParentDir => {
                        return Err(rejected(
                            "Cannot prove ownership through an absent parent traversal.",
                        ));
                    }
                    Component::CurDir => {}
                    other => base.push(other.as_os_str()),
                }
            }
            return Ok(base);
        }
        // Permission failures/dangling links are not evidence of absence.
        if let Err(error) = std::fs::symlink_metadata(ancestor)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(rejected("Cannot establish Cargo directory ownership."));
        }
        if std::fs::symlink_metadata(ancestor).is_ok() {
            return Err(rejected("Cannot canonicalize an existing Cargo directory."));
        }
    }
    Err(rejected("Cannot establish Cargo directory ownership."))
}

fn managed_target(path: &Path) -> Result<Option<PathBuf>, String> {
    let path = resolved(path)?;
    for root in path.ancestors() {
        // The existing lane owner publishes this marker for default and custom
        // roots. Honor it anywhere, independent of checkout, crate or lane name.
        // Presence reserves the tree even if its contents are malformed; only
        // the owning runner may validate or repair its marker.
        if config_exists(&root.join(".codex-cargo-lanes-root"))? {
            return Ok(Some(root.to_path_buf()));
        }
        // Preserve the pre-marker core lane reservation in older checkouts.
        if root.join("codex-rs/.config/kd4-rust-tests.toml").is_file() {
            let lane = resolved(&root.join("codex-rs/target/lanes/core-tests"))?;
            let protected = if cfg!(windows) {
                Path::new(&path.to_string_lossy().to_ascii_lowercase())
                    .starts_with(lane.to_string_lossy().to_ascii_lowercase())
            } else {
                path.starts_with(&lane)
            };
            if protected {
                return Ok(Some(lane));
            }
        }
    }
    Ok(None)
}

fn raw_build(argv: &[String]) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    if !program_name(program).eq_ignore_ascii_case("cargo") {
        return false;
    }
    let mut tokens = args.iter().take_while(|arg| arg.as_str() != "--");
    let mut subcommand = None;
    while let Some(arg) = tokens.next() {
        if matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V") {
            return false;
        }
        if matches!(
            arg.as_str(),
            "--config" | "--color" | "-C" | "-Z" | "--manifest-path" | "--target-dir"
        ) {
            tokens.next();
        } else if !arg.starts_with(['-', '+']) && subcommand.is_none() {
            subcommand = Some(arg.as_str());
        }
    }
    // nextest list compiles too; `cargo test --no-run/-- --list` also compiles.
    if subcommand == Some("nextest")
        && args
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .any(|arg| arg == "--binaries-metadata" || arg.starts_with("--binaries-metadata="))
    {
        return false;
    }
    // Unknown aliases/plugins may build; do not infer read-only from their name.
    subcommand.is_some_and(|name| {
        // The existing fmt exception applies only after alias resolution for
        // direct commands; opaque envelopes remain conservative.
        cargo_builtin_touches_artifacts(name).unwrap_or(name != "fmt")
    })
}

fn cargo_subcommand(args: &[String]) -> Option<(usize, &str)> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" {
            return None;
        }
        if matches!(
            arg.as_str(),
            "--config" | "--color" | "-C" | "-Z" | "--manifest-path" | "--target-dir"
        ) {
            index += 2;
        } else if arg.starts_with(['-', '+']) {
            index += 1;
        } else {
            return Some((index, arg));
        }
    }
    None
}

fn cargo_builtin(name: &str) -> bool {
    cargo_builtin_touches_artifacts(name).is_some()
}

fn cargo_builtin_touches_artifacts(name: &str) -> Option<bool> {
    // Built-ins cannot be redefined. Package/publish can compile to verify a
    // package (and package writes artifacts); clean mutates the build tree.
    // Non-building commands may still change manifests, caches or credentials.
    Some(match name {
        "bench" | "build" | "check" | "clean" | "doc" | "fix" | "install" | "package"
        | "publish" | "run" | "rustc" | "rustdoc" | "test" => true,
        "add" | "config" | "fetch" | "generate-lockfile" | "help" | "info" | "init"
        | "locate-project" | "login" | "logout" | "metadata" | "new" | "owner" | "pkgid"
        | "read-manifest" | "remove" | "report" | "search" | "tree" | "uninstall" | "update"
        | "vendor" | "verify-project" | "version" | "yank" => false,
        // Shorthands and external commands may be redefined by Cargo aliases.
        _ => return None,
    })
}

fn potential_build(argv: &[String]) -> bool {
    // Opaque shell commands cannot assume a plugin/help invocation is read-only
    // until configured aliases have been expanded in a known environment.
    raw_build(argv)
        || argv
            .first()
            .is_some_and(|program| program_name(program).eq_ignore_ascii_case("cargo"))
            && cargo_subcommand(&argv[1..]).is_some_and(|(_, name)| !cargo_builtin(name))
}

/// Possible-build recognition for a shell envelope whose effective state is not
/// proved, in that shell's own dialect. CMD owns the complete tail after /c or
/// /k, not each launch argument separately; Cargo's program and subcommand can
/// span those arguments. POSIX source uses its AST owner, which sees through
/// prefix assignments and command substitutions; the established word scan
/// still applies, so source the AST cannot recover keeps its rejection.
fn shell_visibly_builds(command: &[String], shell: ShellType, depth: usize) -> bool {
    let args = command.get(1..).unwrap_or(&[]);
    match shell {
        ShellType::Cmd => super::extract_cmd_command(command).map_or_else(
            || args.iter().any(|script| visibly_builds_cmd(script, depth)),
            |script| visibly_builds_cmd(script.as_ref(), depth),
        ),
        ShellType::Bash | ShellType::Sh | ShellType::Zsh => {
            let builds = |script: &str| {
                codex_shell_command::bash::possible_command_argvs(script)
                    .iter()
                    .any(|argv| visibly_builds_argv(argv, depth))
                    || visibly_builds_at_depth(script, depth)
            };
            codex_shell_command::bash::extract_bash_command(command).map_or_else(
                || args.iter().any(|script| builds(script)),
                |(_, script)| builds(script),
            )
        }
        ShellType::PowerShell => args
            .iter()
            .any(|script| visibly_builds_at_depth(script, depth)),
    }
}

fn visibly_builds_cmd(script: &str, depth: usize) -> bool {
    super::possible_cmd_commands(script).is_none_or(|commands| {
        commands.iter().any(|argv| visibly_builds_argv(argv, depth))
    })
}

fn visibly_builds(script: &str) -> bool {
    visibly_builds_at_depth(script, 0)
}

fn visibly_builds_at_depth(script: &str, depth: usize) -> bool {
    if depth > 4 {
        return true;
    }
    super::possible_powershell_commands(script)
        .iter()
        .any(|argv| visibly_builds_argv(argv, depth))
}

fn visibly_builds_argv(argv: &[String], depth: usize) -> bool {
    if depth > 4 {
        return true;
    }
    if potential_build(argv) {
        return true;
    }
    // A nested shell hides its own assignments and cd from the outer
    // flattening, so a build inside it is as visible as one outside it.
    if let Some(shell) = infer_direct_shell_type(argv) {
        return shell_visibly_builds(argv, shell, depth + 1);
    }
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let binary = program_name(program).to_ascii_lowercase();
    if matches!(binary.as_str(), "env" | "command" | "time" | "exec" | "rustup") {
        use codex_shell_command::validation::ExecutionWrapper;
        use codex_shell_command::validation::decode_execution_wrapper;
        return match decode_execution_wrapper(&binary, args) {
            ExecutionWrapper::Child(index) => visibly_builds_argv(&args[index..], depth + 1),
            ExecutionWrapper::NonExecution | ExecutionWrapper::Opaque => false,
        };
    }
    if binary == "call" {
        return visibly_builds_argv(
            args.strip_prefix(&["--".to_string()]).unwrap_or(args),
            depth + 1,
        );
    }
    matches!(binary.as_str(), "iex" | "invoke-expression")
        && args
            .iter()
            .any(|source| visibly_builds_at_depth(source, depth + 1))
}

#[cfg(test)]
mod audit_command_tests {
    use super::*;
    use crate::command_search::audit_command_tests::TempDir;

    fn cargo_check_fixture(
        root: &Path,
        args: &[&str],
        env: &HashMap<String, String>,
        config: &mut AdmissionConfig,
    ) -> Result<(), String> {
        let command: Vec<_> = std::iter::once("cargo").chain(args.iter().copied())
            .map(str::to_owned).collect();
        check(&command, root, env, 0, true, config, None)
    }

    #[test]
    fn alias_reuses_discovery_without_skipping_ordered_config_applications() {
        let temp = TempDir::new();
        let dir = temp.0.join(".cargo");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), "not TOML").unwrap();
        std::fs::write(dir.join("layer.toml"), "[alias]\nordered = ['--flag']\n").unwrap();
        std::fs::write(dir.join("config"), concat!(
            "include = ['layer.toml', 'layer.toml', {path = 'absent.toml', optional = true}]\n",
            "[alias]\nfirst = 'second'\nsecond = 'check'\nordered = ['--last']\n",
            "[build]\ntarget-dir = 'managed'\n",
        )).unwrap();
        let managed = temp.0.join("managed");
        std::fs::create_dir(&managed).unwrap();
        std::fs::write(managed.join(".codex-cargo-lanes-root"), "").unwrap();
        let mut env = HashMap::from([("CARGO_HOME".into(), dir.to_string_lossy().into_owned())]);

        let mut config = AdmissionConfig::default();
        let error = cargo_check_fixture(&temp.0, &["first"], &env, &mut config).unwrap_err();
        assert!(error.contains("Effective target directory"), "{error}");
        assert_eq!(config.budget.files, 2);
        assert_eq!(config.discovered.len(), 1);
        let (configured, walk) = config.discovered.values().next().unwrap();
        assert_eq!(walk.files, 6);
        let order: Vec<_> = configured.aliases["ordered"].as_array().unwrap()
            .iter().map(|value| value.as_str().unwrap()).collect();
        assert_eq!(order, ["--flag", "--flag", "--last", "--flag", "--flag", "--last"]);

        let cargo_check = |args| cargo_check_fixture(&temp.0, args, &env, &mut AdmissionConfig::default());
        assert!(cargo_check(&["first", "--config", "build.target-dir='ordinary'"]).is_ok());

        // The public async entry point must enforce the same decisions as the
        // instrumented resolver and must not carry the first decision forward.
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let command = ["cargo".to_owned(), "first".to_owned()];
        let load = || runtime.block_on(check_managed_cargo_admission(&command, &temp.0, &env, true));
        assert!(matches!(load(), Err(CargoAdmissionError::Refused(ref reason))
            if reason.contains("Effective target directory")));
        let ordinary = temp.0.join("ordinary");
        std::fs::create_dir(&ordinary).unwrap();
        std::fs::write(dir.join("config"), "[alias]\nfirst = 'check'\n[build]\ntarget-dir = 'ordinary'\n").unwrap();
        assert!(load().is_ok());
        // Environment alias wins over a file alias. CLI config still cannot
        // alter alias resolution itself, even when the file target is managed.
        std::fs::write(dir.join("config"), "[alias]\nfirst = 'check'\n[build]\ntarget-dir = 'managed'\n").unwrap();
        env.insert("CARGO_ALIAS_FIRST".into(), "metadata".into());
        assert!(cargo_check_fixture(&temp.0, &["first", "--config", "alias.first='check'"], &env,
            &mut AdmissionConfig::default()).is_ok());
    }

    #[test]
    fn alias_cycle_refuses_without_rereading_and_different_directories_can_resolve_same_name() {
        let temp = TempDir::new();
        let dir = temp.0.join(".cargo");
        let child = temp.0.join("child/.cargo");
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(dir.join("config.toml"), concat!(
            "[alias]\nfirst = 'second'\nsecond = 'first'\nself_cycle = 'self_cycle'\n",
            "enter = ['-C', 'child', 'enter']\n",
        )).unwrap();
        std::fs::write(child.join("config.toml"), "[alias]\nenter = 'metadata'\n").unwrap();

        let env = HashMap::new();
        for alias in ["first", "self_cycle"] {
            let mut config = AdmissionConfig::default();
            let error = cargo_check_fixture(&temp.0, &[alias], &env, &mut config).unwrap_err();
            assert!(error.contains("Cargo alias expansion cycle"), "{error}");
            assert_eq!(config.budget.files, 1);
        }
        let mut config = AdmissionConfig::default();
        cargo_check_fixture(&temp.0, &["enter"], &env, &mut config).unwrap();
        assert_eq!(config.budget.files, 2);
        assert_eq!(config.discovered.len(), 2);
    }

    #[test]
    fn cargo_config_cache_cannot_bypass_include_or_admission_limits() {
        let temp = TempDir::new();
        let dir = temp.0.join(".cargo");
        std::fs::create_dir(&dir).unwrap();
        let main = dir.join("config.toml");
        let layer = dir.join("layer.toml");
        let env = HashMap::new();
        std::fs::write(&main, format!("include = {:?}\n", vec!["layer.toml"; 64])).unwrap();
        std::fs::write(&layer, "").unwrap();
        let mut config = AdmissionConfig::default();
        let error = cargo_check_fixture(&temp.0, &["check"], &env, &mut config).unwrap_err();
        assert!(error.contains("bounded admission read"), "{error}");
        assert_eq!(config.budget.files, 2);

        // Cached documents still consume the logical byte limit on each
        // include application; the second copy must not permit the command.
        std::fs::write(&main, "include = ['layer.toml', 'layer.toml']\n").unwrap();
        std::fs::write(&layer, "# padded Cargo config\n".repeat(26_000)).unwrap();
        let mut config = AdmissionConfig::default();
        let error = cargo_check_fixture(&temp.0, &["check"], &env, &mut config).unwrap_err();
        assert!(error.contains("bounded admission read"), "{error}");
        assert_eq!(config.budget.files, 2);

        std::fs::write(&main, "include = ['layer.toml']\n").unwrap();
        std::fs::write(&layer, "include = ['config.toml']\n").unwrap();
        let error = cargo_check_fixture(&temp.0, &["check"], &env, &mut AdmissionConfig::default())
            .unwrap_err();
        assert!(error.contains("include cycle or depth limit"), "{error}");

        let left = temp.0.join("left");
        let right = temp.0.join("right");
        std::fs::remove_file(&main).unwrap();
        for directory in [&left, &right] {
            let dir = directory.join(".cargo");
            std::fs::create_dir_all(&dir).unwrap();
            let includes: Vec<_> = (0..32).map(|index| format!("layer{index}.toml")).collect();
            let mut config = format!("include = {includes:?}\n");
            if directory == &left {
                config.push_str(&format!("[alias]\nenter = ['-C', '{}', 'check']\n", right.display()));
            }
            std::fs::write(dir.join("config.toml"), config).unwrap();
            for file in includes {
                std::fs::write(dir.join(file), "").unwrap();
            }
        }
        let mut config = AdmissionConfig::default();
        let error = cargo_check_fixture(&left, &["enter"], &env, &mut config).unwrap_err();
        assert!(error.contains("bounded admission read"), "{error}");
        assert_eq!(config.budget.files, 64);
    }
}
