//! Trusted repository runner declarations and recipe matching.

use super::ValidationExecutionMode;
use super::ValidationOperation;
use super::normalized_program_name;
use serde::Deserialize;

/// Repository-owned entrypoints. These declarations must be loaded from trusted
/// repository state by the caller, never from command output or tool arguments.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryRunner {
    #[serde(skip)]
    pub path_context: Option<(std::path::PathBuf, std::path::PathBuf)>,
    pub programs: Vec<String>,
    pub prefixes: Vec<Vec<String>>,
    #[serde(default)]
    pub operations: Vec<ValidationOperation>,
    #[serde(default)]
    pub options: std::collections::BTreeMap<String, usize>,
    /// Just variables whose overrides are limited to finite, nonnegative
    /// decimal literals. Unlike an unrestricted `--set: 2` option, this cannot
    /// change the recipe's executable, working directory, or shell.
    #[serde(default)]
    pub just_numeric_variables: Vec<String>,
    #[serde(default)]
    pub allow_extra_args: bool,
    #[serde(default)]
    pub receipt_runner: Option<String>,
    /// Authenticates non-execution admission reports, not test receipts.
    #[serde(default)]
    pub admission_runner: Option<String>,
    /// Classify child argv; passthrough wrappers cannot authenticate receipts.
    #[serde(default)]
    pub passthrough_after: Option<String>,
    /// Positional transport prefix, including recipe and lane arguments.
    #[serde(default)]
    pub passthrough_args: Option<usize>,
    #[serde(default)]
    pub execution_mode: Option<ValidationExecutionMode>,
}

impl RepositoryRunner {
    /// Unknown admission owners are allowed in declarations, but confer no Rust lane authority.
    pub fn is_rust_build_status(&self) -> bool {
        self.admission_runner.as_deref() == Some("rust_build_status")
    }

    pub fn matches_rust_run_lane(&self, program: &str, args: &[String]) -> bool {
        self.is_rust_build_status()
            && self.passthrough_after.as_deref() == Some("--")
            && self.matches(program, args)
    }

    /// For a matched wrapper, distinguish a missing child from a non-wrapper.
    pub(super) fn forwarded_args<'a>(&self, args: &'a [String]) -> Option<&'a [String]> {
        let start = if let Some(skip) = self.passthrough_args {
            skip
        } else {
            let separator = self.passthrough_after.as_ref()?;
            args.iter().position(|arg| arg == separator).map_or(args.len(), |i| i + 1)
        };
        Some(args.get(start..).unwrap_or_default())
    }

    pub(super) fn normalized_args<'a>(&self, program: &str, args: &'a [String]) -> Option<&'a [String]> {
        self.args_for_binary(&normalized_program_name(program), args)
    }

    fn args_for_binary<'a>(&self, binary: &str, args: &'a [String]) -> Option<&'a [String]> {
        if binary == "just" { self.just_runner_args(args) } else { Some(args) }
    }

    pub fn matches(&self, program: &str, args: &[String]) -> bool {
        let binary = normalized_program_name(program);
        let Some(args) = self.args_for_binary(&binary, args) else {
            return false;
        };
        if self.passthrough_args.is_some()
            && (self.receipt_runner.is_some() || self.passthrough_after.is_some())
        {
            return false;
        }
        let args = if let Some(separator) = &self.passthrough_after {
            if separator.is_empty() || self.receipt_runner.is_some() {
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

    /// Only a declared Rust lane has a known boundary between Just's
    /// arguments and the arguments forwarded to Cargo/the child executable.
    fn just_owned_args<'a>(&self, args: &'a [String]) -> &'a [String] {
        if !self.is_rust_build_status() {
            return args;
        }
        match args.first().map(String::as_str) {
            Some("cargo-lane") if self.passthrough_args == Some(2) => {
                args.get(..2).unwrap_or(args)
            }
            Some("check-lane") if self.operations.contains(&ValidationOperation::Check) => {
                args.get(..2).unwrap_or(args)
            }
            Some("clippy-lane") if self.operations.contains(&ValidationOperation::Lint) => {
                args.get(..2).unwrap_or(args)
            }
            Some("clippy") if self.operations.contains(&ValidationOperation::Lint) => &args[..1],
            _ => args,
        }
    }

    fn just_runner_args<'a>(&self, mut args: &'a [String]) -> Option<&'a [String]> {
        while args.first().is_some_and(|arg| arg == "--set") {
            let name = args.get(1)?;
            let value = args.get(2)?;
            if !self.just_numeric_variables.contains(name)
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
                || !value
                    .parse::<f64>()
                    .is_ok_and(|number| number.is_finite() && number >= 0.0)
            {
                return None;
            }
            args = &args[3..];
        }
        // A recipe's forwarded option values do not select Just's producer
        // or execution mode. Unknown recipe layouts keep the conservative scan.
        if self.just_owned_args(args).iter().any(|arg| {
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
        }) {
            return None;
        }
        Some(args)
    }
}

/// Public KD4 lane recipes own exactly a recipe and lane before the child argv.
pub fn just_lane_child(args: &[String]) -> Option<&[String]> {
    (args.first()?.as_str() == "cargo-lane")
        .then(|| args.get(2..)).flatten().filter(|args| !args.is_empty())
}
