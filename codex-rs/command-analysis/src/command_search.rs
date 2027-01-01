//! The files and roots that a search depends on.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

mod exit_one;
pub mod follow_up;
mod hidden_directories;
mod hidden_failure;
mod reexports;
mod rg_arguments;
mod suggestions;

pub use reexports::RustModuleResolution;
pub use reexports::resolve_rust_module;
pub use suggestions::RgPathErrors;
pub use suggestions::rg_path_errors;
pub use suggestions::nearest_existing_paths;
pub use hidden_failure::RanProgram;
pub use hidden_failure::hidden_failures;
pub use exit_one::ExitOne;
pub use exit_one::exit_one_candidate;
pub use exit_one::ScriptSearch;
pub use exit_one::rg_search_no_match_for_launch;
pub use exit_one::script_ending_with_rg_search;
pub use hidden_directories::skipped_hidden_rg_directories_with_cancellation;
pub use rg_arguments::rg_search_path_indices;
pub use rg_arguments::rg_search_path_operands;
pub use rg_arguments::rg_search_paths_after_separator;
use exit_one::native_rg_argv;
use rg_arguments::RgArgumentRoles;

pub(crate) const RG_PATH_ERROR_NOTE: &str = "a path error is not evidence of no matches.";

struct SearchDiagnosticBudget {
    remaining: usize,
    deadline: Instant,
    cancellation: CancellationToken,
}

impl SearchDiagnosticBudget {
    fn has_capacity(&self) -> bool {
        self.remaining > 0 && !self.cancellation.is_cancelled() && Instant::now() < self.deadline
    }

    fn metadata(&mut self, path: &Path) -> Option<std::fs::Metadata> {
        self.check().ok()?;
        std::fs::symlink_metadata(path).ok()
    }

    fn check(&mut self) -> io::Result<()> {
        if !self.has_capacity() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "search diagnostic budget exhausted",
            ));
        }
        self.remaining -= 1;
        Ok(())
    }
}

fn search_state_paths(
    targets: &[PathBuf],
    explicit_input_files: &[PathBuf],
    repository_root: &Path,
    unresolved_inputs: &mut Vec<&'static str>,
) -> Vec<PathBuf> {
    let mut paths = targets.to_vec();
    paths.extend(explicit_input_files.iter().cloned());
    let git_entry = repository_root.join(".git");
    // A linked worktree's info/exclude belongs to the shared Git directory.
    // Unreadable repository metadata cannot certify a complete search scope.
    match crate::git_dirs::git_directories_at(repository_root) {
        Ok(Some((git_dir, common_dir))) => {
            if git_dir != git_entry {
                paths.push(git_entry);
            }
            paths.push(git_dir.join("commondir"));
            paths.push(common_dir.join("info").join("exclude"));
        }
        Ok(None) => {
            paths.push(git_entry.join("commondir"));
            paths.push(git_entry.join("info").join("exclude"));
        }
        Err(_) => {
            paths.push(git_entry);
            unresolved_inputs.push("git_ignore_scope");
        }
    }
    for target in targets {
        let mut ancestor = if target.is_dir() {
            Some(target.as_path())
        } else {
            target.parent()
        };
        while let Some(directory) = ancestor {
            if !directory.starts_with(repository_root) {
                break;
            }
            for ignore_name in [".gitignore", ".ignore", ".rgignore"] {
                paths.push(directory.join(ignore_name));
            }
            if directory == repository_root {
                break;
            }
            ancestor = directory.parent();
        }
    }
    paths.sort_unstable();
    paths.dedup();
    paths
}

#[derive(Debug)]
pub struct RgSearchDependencies {
    pub paths: Vec<PathBuf>,
    pub unresolved_inputs: Vec<&'static str>,
}

impl RgSearchDependencies {
    pub fn is_complete(&self) -> bool {
        self.unresolved_inputs.is_empty()
    }
}

/// Files affecting a search result, not merely the searched path operands.
/// Keep option inputs and ancestor ignore rules in the same existing scope
/// owner used by history; preflight still consumes operands alone.
pub fn rg_search_dependency_paths(argv: &[String], cwd: &Path) -> Option<RgSearchDependencies> {
    let roles = RgArgumentRoles::parse(argv);
    // `None` means the invocation reads nothing. A stdin-capable search still
    // reads files (without a readable stdin, rg walks the cwd), so it keeps
    // its targets and reports stdin as an unresolved input instead.
    if !roles.searches {
        return None;
    }
    let mut unresolved_inputs = roles.unresolved_file_inputs(argv);
    // History has no effective child environment. Require explicit opt-out of
    // ambient RIPGREP_CONFIG_PATH rather than assuming the host's environment.
    if !roles.no_config {
        unresolved_inputs.push("ambient_ripgrep_configuration");
    }
    let targets = roles.search_roots(argv, cwd);
    let mut inputs = roles
        .input_files
        .iter()
        .map(|path| cwd.join(path))
        .collect::<Vec<_>>();
    // History receives submitted argv, not necessarily the roots launched by
    // preflight. Keep the literal dependency and cover both source layouts
    // without parsing declarations again or assuming the child's configuration.
    if roles.can_resolve_module() {
        for &index in &roles.path_indices {
            let Some(path) = module_operand_path(&argv[index]) else { continue };
            let missing = cwd.join(path);
            if matches!(missing.try_exists(), Ok(true)) {
                continue;
            }
            let Some(module) = rust_module_path(&missing).or_else(|| {
                missing.extension().is_none().then_some(missing)
            }) else { continue };
            let Some(parent) = module.parent() else { continue };
            inputs.push(module.with_extension("rs"));
            inputs.push(module.join("mod.rs"));
            if parent.file_name().is_some_and(|name| name == "src") {
                inputs.push(parent.join("lib.rs"));
                if let Some(package) = parent.parent() {
                    inputs.push(package.join("Cargo.toml"));
                }
            } else {
                inputs.push(parent.with_extension("rs"));
                inputs.push(parent.join("mod.rs"));
            }
        }
    }
    // Explicit file operands are searched even when ignored. Directory walks
    // additionally depend on the ignore files that decide their membership.
    let directories = targets
        .iter()
        .filter(|path| path.is_dir() || (!path.is_file() && path.extension().is_none()))
        .cloned()
        .collect::<Vec<_>>();
    if directories.is_empty() {
        return Some(RgSearchDependencies {
            paths: targets.into_iter().chain(inputs).collect(),
            unresolved_inputs,
        });
    }
    let root = codex_git_utils::get_git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let mut paths = search_state_paths(&directories, &inputs, &root, &mut unresolved_inputs);
    paths.extend(targets);
    paths.sort_unstable();
    paths.dedup();
    Some(RgSearchDependencies {
        paths,
        unresolved_inputs,
    })
}

/// Output formats for which a successful record can be bound to a search root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgRecordKind {
    NumberedHit,
    MatchingPath,
    ListedPath,
}

/// Keep only argv provenance, not patterns or the whole command, across polls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgRecordScope {
    pub kind: RgRecordKind,
    /// Original path spelling and unique zero-based index excluding the program.
    pub operands: Vec<(String, Option<usize>)>,
}

pub fn rg_record_scope(argv: &[String], configured: bool) -> Option<RgRecordScope> {
    if !native_rg_argv(argv) {
        return None;
    }
    let roles = RgArgumentRoles::parse(argv);
    if !roles.searches || roles.uses_stdin || roles.unmodeled_output
        || (configured && !roles.no_config) || !(2..=64).contains(&roles.path_indices.len())
    {
        return None;
    }
    let kind = match (roles.files_mode, roles.matching_paths, roles.numbered) {
        (true, false, _) => RgRecordKind::ListedPath,
        (false, true, _) => RgRecordKind::MatchingPath,
        (false, false, true) => RgRecordKind::NumberedHit,
        _ => return None,
    };
    let operands = roles.path_indices.into_iter().map(|i| {
        let unique = !argv.iter().enumerate().skip(1).any(|(j, arg)| j != i && arg == &argv[i]);
        (argv[i].clone(), unique.then_some(i - 1))
    }).collect();
    Some(RgRecordScope { kind, operands })
}

fn module_operand_path(operand: &str) -> Option<&Path> {
    let path = Path::new(operand);
    (matches!(path.extension().and_then(|s| s.to_str()), None | Some("rs"))
        && operand.rsplit(['/', '\\']).next() == path.file_name().and_then(|leaf| leaf.to_str())
        && path.components().any(|c| c.as_os_str() == "src")
        && !operand.contains([':', '*', '?'])
        && !path.has_root()
        && !path.components().any(|c| c == std::path::Component::ParentDir))
        .then_some(path)
}

/// A missing conventional module is not a fuzzy filename search. Only replace
/// one absent root, with its declared local source, never a facade dependency.
pub(crate) fn rg_module_operand(
    argv: &[String],
    cwd: &Path,
    configured: bool,
) -> Option<(usize, String)> {
    let roles = RgArgumentRoles::parse(argv);
    if !roles.can_resolve_module() || (configured && !roles.no_config) {
        return None;
    }
    let mut repair = None;
    let mut budget = suggestion_budget(CancellationToken::new());
    for index in roles.path_indices {
        let Some(path) = module_operand_path(&argv[index]) else { continue };
        budget.check().ok()?;
        let missing = cwd.join(path);
        match std::fs::symlink_metadata(&missing) {
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound && repair.is_none() => {}
            Err(_) => return None,
        }
        // An absent extensionless directory can only correspond to the flat
        // file. Ask the same declaration resolver as a missing foo/mod.rs read.
        let requested = if path.extension().is_none() {
            missing.join("mod.rs")
        } else {
            missing.clone()
        };
        let owner = resolve_rust_module(&requested, cwd)?;
        if owner.reexport.is_some() || !budget.has_capacity() {
            return None;
        }
        let resolved = owner.resolved_path.strip_prefix(cwd).ok()?.to_str()?;
        if resolved.starts_with('-') {
            return None;
        }
        repair = Some((index, resolved.to_owned()));
    }
    repair
}

const MAX_SUGGESTION_ENTRIES: usize = 4_000;

fn suggestion_budget(cancellation: CancellationToken) -> SearchDiagnosticBudget {
    SearchDiagnosticBudget {
        remaining: MAX_SUGGESTION_ENTRIES,
        deadline: Instant::now() + Duration::from_millis(25),
        cancellation,
    }
}

/// Treat `foo.rs` and `foo/mod.rs` as the same conventional Rust module.
/// This is a locator for hints, not resolution of `#[path]`, cfg or re-exports.
fn rust_module_path(path: &Path) -> Option<PathBuf> {
    if path.extension()? != "rs" {
        return None;
    }
    let module = if path.file_name()? == "mod.rs" {
        path.parent()?.to_owned()
    } else {
        path.with_extension("")
    };
    if !module.file_name()?.to_str()?.chars().all(|c| c == '_' || c.is_alphanumeric()) {
        return None;
    }
    Some(module)
}
