//! Working-tree observations are advisory. Use `status` for index and worktree views
//! and `inspection` for read-only comparisons.

mod apply;
mod blame;
mod classification;
mod conflicts;
mod diff_source;
mod executable;
mod filter_config;
mod fsmonitor;
mod git_path;
mod historical;
mod info;
mod inspection;
mod operations;
mod revision;
mod status;
mod working_tree;
mod workspace_metadata;
mod worktree_mode;
pub use workspace_metadata::GitWorkspaceMetadata;

/// Platform null device used to keep internal Git commands from invoking hooks.
#[cfg(windows)]
pub const DISABLED_HOOKS_PATH: &str = "NUL";

#[cfg(not(windows))]
pub const DISABLED_HOOKS_PATH: &str = "/dev/null";

pub use apply::ApplyGitRequest;
pub use apply::ApplyGitResult;
pub use apply::apply_git_patch_async;
pub use apply::unescape_c_bytes;
pub use blame::BlameAttribution;
pub use blame::BlameResult;
pub use blame::BlameSource;
pub use blame::MAX_BLAME_LINES;
pub use blame::blame_range;
pub use classification::ClassificationEvidence;
pub use classification::PathClassification;
pub use classification::PathClassifications;
pub use classification::PathLabel;
pub use classification::classify_paths;
pub use codex_protocol::protocol::GitSha;
pub use conflicts::ConflictMarkerKind;
pub use conflicts::ConflictMarkerScanStatus;
pub use conflicts::GitConflicts;
pub use conflicts::inspect_conflicts;
pub use diff_source::DiffSourceRequest;
pub use diff_source::SourceUnavailableReason;
pub use executable::git_executable;
pub use executable::git_executable_async;
pub use fsmonitor::FsmonitorOverride;
pub use fsmonitor::FsmonitorProbeRunner;
pub use fsmonitor::detect_fsmonitor_override;
pub use historical::HistoricalFile;
pub use git_path::repository_ignore_case;
pub use historical::read_historical_file;
pub use revision::validate_read_revision;
pub use operations::GIT_REPOSITORY_ROUTING_ENV;
pub use info::GitDiffToRemote;
pub use info::GitInfo;
pub use info::RepositoryContext;
pub use info::canonicalize_git_remote_url;
pub use info::collect_git_info;
pub use info::collect_git_info_assume_git_repo;
pub use info::discover_repository_context;
pub use info::get_git_remote_urls_assume_git_repo;
pub use info::get_git_remote_urls_result;
pub use info::get_git_repo_root;
pub use info::get_git_repo_root_with_fs;
pub use info::get_has_changes;
pub use info::get_head_commit_hash_result;
pub use info::git_diff_to_remote_result;
pub use info::resolve_root_git_project_for_trust;
pub use info::resolve_root_git_project_for_trust_from_checkout;
pub use inspection::CommitRangeSummary;
pub use inspection::DiffComparison;
pub use inspection::DiffEndpointKind;
pub use inspection::DiffInspection;
pub use inspection::DiffRequest;
pub use inspection::LiteralDirection;
pub use inspection::PatchEncoding;
pub use inspection::RangeTraversal;
pub use inspection::inspect_diff;
pub use inspection::summarize_commit_range;
pub use status::GitStatus;
pub use status::GitStatusEntry;
pub use status::GitStatusView;
pub use status::inspect_status;
pub use working_tree::ObservedFile;
pub use working_tree::WATCH_CAPTURE_ALLOWANCE;
pub use working_tree::WorkingTreeObservation;
pub use working_tree::WorkingTreeWaitObservation;
pub use working_tree::inspect_status_with_ownership_candidates;
pub use working_tree::observe_working_tree;
pub use working_tree::observe_working_tree_with_wait_observer;
