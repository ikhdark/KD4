//! Resolve installation layout from the executable. Bundled tool discovery and
//! update advice consume that layout; neither selects the active configuration home.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use codex_utils_absolute_path::AbsolutePathBuf;

mod ripgrep;
mod updates;

pub use updates::LATEST_RELEASE_API_URL;
pub use updates::LATEST_RELEASE_URL;
pub use updates::UpdateAction;
pub use updates::is_newer_version;
pub use updates::is_source_build_version;
pub use updates::version_from_release_tag;

const BIN_DIRNAME: &str = "bin";
const PACKAGE_METADATA_FILENAME: &str = "codex-package.json";
const PATH_DIRNAME: &str = "codex-path";
const RELEASES_DIRNAME: &str = "releases";
const RESOURCES_DIRNAME: &str = "codex-resources";
const STANDALONE_PACKAGES_DIRNAME: &str = "standalone";
static INSTALL_CONTEXT: OnceLock<InstallDiscovery> = OnceLock::new();

struct InstallDiscovery {
    context: InstallContext,
    issues: Vec<InstallDiscoveryIssue>,
}

/// Failed probes that can make the discovered installation incomplete.
#[derive(Debug)]
pub enum InstallDiscoveryIssue {
    CurrentExecutable(io::Error),
    CodexHome(io::Error),
    LayoutPath { path: PathBuf, error: io::Error },
    /// More than one launcher marker was present. The legacy precedence
    /// (pnpm, then npm, then bun) still chooses the method.
    ConflictingPackageManagers,
}

const EXECUTABLE_DISCOVERY_FAILED: &str = "Could not determine the current executable";
const HOME_DISCOVERY_FAILED: &str = "Could not determine Codex home for installation discovery";
const LAYOUT_DISCOVERY_FAILED: &str = "Could not inspect installation path";
const CONFLICTING_PACKAGE_MANAGERS: &str =
    "Multiple package-manager launch markers were present; installation method was resolved by launcher precedence.";

impl std::fmt::Display for InstallDiscoveryIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CurrentExecutable(error) => write!(f, "{EXECUTABLE_DISCOVERY_FAILED}: {error}"),
            Self::CodexHome(error) => write!(f, "{HOME_DISCOVERY_FAILED}: {error}"),
            Self::LayoutPath { path, error } => write!(f, "{LAYOUT_DISCOVERY_FAILED} {}: {error}", path.display()),
            Self::ConflictingPackageManagers => f.write_str(CONFLICTING_PACKAGE_MANAGERS),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CodexPackageLayout {
    /// The package root that contains the metadata file and layout directories.
    pub package_dir: AbsolutePathBuf,
    /// Directory containing the Codex entrypoint executable.
    pub bin_dir: AbsolutePathBuf,
    /// Directory containing managed helper binaries and data files, when present.
    pub resources_dir: Option<AbsolutePathBuf>,
    /// Folder that should be prepended to the PATH, when present.
    pub path_dir: Option<AbsolutePathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallContext {
    pub method: InstallMethod,
    pub package_layout: Option<CodexPackageLayout>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallMethod {
    Standalone {
        /// The managed standalone release directory. Legacy installs use paths
        /// such as `%CODEX_HOME%\packages\standalone\releases\0.111.0-x86_64-pc-windows-msvc`.
        /// Package-layout installs use the package root that contains `bin/`,
        /// `codex-resources/`, and `codex-path/`.
        release_dir: AbsolutePathBuf,
        /// The bundled resource directory for managed dependencies.
        resources_dir: Option<AbsolutePathBuf>,
    },
    /// A Codex binary launched through the npm-managed `codex.js` shim.
    Npm,
    /// A Codex binary launched through the bun-managed `codex.js` shim.
    Bun,
    /// A Codex binary launched through the pnpm-managed `codex.js` shim.
    Pnpm,
    /// Any other execution environment.
    ///
    /// This commonly covers `cargo run`, app-bundled Codex binaries, custom
    /// internal launchers, and tests that execute Codex from an arbitrary path.
    Other,
}

impl InstallContext {
    pub fn from_exe(current_exe: Option<&Path>, method_override: Option<InstallMethod>) -> Self {
        Self::discover(current_exe, method_override, &mut Vec::new())
    }

    fn discover(
        current_exe: Option<&Path>,
        method_override: Option<InstallMethod>,
        issues: &mut Vec<InstallDiscoveryIssue>,
    ) -> Self {
        let canonical_exe = current_exe
            .and_then(|path| record_layout_probe(path, canonicalize(path), issues));
        let package_layout = canonical_exe.as_ref()
            .and_then(|exe| CodexPackageLayout::from_exe(exe, issues));
        let method = method_override.unwrap_or_else(|| {
            let Some(exe) = canonical_exe.as_ref() else {
                return InstallMethod::Other;
            };
            let codex_home = match codex_utils_home_dir::find_codex_home() {
                Ok(path) => path,
                Err(err) => {
                    issues.push(InstallDiscoveryIssue::CodexHome(err));
                    return InstallMethod::Other;
                }
            };
            standalone_install_method(exe, &codex_home, package_layout.as_ref(), issues)
                .unwrap_or(InstallMethod::Other)
        });

        Self {
            method,
            package_layout,
        }
    }

    pub fn current() -> &'static Self {
        &Self::current_discovery().context
    }

    /// Why process discovery fell back or returned an incomplete layout.
    /// Missing optional layout directories are not failures.
    pub fn current_discovery_issues() -> &'static [InstallDiscoveryIssue] {
        &Self::current_discovery().issues
    }

    fn current_discovery() -> &'static InstallDiscovery {
        INSTALL_CONTEXT.get_or_init(|| {
            let mut issues = Vec::new();
            let current_exe = match std::env::current_exe() {
                Ok(path) => Some(path),
                Err(err) => {
                    issues.push(InstallDiscoveryIssue::CurrentExecutable(err));
                    None
                }
            };
            let mut managers = [
                ("CODEX_MANAGED_BY_PNPM", InstallMethod::Pnpm),
                ("CODEX_MANAGED_BY_NPM", InstallMethod::Npm),
                ("CODEX_MANAGED_BY_BUN", InstallMethod::Bun),
            ]
            .into_iter()
            .filter(|(marker, _)| std::env::var_os(marker).is_some());
            let method_override = managers.next().map(|(_, method)| method);
            if managers.next().is_some() {
                issues.push(InstallDiscoveryIssue::ConflictingPackageManagers);
            }
            let context = Self::discover(current_exe.as_deref(), method_override, &mut issues);
            InstallDiscovery { context, issues }
        })
    }

    // Share package-before-legacy precedence, not the caller's trust checks.
    // Each directory travels with the installation root that owns it.
    fn bundled_directories(
        &self,
    ) -> impl Iterator<Item = (&AbsolutePathBuf, &AbsolutePathBuf)> {
        let package = self.package_layout.as_ref().and_then(|layout| {
            Some((&layout.package_dir, layout.path_dir.as_ref()?))
        });
        let legacy = match &self.method {
            InstallMethod::Standalone {
                release_dir,
                resources_dir,
            } => resources_dir.as_ref().map(|dir| (release_dir, dir)),
            InstallMethod::Npm | InstallMethod::Bun | InstallMethod::Pnpm | InstallMethod::Other => {
                None
            }
        };
        package.into_iter().chain(legacy)
    }
}

impl CodexPackageLayout {
    fn from_exe(
        canonical_exe: &AbsolutePathBuf,
        issues: &mut Vec<InstallDiscoveryIssue>,
    ) -> Option<Self> {
        let bin_dir = canonical_exe.parent()?;
        if bin_dir.file_name() != Some(OsStr::new(BIN_DIRNAME)) {
            return None;
        }
        let package_dir = bin_dir.parent()?;
        let metadata_path = package_dir.join(PACKAGE_METADATA_FILENAME);
        let metadata = record_optional_layout_probe(
            metadata_path.as_path(),
            std::fs::metadata(metadata_path.as_path()),
            issues,
        )?;
        if !metadata.is_file() {
            issues.push(InstallDiscoveryIssue::LayoutPath {
                path: metadata_path.into_path_buf(),
                error: io::Error::new(io::ErrorKind::InvalidData, "expected a package metadata file"),
            });
            return None;
        }

        Some(Self {
            resources_dir: existing_dir(package_dir.join(RESOURCES_DIRNAME), issues),
            path_dir: existing_dir(package_dir.join(PATH_DIRNAME), issues),
            package_dir,
            bin_dir,
        })
    }
}

fn standalone_install_method(
    canonical_exe: &AbsolutePathBuf,
    codex_home: &AbsolutePathBuf,
    package_layout: Option<&CodexPackageLayout>,
    issues: &mut Vec<InstallDiscoveryIssue>,
) -> Option<InstallMethod> {
    let releases_root = codex_home
        .join("packages")
        .join(STANDALONE_PACKAGES_DIRNAME)
        .join(RELEASES_DIRNAME);
    // Resolve links and junctions in the installer path before comparing identities.
    let releases_root = existing_dir(releases_root, issues)?;
    let releases_root = record_layout_probe(
        releases_root.as_path(),
        canonicalize(releases_root.as_path()),
        issues,
    )?;
    let release_dir = if let Some(package_layout) = package_layout {
        package_layout.package_dir.clone()
    } else {
        canonical_exe.parent()?
    };
    // Only immediate release children belong to the installer. A nested helper
    // or an unrelated executable in the releases root is not an update target.
    if release_dir.parent().as_ref() != Some(&releases_root) {
        return None;
    }

    let resources_dir = if let Some(package_layout) = package_layout {
        package_layout.resources_dir.clone()
    } else {
        existing_dir(release_dir.join(RESOURCES_DIRNAME), issues)
    };
    Some(InstallMethod::Standalone {
        release_dir,
        resources_dir,
    })
}

fn canonicalize(path: &Path) -> io::Result<AbsolutePathBuf> {
    let canonical_path = std::fs::canonicalize(path)?;
    AbsolutePathBuf::from_absolute_path(canonical_path)
}

fn canonical_absolute_path(path: &Path) -> Option<AbsolutePathBuf> {
    canonicalize(path).ok()
}

fn existing_dir(
    path: AbsolutePathBuf,
    issues: &mut Vec<InstallDiscoveryIssue>,
) -> Option<AbsolutePathBuf> {
    let metadata = record_optional_layout_probe(
        path.as_path(),
        std::fs::metadata(path.as_path()),
        issues,
    )?;
    if metadata.is_dir() {
        Some(path)
    } else {
        issues.push(InstallDiscoveryIssue::LayoutPath {
            path: path.into_path_buf(),
            error: io::Error::new(io::ErrorKind::InvalidData, "expected a layout directory"),
        });
        None
    }
}

fn record_layout_probe<T>(
    path: &Path,
    result: io::Result<T>,
    issues: &mut Vec<InstallDiscoveryIssue>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            issues.push(InstallDiscoveryIssue::LayoutPath {
                path: path.to_path_buf(),
                error,
            });
            None
        }
    }
}

fn record_optional_layout_probe<T>(
    path: &Path,
    result: io::Result<T>,
    issues: &mut Vec<InstallDiscoveryIssue>,
) -> Option<T> {
    let result = match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A dangling layout entry is present but cannot supply its target.
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.is_symlink() => Err(error),
                Ok(_) => return None, // Replaced during the probe.
                Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
                Err(error) => Err(error),
            }
        }
        other => other,
    };
    record_layout_probe(path, result, issues)
}
