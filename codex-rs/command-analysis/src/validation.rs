use crate::command_shape::CommandInvocation;

pub use codex_shell_command::validation::ValidationClassification;
pub use codex_shell_command::validation::ValidationOperation;
pub use codex_shell_command::validation::ValidationPolicyClassification;
use codex_shell_command::validation::classify_argv;
use codex_shell_command::validation::classify_powershell_script;
use codex_shell_command::validation::combine_validation_classifications;

mod compilation_inputs;
mod runners;

pub use compilation_inputs::compilation_cargo_cwd;
pub use compilation_inputs::compilation_source_selection;
pub use compilation_inputs::compilation_wrapper_context;
pub use compilation_inputs::explicit_compilation_inputs;
pub use runners::repository_runners;

/// Launch-time metadata, retained with the process through polling. Repository
/// trust is never deserialized from model arguments or inferred from stdout.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandValidation {
    pub execution_context: Option<ValidationExecutionContext>,
    pub declared: Option<codex_protocol::validation::ValidationCommandContext>,
    pub classification: ValidationClassification,
    // Completion bookkeeping only; never an execution/replay identity.
    compilation_check: Option<(Vec<String>, CompilationCheckScope)>,
}

/// A covering pass must preserve the literal launch owner and normalized Cargo
/// target/options selection. Locked success covers unlocked failure, not vice
/// versa: an unlocked pass does not prove the lockfile constraint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompilationCheckScope {
    pub identity: String,
    pub locked: bool,
}

impl CompilationCheckScope {
    pub fn covers(&self, earlier: &Self) -> bool {
        self.identity == earlier.identity && (self.locked || !earlier.locked)
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ValidationExecutionContext {
    pub environment_id: String,
    pub cwd: Option<std::path::PathBuf>,
    /// Exact owner-resolved argv (including any shell wrapper). Do not infer
    /// shell/argv equivalence from display text or overlapping path scopes.
    pub command: Vec<String>,
    pub environment_fingerprint: String,
}



impl CommandValidation {
    pub fn is_validation(&self) -> bool {
        matches!(
            self.classification,
            ValidationClassification::Validation { .. }
        )
    }

    pub fn is_test(&self) -> bool {
        matches!(&self.classification, ValidationClassification::Validation { leaves, .. }
            if leaves.iter().any(|leaf| leaf.operation == ValidationOperation::Test
                && leaf.mode == codex_shell_command::validation::ValidationExecutionMode::Execution))
    }

    pub fn signal(&self) -> serde_json::Value {
        let modes = match &self.classification {
            ValidationClassification::Validation { leaves, .. } => {
                leaves.iter().map(|leaf| leaf.mode).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        let mut verification = false;
        let mut benchmark = false;
        if let ValidationClassification::Validation { leaves, .. } = &self.classification {
            for leaf in leaves.iter().filter(|leaf| leaf.mode.can_prove_validation()) {
                if leaf.operation == ValidationOperation::Bench
                    && leaf.mode == codex_shell_command::validation::ValidationExecutionMode::Execution
                {
                    benchmark = true;
                } else {
                    verification = true;
                }
            }
        }
        serde_json::json!({
            "qualification_verification": verification,
            "qualification_benchmark": benchmark,
            "validation": self.is_validation(),
            "tests": self.is_test(),
            "execution_modes": modes,
            "execution_context": self.execution_context,
            "compilation_scope": self.compilation_check.as_ref().and_then(|(command, scope)| {
                self.execution_context.as_ref()
                    .filter(|context| &context.command == command)
                    .map(|_| scope)
            }),
        })
    }
}

fn classify_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> ValidationClassification {
    use codex_shell_command::validation as commands;
    match invocation {
        CommandInvocation::Argv { program, args } => {
            commands::classify_argv_with_runners(program, args, runners)
        }
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            commands::classify_powershell_script_with_runners(script, runners)
        }
    }
}


pub async fn resolve_command_validation(
    invocation: &CommandInvocation,
    cwd: Option<&std::path::Path>,
    declared: Option<codex_protocol::validation::ValidationCommandContext>,
) -> Result<Option<CommandValidation>, tokio::task::JoinError> {
    resolve_command_launch_analysis(invocation, cwd, declared)
        .await
        .map(|(validation, _)| validation)
}

/// Keep native syntax work on the analysis worker, including observation policy.
/// Argument decoding and Code Mode preflight must remain structural only.
pub async fn resolve_command_launch_analysis(
    invocation: &CommandInvocation,
    cwd: Option<&std::path::Path>,
    declared: Option<codex_protocol::validation::ValidationCommandContext>,
) -> Result<(Option<CommandValidation>, bool), tokio::task::JoinError> {
    let invocation = invocation.clone();
    let cwd = cwd.map(std::path::Path::to_path_buf);
    crate::run_blocking_command_analysis(move || {
        let runners = cwd.as_deref().map(repository_runners).unwrap_or_default();
        let argv = match &invocation {
            CommandInvocation::Argv { program, args } => Some(
                std::iter::once(program.clone())
                    .chain(args.iter().cloned())
                    .collect::<Vec<_>>(),
            ),
            CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
                codex_shell_command::validation::standalone_powershell_argv(script).or_else(|| {
                    // Canonical numeric --set values are not direct-execution
                    // proof. Admit them for receipts only through an exact,
                    // committed just runner's constrained variable grammar.
                    let argv =
                        codex_shell_command::powershell::standalone_powershell_inspection_argv(
                            script,
                        )?;
                    let (program, args) = argv.split_first()?;
                    (matches!(program.as_str(), "just" | "just.exe")
                        && runners.iter().any(|runner| {
                            !runner.just_numeric_variables.is_empty()
                                && runner.matches(program, args)
                        }))
                    .then_some(argv)
                })
            }
        };
        // Classification and receipt matching must describe the same literal
        // PowerShell argv; POSIX shlex removes unquoted Windows backslashes.
        let classification = if !invocation.is_argv()
            && let Some((program, args)) = argv.as_ref().and_then(|argv| argv.split_first())
        {
            codex_shell_command::validation::classify_argv_with_runners(program, args, &runners)
        } else {
            classify_with_runners(&invocation, &runners)
        };
        let long_running = matches!(classification, ValidationClassification::Validation { .. })
            || prefers_long_observation_wait(&invocation);
        // Reuse the authoritative policy/selection owner, but admit coverage
        // only for direct Cargo and authenticated managed entrypoints.
        // Shells, arbitrary wrappers and other flag changes keep exact keys.
        let compilation_check = if let CommandInvocation::Argv { program, args } = &invocation {
            let binary = program.rsplit(['/', '\\']).next().unwrap_or(program)
                .to_ascii_lowercase();
            let binary = binary.strip_suffix(".exe").unwrap_or(&binary);
            let managed_lane = codex_shell_command::validation::is_python_launcher(binary)
                && runners.iter().any(|runner| runner.matches(program, args)
                    && runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.passthrough_after.as_deref() == Some("--"));
            let supported = matches!(binary, "cargo" | "cargo-real") || managed_lane || binary == "just"
                && args.first().is_some_and(|arg| arg == "check-lane")
                && runners.iter().any(|runner| runner.matches(program, args)
                    && runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.operations.contains(&ValidationOperation::Check));
            if supported
                && let (ValidationPolicyClassification::TargetedCompilation, selection) =
                    analyze_policy_with_runners(&invocation, &runners)
            {
                let command = std::iter::once(program.clone()).chain(args.iter().cloned())
                    .collect::<Vec<_>>();
                compilation_completion_args(args, managed_lane).and_then(|(args, locked)| {
                    let launch = std::iter::once(program.clone()).chain(args).collect::<Vec<_>>();
                    serde_json::to_string(&(launch, compilation_source_selection(&selection))).ok()
                        .map(|identity| (command, CompilationCheckScope { identity, locked }))
                })
            } else { None }
        } else { None };
        let validation = (declared.is_some()
            || matches!(classification, ValidationClassification::Validation { .. }))
        .then_some(CommandValidation {
            execution_context: None,
            declared,
            classification,
            compilation_check,
        });
        (validation, long_running)
    })
    .await
}


// Receipt destinations do not change the compilation obligation. Only the
// authenticated run-lane prefix may omit them; Cargo operands stay literal.
fn compilation_completion_args(args: &[String], managed_lane: bool) -> Option<(Vec<String>, bool)> {
    let separator = if managed_lane { args.iter().position(|arg| arg == "--")? } else { 0 };
    let mut launch = Vec::new();
    let mut locked = false;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if managed_lane && index < separator {
            if arg == "--timing-json" {
                if index + 1 >= separator { return None; }
                index += 2;
                continue;
            }
            if arg.starts_with("--timing-json=") {
                index += 1;
                continue;
            }
        }
        if (!managed_lane || index > separator) && arg == "--locked" {
            locked = true;
        } else {
            launch.push(arg.clone());
        }
        index += 1;
    }
    Some((launch, locked))
}

/// A successful opaque classification is not an analysis worker failure.
pub async fn analyze_validation_policy(
    invocation: &CommandInvocation,
    cwd: Option<&std::path::Path>,
) -> Result<(ValidationPolicyClassification, String), tokio::task::JoinError> {
    let invocation = invocation.clone();
    let cwd = cwd.map(std::path::Path::to_path_buf);
    crate::run_blocking_command_analysis(move || {
        let load_runners = || cwd.as_deref().map(repository_runners).unwrap_or_default();
        analyze_policy_with_runner_lookup(&invocation, load_runners)
    })
    .await
}

/// Check a direct process owner's final argv before reserving or spawning it.
/// Process observation and permission checks remain the caller's responsibility.
pub async fn full_dot_five_argv_refusal(
    command: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<Option<&'static str>, tokio::task::JoinError> {
    let Some((program, args)) = command.split_first() else { return Ok(None); };
    let invocation = CommandInvocation::Argv { program: program.clone(), args: args.to_vec() };
    analyze_validation_policy(&invocation, cwd)
        .await
        .map(|(class, _)| class.full_dot_five_refusal())
}

pub fn classify_validation_policy(
    invocation: &CommandInvocation,
) -> ValidationPolicyClassification {
    classify_policy_with_runners(invocation, &[])
}

fn classify_policy_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> ValidationPolicyClassification {
    analyze_policy_with_runners(invocation, runners).0
}

fn analyze_policy_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> (ValidationPolicyClassification, String) {
    analyze_policy_with_runner_lookup(invocation, || runners)
}

fn analyze_policy_with_runner_lookup<R: AsRef<[codex_shell_command::validation::RepositoryRunner]>>(
    invocation: &CommandInvocation,
    load_runners: impl FnOnce() -> R,
) -> (ValidationPolicyClassification, String) {
    use codex_shell_command::validation as commands;
    match invocation {
        CommandInvocation::Argv { program, args } => {
            commands::analyze_validation_policy_argv_with_runner_lookup(program, args, load_runners)
        }
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            commands::analyze_validation_policy_script_with_runner_lookup(script, true, load_runners)
        }
    }
}

pub fn classify_validation(invocation: &CommandInvocation) -> ValidationClassification {
    match invocation {
        CommandInvocation::Argv { program, args } => classify_argv(program, args),
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            classify_powershell_script(script)
        }
    }
}

pub fn classify_validation_script(script: &str) -> ValidationClassification {
    codex_shell_command::validation::classify_script(script)
}

/// Observation policy, not evidence that tests executed. Build and discovery
/// commands can compile for minutes without proving a validation contract.
pub fn prefers_long_observation_wait(invocation: &CommandInvocation) -> bool {
    if matches!(
        classify_validation(invocation),
        ValidationClassification::Validation { .. }
    ) {
        return true;
    }
    match invocation {
        CommandInvocation::Argv { program, args } => {
            codex_shell_command::validation::is_build_or_discovery(program, args)
        }
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            codex_shell_command::validation::script_prefers_long_observation_wait(script)
        }
    }
}




pub fn classify_validation_invocations(
    invocations: &[CommandInvocation],
) -> ValidationClassification {
    combine_validation_classifications(invocations.iter().map(classify_validation))
}
