use std::env;
use std::ffi::OsStr;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::time::Duration;
use std::time::Instant;

use codex_install_context::CodexPackageLayout;
use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;

use super::CheckStatus;
use super::DoctorCheck;
use super::DoctorIssue;
use super::push_path_detail;

const NPM_COMMAND: &str = "npm.cmd";

pub(super) fn installation_check(show_details: bool) -> DoctorCheck {
    let mut details = Vec::new();
    let current_exe = env::current_exe().ok();
    push_path_detail(&mut details, "current executable", current_exe.as_deref());
    let inherited_managed_env = inherited_managed_env_for_cargo_binary(current_exe.as_deref());
    let install_context = doctor_install_context(current_exe.as_deref());
    details.push(format!(
        "install context: {}",
        describe_install_context(&install_context)
    ));
    if inherited_managed_env {
        details.push(
            "ignored inherited package-manager launch env for cargo-built binary".to_string(),
        );
    }
    details.push(format!(
        "managed by npm: {}",
        doctor_managed_by_npm(current_exe.as_deref())
    ));
    details.push(format!(
        "managed by bun: {}",
        env::var_os("CODEX_MANAGED_BY_BUN").is_some()
    ));
    details.push(format!(
        "managed by pnpm: {}",
        env::var_os("CODEX_MANAGED_BY_PNPM").is_some()
    ));
    push_env_path_detail(
        &mut details,
        "managed package root",
        "CODEX_MANAGED_PACKAGE_ROOT",
    );

    let mut status = CheckStatus::Ok;
    let mut summary = "installation looks consistent".to_string();
    let mut path_probe_issue = None;

    match codex_path_entries() {
        Ok(path_entries) => {
            if path_entries.len() > 1 {
                details.push(format!("PATH codex entries: {}", path_entries.len()));
            }
            if show_details || path_entries.len() > 1 {
                details.extend(
                    path_entries
                        .iter()
                        .enumerate()
                        .map(|(index, path)| format!("PATH codex #{}: {path}", index + 1)),
                );
            }
        }
        Err(err) => {
            details.push(format!("PATH codex probe: failed ({err})"));
            // The Windows where utility is not expected on other platforms.
            if cfg!(windows) {
                status = CheckStatus::Warning;
                summary = "Codex entries on PATH could not be checked".to_string();
                path_probe_issue = Some(
                    DoctorIssue::new(CheckStatus::Warning, "where codex probe failed")
                        .measured(err)
                        .expected("where codex returns matches or a no-match result")
                        .remedy("Verify that where.exe is available and can search PATH.")
                        .field("PATH codex probe"),
                );
            }
        }
    }

    let mut check = DoctorCheck::new("installation", "install", status, summary).details(details);
    if let Some(issue) = path_probe_issue {
        check = check.issue(issue);
    }
    if doctor_managed_by_npm(current_exe.as_deref()) {
        npm_global_root_check().apply(&mut check, NpmCheckContext::Installation);
    }
    check
}

pub(super) fn doctor_install_context(current_exe: Option<&Path>) -> InstallContext {
    if inherited_managed_env_for_cargo_binary(current_exe) {
        InstallContext {
            method: InstallMethod::Other,
            package_layout: None,
        }
    } else {
        InstallContext::current().clone()
    }
}

pub(super) fn doctor_managed_by_npm(current_exe: Option<&Path>) -> bool {
    env::var_os("CODEX_MANAGED_BY_NPM").is_some()
        && !inherited_managed_env_for_cargo_binary(current_exe)
}

fn inherited_managed_env_for_cargo_binary(current_exe: Option<&Path>) -> bool {
    if env::var_os("CODEX_MANAGED_BY_NPM").is_none()
        && env::var_os("CODEX_MANAGED_BY_BUN").is_none()
        && env::var_os("CODEX_MANAGED_BY_PNPM").is_none()
    {
        return false;
    }

    let Some(current_exe) = current_exe else {
        return false;
    };
    let components = current_exe
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    components
        .windows(2)
        .any(|window| window[0] == "target" && matches!(window[1].as_ref(), "debug" | "release"))
}

pub(super) fn describe_install_context(context: &InstallContext) -> String {
    match &context.method {
        InstallMethod::Standalone {
            release_dir,
            resources_dir,
        } => match &context.package_layout {
            Some(package_layout) => {
                let resources = display_optional_path(package_layout.resources_dir.as_deref());
                let path = display_optional_path(package_layout.path_dir.as_deref());
                format!(
                    "standalone (windows, package {}, bin {}, resources {resources}, path {path})",
                    package_layout.package_dir.display(),
                    package_layout.bin_dir.display()
                )
            }
            None => {
                let resources = display_optional_path(resources_dir.as_deref());
                format!(
                    "standalone (windows, release {}, resources {resources})",
                    release_dir.display()
                )
            }
        },
        InstallMethod::Npm => {
            describe_method_with_package_layout("npm", context.package_layout.as_ref())
        }
        InstallMethod::Bun => {
            describe_method_with_package_layout("bun", context.package_layout.as_ref())
        }
        InstallMethod::Pnpm => {
            describe_method_with_package_layout("pnpm", context.package_layout.as_ref())
        }
        InstallMethod::Other => {
            describe_method_with_package_layout("other", context.package_layout.as_ref())
        }
    }
}

fn describe_method_with_package_layout(
    method: &str,
    package_layout: Option<&CodexPackageLayout>,
) -> String {
    match package_layout {
        Some(package_layout) => {
            let resources = display_optional_path(package_layout.resources_dir.as_deref());
            let path = display_optional_path(package_layout.path_dir.as_deref());
            format!(
                "{method} (package {}, bin {}, resources {resources}, path {path})",
                package_layout.package_dir.display(),
                package_layout.bin_dir.display()
            )
        }
        None => method.to_string(),
    }
}

fn display_optional_path(path: Option<&Path>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum NpmRootCheck {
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

pub(super) enum NpmCheckContext {
    Installation,
    Updates,
}

impl NpmRootCheck {
    pub(super) fn apply(self, check: &mut DoctorCheck, context: NpmCheckContext) {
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

pub(super) fn npm_global_root_check() -> NpmRootCheck {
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

fn codex_path_entries() -> Result<Vec<String>, String> {
    let output = run_command_with_timeout("where", ["codex"], Duration::from_secs(5))?;
    // Windows where.exe reports no matches with exit code 1.
    if cfg!(windows) && output.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    Ok(successful_command_stdout(output)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn run_command<I, S>(program: &str, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    successful_command_stdout(run_command_with_timeout(
        program,
        args,
        Duration::from_secs(5),
    )?)
}

fn successful_command_stdout(output: Output) -> Result<String, String> {
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("exited with status {}", output.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_command_with_timeout<I, S>(
    program: &str,
    args: I,
    timeout: Duration,
) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Seek;
    use std::io::SeekFrom;
    const MAX_OUTPUT: u64 = 64 * 1024;
    let run = || -> std::io::Result<Result<Output, String>> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .spawn()?;
        let start = Instant::now();
        let status = (|| -> std::io::Result<Result<std::process::ExitStatus, String>> {
            loop {
                let too_large =
                    stdout.metadata()?.len() > MAX_OUTPUT || stderr.metadata()?.len() > MAX_OUTPUT;
                if start.elapsed() >= timeout || too_large {
                    return Ok(Err(if too_large {
                        "diagnostic command output limit exceeded".to_string()
                    } else {
                        format!(
                            "diagnostic command {program:?} timed out after {} ms",
                            timeout.as_millis()
                        )
                    }));
                }
                if let Some(status) = child.try_wait()? {
                    return Ok(Ok(status));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        let status = match status {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                let _ = child.kill();
                child.wait()?;
                return Ok(Err(err));
            }
            Err(err) => {
                let _ = child.kill();
                child.wait()?;
                return Err(err);
            }
        };
        stdout.seek(SeekFrom::Start(0))?;
        stderr.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.take(MAX_OUTPUT + 1).read_to_end(&mut out)?;
        stderr.take(MAX_OUTPUT + 1).read_to_end(&mut err)?;
        if out.len() as u64 > MAX_OUTPUT || err.len() as u64 > MAX_OUTPUT {
            return Ok(Err("diagnostic command output limit exceeded".to_string()));
        }
        Ok(Ok(Output {
            status,
            stdout: out,
            stderr: err,
        }))
    };
    run().map_err(|err| err.to_string())?
}

fn push_env_path_detail(details: &mut Vec<String>, label: &str, name: &str) {
    match env::var_os(name) {
        Some(path) => details.push(format!("{label}: {}", PathBuf::from(path).display())),
        None => details.push(format!("{label}: not set")),
    }
}
