//! Completes what a workload request leaves short: relative paths, programs on PATH and the flags
//! that make a Cargo build readable.

use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::launch::program_name;

use super::Binding;
use super::build::Build;
use super::build::CARGO_JSON;

const CARGO_QUIET: &str = "--quiet";

fn absolute(name: &str, resolve: &impl Fn(&str) -> Result<PathBuf, String>) -> Result<String, String> {
    if Path::new(name).is_absolute() {
        return Ok(name.to_owned());
    }
    Ok(resolve(name)?.to_string_lossy().into_owned())
}

/// A bare name is a file of the working directory or else the first program of that name on PATH,
/// as for a command.
fn program(name: &str, resolve: &impl Fn(&str) -> Result<PathBuf, String>) -> Result<String, String> {
    let here = absolute(name, resolve)?;
    if name.contains(['/', '\\']) || Path::new(&here).is_file() {
        return Ok(here);
    }
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .flat_map(|directory| [directory.join(format!("{name}.exe")), directory.join(name)])
            .find(|candidate| candidate.is_absolute() && candidate.is_file())
    });
    Ok(on_path.map_or(here, |found| found.to_string_lossy().into_owned()))
}

impl Binding {
    pub(crate) fn completed(mut self, resolve: &impl Fn(&str) -> Result<PathBuf, String>) -> Result<Self, String> {
        self.target = program(&self.target, resolve)?;
        if let Some(workdir) = &mut self.workdir {
            *workdir = absolute(workdir, resolve)?;
        }
        for input in &mut self.inputs {
            let full = absolute(input, resolve)?;
            // Coverage can name an input by the same spelling.
            if let Some(pointer) = self.coverage.remove(input.as_str()) {
                self.coverage.insert(full.clone(), pointer);
            }
            *input = full;
        }
        Ok(self)
    }
}

impl Build {
    pub(crate) fn completed(mut self, resolve: &impl Fn(&str) -> Result<PathBuf, String>) -> Result<Self, String> {
        self.program = program(&self.program, resolve)?;
        if matches!(program_name(&self.program).as_str(), "cargo" | "cargo-real")
            && self.args.first().is_some_and(|verb| verb == "build")
        {
            if !self.args.iter().any(|flag| flag.starts_with("--message-format")) {
                self.args.insert(1, CARGO_JSON.to_owned());
            }
            if !self.args.iter().any(|flag| matches!(flag.as_str(), "-q" | "--quiet" | "-v" | "-vv" | "--verbose")) {
                self.args.insert(1, CARGO_QUIET.to_owned());
            }
        }
        Ok(self)
    }
}