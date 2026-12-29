//! Trusted repository runner declarations and recipe matching.

use super::CommandClass;
use super::program_name;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RunnerOperation {
    Test,
    Check,
    Lint,
    Bench,
    Fuzz,
}

/// Repository-owned entrypoints. These declarations must be loaded from trusted
/// repository state by the caller, never from command output or tool arguments.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRunner {
    #[serde(skip)]
    pub path_context: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// Where it runs its work, if that is not the folder of the launch.
    #[serde(skip)]
    pub directory: Option<std::path::PathBuf>,
    pub programs: Vec<String>,
    pub prefixes: Vec<Vec<String>>,
    #[serde(default)]
    pub operations: Vec<RunnerOperation>,
    #[serde(default)]
    pub options: std::collections::BTreeMap<String, usize>,
    #[serde(default)]
    pub allow_extra_args: bool,
    /// The declared owner. Only `rust_build_status` names the managed Rust lane.
    #[serde(default)]
    pub admission_runner: Option<String>,
    /// The separator before a child command, which is classified on its own.
    #[serde(default)]
    pub passthrough_after: Option<String>,
    /// Positional transport prefix, including recipe and lane arguments.
    #[serde(default)]
    pub passthrough_args: Option<usize>,
}

impl RepositoryRunner {
    /// Unknown owners are allowed in declarations, but confer no Rust lane authority.
    pub fn is_rust_build_status(&self) -> bool {
        self.admission_runner.as_deref() == Some("rust_build_status")
    }

    /// The command that a matched launch passes on.
    pub(super) fn child(&self, args: &[String]) -> Option<Vec<String>> {
        if let Some(skip) = self.passthrough_args {
            return args.get(skip..).filter(|child| !child.is_empty()).map(<[String]>::to_vec);
        }
        if let Some(separator) = &self.passthrough_after {
            let at = args.iter().position(|arg| arg == separator)?;
            return Some(args[at + 1..].to_vec()).filter(|child| !child.is_empty());
        }
        let verb = self.lane_verb(args)?;
        let package = args.get(1).filter(|package| !package.starts_with('-'))?;
        let cargo = ["cargo", verb, "-p", package].map(str::to_owned);
        Some(cargo.into_iter().chain(args[2..].iter().cloned()).collect())
    }

    /// What Cargo does with the package that a managed lane recipe names.
    fn lane_verb(&self, args: &[String]) -> Option<&'static str> {
        let (verb, operation) = match args.first()?.as_str() {
            "check-lane" => ("check", RunnerOperation::Check),
            "clippy-lane" => ("clippy", RunnerOperation::Lint),
            _ => return None,
        };
        (self.is_rust_build_status() && self.operations.contains(&operation)).then_some(verb)
    }

    /// The work that the declared operations amount to.
    pub(super) fn class(&self) -> Option<CommandClass> {
        self.operations.iter().map(|operation| match operation {
            RunnerOperation::Check | RunnerOperation::Lint => CommandClass::Checks,
            RunnerOperation::Test | RunnerOperation::Bench | RunnerOperation::Fuzz => CommandClass::Tests,
        }).max()
    }

    pub fn matches(&self, program: &str, args: &[String]) -> bool {
        let binary = program_name(program);
        if binary == "just" && self.just_options_change_owner(args) {
            return false;
        }
        if self.passthrough_args.is_some() && self.passthrough_after.is_some() {
            return false;
        }
        let args = if let Some(separator) = &self.passthrough_after {
            if separator.is_empty() {
                return false;
            }
            let Some(index) = args.iter().position(|arg| arg == separator) else {
                return false;
            };
            &args[..index]
        } else {
            args
        };
        if (self.operations.is_empty() && self.passthrough_after.is_none() && self.passthrough_args.is_none())
            || !self.programs.contains(&binary)
            || (if binary == "just" {
                self.just_owned_args(args)
            } else {
                args
            })
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "--help" | "--version"))
        {
            return false;
        }
        self.prefixes.iter().any(|prefix| {
            if prefix.is_empty() {
                return false;
            }
            let mut index = 0;
            for expected in prefix {
                while let Some(arg) = args.get(index) {
                    if let Some(count) = self.options.get(arg) {
                        index += count + 1;
                    } else if arg
                        .split_once('=')
                        .is_some_and(|(key, _)| self.options.get(key) == Some(&1))
                    {
                        index += 1;
                    } else {
                        break;
                    }
                }
                let matches = args.get(index).is_some_and(|actual| {
                    if expected.contains('/')
                        && let Some((root, cwd)) = &self.path_context
                    {
                        use codex_utils_absolute_path::AbsolutePathBuf;
                        AbsolutePathBuf::resolve_path_against_base(expected, root)
                            == AbsolutePathBuf::resolve_path_against_base(actual, cwd)
                    } else {
                        actual == expected
                    }
                });
                if !matches {
                    return false;
                }
                index += 1;
            }
            index == args.len() || self.allow_extra_args
        })
    }

    /// A declared positional transport or fixed Rust lane has a known
    /// boundary between Just's arguments and the child arguments.
    fn just_owned_args<'a>(&self, args: &'a [String]) -> &'a [String] {
        if let Some(skip) = self.passthrough_args {
            return args.get(..skip).unwrap_or(args);
        }
        if self.lane_verb(args).is_some() { args.get(..2).unwrap_or(args) } else { args }
    }

    /// Whether an option of Just's own selects another justfile, folder, shell or
    /// execution mode. A recipe's forwarded option values do not. Unknown recipe
    /// layouts keep the conservative scan.
    fn just_options_change_owner(&self, args: &[String]) -> bool {
        self.just_owned_args(args).iter().any(|arg| {
            let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
            matches!(
                flag,
                "--set"
                    | "--justfile"
                    | "--file"
                    | "--justfile-name"
                    | "--ceiling"
                    | "--global-justfile"
                    | "-g"
                    | "--working-directory"
                    | "--directory"
                    | "--shell"
                    | "--shell-arg"
                    | "--clear-shell-args"
                    | "--shell-command"
                    | "--command"
                    | "--dry-run"
                    | "-n"
                    | "--list"
                    | "-l"
                    | "--show"
                    | "-s"
                    | "--summary"
                    | "--dump"
                    | "--evaluate"
                    | "--choose"
                    | "--usage"
                    | "--changelog"
                    | "--clean"
                    | "--completions"
                    | "--edit"
                    | "-e"
                    | "--fmt"
                    | "--init"
                    | "--json"
                    | "--groups"
                    | "--man"
                    | "--variables"
                    | "--dotenv-path"
                    | "--dotenv-filename"
                    | "--dotenv-command"
                    | "--no-deps"
            ) || (!arg.starts_with("--")
                && ["-f", "-d", "-c", "-F"]
                    .iter()
                    .any(|flag| arg.starts_with(*flag)))
                || arg.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                })
        })
    }
}
