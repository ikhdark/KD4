//! Owns checking that npm would update the running package.

use std::env;
use std::path::Path;
use std::path::PathBuf;

use crate::doctor::probe_command::run_command;
use super::super::CheckStatus;
use super::super::DoctorCheck;

const NPM_COMMAND: &str = "npm.cmd";

#[derive(Debug, PartialEq, Eq)]
pub(in crate::doctor) enum NpmRootCheck {
    Match {
        package_root: PathBuf,
    },
    Mismatch {
        running_package_root: PathBuf,
        npm_package_root: PathBuf,
    },
    MissingPackageRoot,
    NpmUnavailable(String),
}

pub(in crate::doctor) enum NpmCheckContext {
    Installation,
    Updates,
}

impl NpmRootCheck {
    pub(in crate::doctor) fn apply(self, check: &mut DoctorCheck, context: NpmCheckContext) {
        let summary = match self {
            Self::Match { package_root } => {
                check
                    .details
                    .push(format!("npm update target: {}", package_root.display()));
                return;
            }
            Self::Mismatch {
                running_package_root,
                npm_package_root,
            } => {
                check.status = CheckStatus::Fail;
                check.remediation = Some(format!(
                    "Fix PATH or npm prefix so the running package root ({}) matches the npm global package root ({}).",
                    running_package_root.display(),
                    npm_package_root.display()
                ));
                check.details.push(format!(
                    "running package root: {}",
                    running_package_root.display()
                ));
                check
                    .details
                    .push(format!("npm package root: {}", npm_package_root.display()));
                match context {
                    NpmCheckContext::Installation => {
                        "The npm global prefix targets a different installation; use matched KD4 packages"
                    }
                    NpmCheckContext::Updates => "update would target a different npm install",
                }
            }
            Self::MissingPackageRoot => {
                check.status = check.status.max(CheckStatus::Warning);
                check.remediation = Some(
                    "Reinstall or update Codex so the JS shim provides CODEX_MANAGED_PACKAGE_ROOT."
                        .to_string(),
                );
                match context {
                    NpmCheckContext::Installation => {
                        "npm-managed launch is missing package-root provenance"
                    }
                    NpmCheckContext::Updates => "npm update target could not be proven",
                }
            }
            Self::NpmUnavailable(error) => {
                check.status = check.status.max(CheckStatus::Warning);
                check.details.push(format!("npm root -g failed: {error}"));
                match context {
                    NpmCheckContext::Installation => {
                        "npm-managed launch could not inspect npm global root"
                    }
                    NpmCheckContext::Updates => "npm update target could not be inspected",
                }
            }
        };
        check.summary = summary.to_string();
    }
}

pub(in crate::doctor) fn npm_global_root_check() -> NpmRootCheck {
    let Some(running_package_root) = env::var_os("CODEX_MANAGED_PACKAGE_ROOT").map(PathBuf::from)
    else {
        return NpmRootCheck::MissingPackageRoot;
    };

    let output = match run_command(NPM_COMMAND, ["root", "-g"]) {
        Ok(output) => output,
        Err(err) => return NpmRootCheck::NpmUnavailable(err),
    };
    let Some(npm_root) = output.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return NpmRootCheck::NpmUnavailable("empty output from npm root -g".to_string());
    };

    compare_npm_package_roots(&running_package_root, &PathBuf::from(npm_root))
}

fn compare_npm_package_roots(running_package_root: &Path, npm_root: &Path) -> NpmRootCheck {
    let npm_package_root = npm_root.join("@openai").join("codex");
    let running = normalize_path_for_compare(running_package_root);
    let target = normalize_path_for_compare(&npm_package_root);
    if running == target {
        NpmRootCheck::Match {
            package_root: npm_package_root,
        }
    } else {
        NpmRootCheck::Mismatch {
            running_package_root: running_package_root.to_path_buf(),
            npm_package_root,
        }
    }
}

fn normalize_path_for_compare(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = canonical.to_string_lossy().replace('\\', "/");
    raw.to_ascii_lowercase()
}
