//! Captures how this Codex process was launched.
//!
//! Runtime diagnostics answer provenance questions that are hard to infer from
//! user reports: which binary is running, which install channel it resembles,
//! which platform it targets, and whether the search command comes from bundled
//! package files or from PATH.

use std::env;

use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;
use codex_utils_build_info::BuildInfo;

use super::CheckStatus;
use super::DoctorCheck;
use super::installation::describe_install_context;
use super::installation::doctor_install_context;
use super::push_current_executable_detail;
pub(super) use crate::doctor::companion_binaries::code_mode_check;
pub(super) use crate::doctor::local_publish::local_publish_check;
pub(super) use crate::doctor::local_publish::local_publish_target_path;
pub(super) use crate::doctor::local_publish::target_sha256;

// Labels of this check's details; the human report finds them by these.
pub(super) const VERSION_LABEL: &str = "version";
pub(super) const PLATFORM_LABEL: &str = "platform";
pub(super) const INSTALL_METHOD_LABEL: &str = "install method";
pub(super) const COMMIT_LABEL: &str = "commit";
pub(super) const PROFILE_LABEL: &str = "profile";
pub(super) const CURRENT_EXECUTABLE_LABEL: &str = "current executable";

/// Builds the process provenance row for the current Codex executable.
///
/// This check is informational and should not fail on its own; inconsistent
/// install state is reported by the installation and update checks instead.
pub(super) fn runtime_check() -> DoctorCheck {
    let current_exe = env::current_exe().ok();
    let install_context = doctor_install_context(current_exe.as_deref());
    let os = env::consts::OS;
    let arch = env::consts::ARCH;
    let platform = format!("{os}-{arch}");
    let install_method = install_method_name(&install_context);
    let build_info = BuildInfo::current();
    let mut details = vec![
        format!("{VERSION_LABEL}: {}", build_info.version),
        format!("{PLATFORM_LABEL}: {platform}"),
        format!(
            "{INSTALL_METHOD_LABEL}: {}",
            describe_install_context(&install_context)
        ),
        format!("{COMMIT_LABEL}: {}", build_info.commit),
        format!("dirty: {}", build_info.dirty),
        format!("{PROFILE_LABEL}: {}", build_info.profile),
        format!("built: {}", build_info.built),
    ];
    push_current_executable_detail(&mut details, current_exe.as_deref());

    DoctorCheck::new(
        "runtime.provenance",
        "runtime",
        CheckStatus::Ok,
        format!("running {install_method} on {platform}"),
    )
    .details(details)
}

fn install_method_name(context: &InstallContext) -> &'static str {
    match &context.method {
        InstallMethod::Standalone { .. } => "standalone",
        InstallMethod::Npm => "npm",
        InstallMethod::Bun => "bun",
        InstallMethod::Pnpm => "pnpm",
        InstallMethod::Other => "local build",
    }
}
