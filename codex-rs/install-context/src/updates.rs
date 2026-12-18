use crate::InstallContext;
use crate::InstallMethod;

/// Latest release of this fork. Update checks, release notes, and the standalone
/// installer must all use this channel: upstream releases and npm packages would
/// replace the fork with a different build.
pub const LATEST_RELEASE_URL: &str = "https://github.com/ikhdark/KD4/releases/latest";
/// GitHub API endpoint for [`LATEST_RELEASE_URL`].
pub const LATEST_RELEASE_API_URL: &str = "https://api.github.com/repos/ikhdark/KD4/releases/latest";

/// Update action appropriate for a detected Codex installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// Rerun the fork's standalone Windows installer.
    StandaloneWindows,
}

impl UpdateAction {
    /// Package-manager installs come from fork release tarballs that are not
    /// published to a registry, so no package-manager command can update them.
    pub fn from_install_context(context: &InstallContext) -> Option<Self> {
        match &context.method {
            InstallMethod::Standalone { .. } => cfg!(windows).then_some(Self::StandaloneWindows),
            InstallMethod::Npm
            | InstallMethod::Bun
            | InstallMethod::Pnpm
            | InstallMethod::Other => None,
        }
    }

    pub fn command_args(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::StandaloneWindows => (
                "powershell",
                &[
                    "-ExecutionPolicy",
                    "Bypass",
                    "-c",
                    "$env:CODEX_NON_INTERACTIVE=1; irm https://raw.githubusercontent.com/ikhdark/KD4/main/scripts/install/install.ps1 | iex",
                ],
            ),
        }
    }

    pub fn command_str(self) -> String {
        let (command, args) = self.command_args();
        shlex::try_join(std::iter::once(command).chain(args.iter().copied()))
            .unwrap_or_else(|_| format!("{command} {}", args.join(" ")))
    }
}

/// Compare two stable, three-component release versions.
pub fn is_newer_version(latest: &str, current: &str) -> Option<bool> {
    match (
        parse_release_version(latest),
        parse_release_version(current),
    ) {
        (Some(latest), Some(current)) => Some(latest > current),
        _ => None,
    }
}

/// Extract the version component from a Codex Rust release tag.
pub fn version_from_release_tag(tag: &str) -> Option<&str> {
    tag.strip_prefix("rust-v")
}

/// Return whether a version identifies an unversioned source build.
pub fn is_source_build_version(version: &str) -> bool {
    parse_release_version(version) == Some((0, 0, 0))
}

fn parse_release_version(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}
