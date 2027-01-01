//! Owns how many jobs the Cargo builds of a launch may run, from their options, environment and configuration.

use std::collections::HashMap;
use std::path::Path;

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::cargo_option_args;
use codex_shell_command::launch::cargo_words;
use codex_shell_command::launch::option_words;

use super::cargo_command::cargo_subcommand;
use super::cargo_command::is_cargo_program;
use super::cargo_command::raw_build;
use super::configuration::ConfigReadBudget;
use super::configuration::cargo_home;
use super::configuration::discovered_config;
use super::configuration::env_value;

pub const CARGO_BUILD_JOBS: &str = "CARGO_BUILD_JOBS";

/// The Cargo builds that one launch starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CargoBuild {
    /// The most jobs of the builds that no CARGO_BUILD_JOBS can or may change. Zero without one.
    pub fixed_jobs: usize,
    pub adjustable: Option<AdjustableJobs>,
}

/// The jobs of the builds that read CARGO_BUILD_JOBS and have no own limit in the launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdjustableJobs {
    /// A value has to be below this. Otherwise it raises a limit that a project configured.
    pub fewest: usize,
    pub most: usize,
}

enum Jobs {
    /// From an option or the environment, which the user or the model chose.
    Chosen(usize),
    /// From the Cargo configuration or Cargo's default. The environment overrides both.
    Configured(usize),
    Unknown,
}

/// `None` for a launch without a recognized build. The managed builds have a pool of their own.
pub async fn cargo_build(
    contents: &LaunchContents,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<CargoBuild> {
    let builds = contents
        .commands
        .iter()
        .filter(|found| !found.place.managed && compiles(found))
        .map(|found| (found.argv[1..].to_vec(), found.place.directory(cwd)))
        .collect::<Vec<_>>();
    if builds.is_empty() {
        return None;
    }
    // The variable reaches every command of the launch. A managed build takes it for a choice
    // of the user, and lets go of its own limit.
    let mut can_adjust = !contents.commands.iter().any(|found| found.place.managed);
    let environment = environment.clone();
    crate::run_blocking_command_analysis(move || {
        let processors = std::thread::available_parallelism().map_or(1, usize::from);
        let mut fixed_jobs = 0;
        let mut adjustable = None::<AdjustableJobs>;
        for (args, directory) in &builds {
            match jobs(args, directory, &environment, processors) {
                Jobs::Chosen(jobs) => fixed_jobs = fixed_jobs.max(jobs),
                Jobs::Configured(jobs) => {
                    let others = adjustable.unwrap_or(AdjustableJobs { fewest: jobs, most: jobs });
                    adjustable = Some(AdjustableJobs {
                        fewest: others.fewest.min(jobs),
                        most: others.most.max(jobs),
                    });
                }
                Jobs::Unknown => {
                    can_adjust = false;
                    fixed_jobs = fixed_jobs.max(processors);
                }
            }
        }
        if !can_adjust {
            fixed_jobs = fixed_jobs.max(adjustable.take().map_or(0, |jobs| jobs.most));
        }
        CargoBuild { fixed_jobs, adjustable }
    })
    .await
    .ok()
}

fn compiles(found: &FoundCommand) -> bool {
    found.class != CommandClass::Utility
        && raw_build(&found.argv)
        && found.argv.split_first().is_some_and(|(program, args)| {
            is_cargo_program(program)
                && cargo_subcommand(args).is_some_and(|(_, name)| {
                    matches!(
                        name,
                        "build" | "b" | "check" | "c" | "clippy" | "test" | "t" | "nextest" | "run" | "r"
                            | "bench" | "doc" | "d" | "rustc" | "rustdoc" | "fix" | "install" | "package"
                            | "publish"
                    )
                })
        })
}

fn jobs(
    args: &[String],
    directory: &Path,
    environment: &HashMap<String, String>,
    processors: usize,
) -> Jobs {
    // Cargo counts a negative number down from the processors, and refuses zero.
    let count = |jobs: i64| match usize::try_from(jobs) {
        Ok(0) => processors,
        Ok(jobs) => jobs,
        Err(_) => processors.saturating_sub(usize::try_from(jobs.unsigned_abs()).unwrap_or(usize::MAX)).max(1),
    };
    let chosen = |value: &str| Jobs::Chosen(value.parse().map_or(processors, count));
    let Some((index, subcommand)) = cargo_subcommand(args) else {
        return Jobs::Unknown;
    };
    let own = cargo_option_args(args, index);
    // The `-j` of nextest counts test threads.
    let is_nextest = subcommand == "nextest";
    if is_nextest
        && let Some((_, value)) = option_words(own, |flag| flag == "--build-jobs")
            .find(|(word, _)| *word == "--build-jobs")
    {
        return value.map_or(Jobs::Unknown, chosen);
    }
    // `install` reads the configuration of the package that it builds, not of this folder.
    let mut is_elsewhere = subcommand == "install";
    for (word, value) in cargo_words(own) {
        match word {
            "-j" | "--jobs" if !is_nextest => return value.map_or(Jobs::Unknown, chosen),
            "-C" | "--config" => is_elsewhere = true,
            // The tests in an archive are built already.
            "--archive-file" if is_nextest => return Jobs::Chosen(0),
            _ => {}
        }
    }
    if let Some(value) = env_value(environment, CARGO_BUILD_JOBS) {
        return chosen(value);
    }
    // A folder that the shell computes stands here in its source form.
    if is_elsewhere || !directory.is_dir() {
        return Jobs::Unknown;
    }
    let home = cargo_home(directory, environment);
    match discovered_config(directory, home.as_deref(), &mut ConfigReadBudget::default()) {
        Ok((configured, _)) => match configured.jobs {
            None => Jobs::Configured(processors),
            Some(toml::Value::Integer(jobs)) => Jobs::Configured(count(jobs)),
            Some(toml::Value::String(word)) if word == "default" => Jobs::Configured(processors),
            Some(_) => Jobs::Unknown,
        },
        Err(_) => Jobs::Unknown,
    }
}
