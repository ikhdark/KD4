use codex_shell_command::git::GlobalOption;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::command_syntax::is_rg_program;
use crate::command_syntax::rg_argv_commands;
use crate::command_syntax::rg_option_consumes_next;

mod reexports;
mod suggestions;

pub use reexports::RustModuleResolution;
pub use reexports::resolve_rust_module;
pub use suggestions::missing_rg_path_advisory_with_cancellation;
pub use suggestions::nearest_existing_paths;

pub(crate) const RG_PATH_ERROR_NOTE: &str = "a path error is not evidence of no matches.";

// Admission recognizes aliases and shell shims too, but their exit codes
// do not establish a native ripgrep outcome.
fn native_rg_argv(argv: &[String]) -> bool {
    argv.first().and_then(|program| Path::new(program).file_name()?.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("rg") || name.eq_ignore_ascii_case("rg.exe"))
}

/// Classify an attributable search exit without filesystem probes or result reuse.
pub fn rg_search_no_match_eligible(command: &[String], shell_wrapper_is_owned: bool) -> bool {
    rg_search_no_match_for_launch(command, shell_wrapper_is_owned, false)
}

/// Only a direct launch with closed stdin can disambiguate rg's implicit root.
pub fn rg_search_no_match_for_launch(
    command: &[String],
    shell_wrapper_is_owned: bool,
    stdin_closed: bool,
) -> bool {
    // Explicit shell argv keeps the shell's exit status. Only an actual rg
    // process or an owned PowerShell wrapper can attribute exit 1 to rg.
    if !shell_wrapper_is_owned && !native_rg_argv(command) {
        return false;
    }
    let Ok(commands) = rg_argv_commands(command) else { return false };
    let [argv] = commands.as_slice() else { return false };
    if !native_rg_argv(argv) { return false; }
    let roles = RgArgumentRoles::parse_with_input(argv, shell_wrapper_is_owned || !stdin_closed);
    // Ignore-file dependencies affect result reuse, not rg's exit-status contract.
    // Keep stdin and executable transforms excluded; exact terminal streams and
    // empty stderr are checked by the command owner before accepting exit 1.
    roles.searches
        && !roles.uses_stdin
        && !roles.has_path_list
        // Only direct argv has the prepared process environment unchanged.
        // The launch owner vetoes ambient configs before selecting the search window.
        && (codex_shell_command::is_safe_command::is_known_safe_direct_argv(argv)
            || (!shell_wrapper_is_owned
                && codex_shell_command::is_safe_command::plain_rg_status_candidate(argv)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitOne {
    NoMatch,
    Differences,
    GitNoIndex,
    FormatCheck,
}

/// Only direct, attributed launches. Parse flags before the path separator;
/// never infer an outcome from a shell command line or diagnostic text alone.
pub fn exit_one_candidate(argv: &[String], image: &str) -> Option<ExitOne> {
    let argv = if image.eq_ignore_ascii_case("rustup.exe") {
        crate::command_preflight::formatter::rustup_child(argv).unwrap_or(argv)
    } else {
        argv
    };
    let name = Path::new(argv.first()?).file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    // Windows rustup proxies can be symlinks: the created image is rustup.exe
    // even though argv[0] selects rustfmt or cargo. This only enables formatter
    // diagnostics; the exact stream checks and failed exit remain authoritative.
    let formatter_proxy = matches!(name, "rustfmt" | "cargo")
        && image.eq_ignore_ascii_case("rustup.exe");
    if !formatter_proxy && !image.eq_ignore_ascii_case(&format!("{name}.exe")) {
        return None;
    }
    let mut args = &argv[1..];
    if name == "cargo"
        && let [toolchain, rest @ ..] = args
        && toolchain.starts_with('+')
        && toolchain.len() > 1
    {
        args = rest;
    }
    if name == "git" {
        // Only skip globals that cannot consume a value or change the exit contract.
        let (index, _) = codex_shell_command::git::subcommand(args, |_, option| {
            matches!(option, GlobalOption::NoOptionalLocks | GlobalOption::NoPager)
        })?;
        args = &args[index..];
    }
    let first = args.first()?.as_str();
    let has = |flag: &str| args.iter().take_while(|arg| arg.as_str() != "--").any(|arg| arg == flag);
    match name {
        "git" if first == "diff" && has("--no-index") => Some(ExitOne::GitNoIndex),
        "git" if first == "diff" && (has("--exit-code") || has("--quiet")) =>
            Some(ExitOne::Differences),
        "diff" | "cmp" | "fc" if args.len() >= 2 => Some(ExitOne::Differences),
        "git" if matches!(first, "grep" | "check-ignore") && args.len() >= 2 => Some(ExitOne::NoMatch),
        "grep" | "findstr" => Some(ExitOne::NoMatch),
        "rustfmt" if has("--check") => Some(ExitOne::FormatCheck),
        "cargo" if first == "fmt" && args.iter().any(|arg| arg == "--check") => Some(ExitOne::FormatCheck),
        _ => None,
    }
}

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

pub fn rg_search_path_operands(commands: &[Vec<String>]) -> Option<Vec<String>> {
    let mut saw_search = false;
    let mut operands = Vec::new();
    for argv in commands {
        if !argv.first().is_some_and(|program| is_rg_program(program)) {
            continue;
        }
        let roles = RgArgumentRoles::parse(argv);
        if !roles.searches {
            continue;
        }
        saw_search = true;
        operands.extend(
            roles
                .path_indices
                .into_iter()
                .filter_map(|index| argv.get(index).cloned()),
        );
    }
    saw_search.then_some(operands)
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

pub fn rg_search_path_indices(argv: &[String]) -> Option<Vec<usize>> {
    let roles = RgArgumentRoles::parse(argv);
    roles.searches.then_some(roles.path_indices)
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

/// The `--` that ended a search's options, and the path operands after it.
/// The pattern and a stdin `-` are not path operands.
pub fn rg_search_paths_after_separator(argv: &[String]) -> Option<(usize, Vec<usize>)> {
    let roles = RgArgumentRoles::parse(argv);
    let separator = roles.separator_index.filter(|_| roles.searches)?;
    let paths = roles
        .path_indices
        .into_iter()
        .filter(|&index| index > separator)
        .collect();
    Some((separator, paths))
}


pub fn skipped_hidden_rg_directories_with_cancellation(
    script: &str,
    cwd: &Path,
    cancellation: CancellationToken,
) -> Vec<PathBuf> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(25);
    let Some(argv) = codex_shell_command::validation::standalone_argv(script) else {
        return Vec::new();
    };
    if !argv.first().is_some_and(|program| is_rg_program(program)) {
        return Vec::new();
    }
    let roles = RgArgumentRoles::parse(&argv);
    if !roles.searches || roles.hidden || roles.hidden_advice_has_unmodeled_filters {
        return Vec::new();
    }
    // A hidden directory at rg's depth limit cannot expose a searched file:
    // its first possible file is one level deeper. Explicit roots are depth 0
    // and are already traversed by rg even when they are hidden.
    if roles.max_depth.is_some_and(|depth| depth <= 1) {
        return Vec::new();
    }
    let roots = roles.search_roots(&argv, cwd);
    // Match ripgrep's ignore walk with the hidden filter disabled so that the
    // only paths we suggest are directories the ignore rules let us reach.
    // Prune at the first hidden directory; this is not a second content search.
    let observations = std::sync::Arc::new(std::sync::Mutex::new((
        SearchDiagnosticBudget {
            remaining: 2048,
            deadline,
            cancellation: cancellation.clone(),
        },
        std::collections::BTreeSet::new(),
    )));
    'roots: for root in roots {
        if cancellation.is_cancelled() || Instant::now() >= deadline {
            break;
        }
        if !root.is_dir() {
            continue;
        }
        let for_filter = observations.clone();
        let mut walk = ignore::WalkBuilder::new(root);
        if !roles.no_ignore_dot {
            walk.add_custom_ignore_filename(".rgignore");
        }
        walk.hidden(false)
            .max_depth(roles.max_depth.map(|depth| depth - 1))
            .ignore(!roles.no_ignore_dot)
            .parents(!roles.no_ignore_parent)
            .git_ignore(!roles.no_ignore_vcs)
            .git_exclude(!roles.no_ignore_exclude && !roles.no_ignore_vcs)
            .git_global(!roles.no_ignore_global && !roles.no_ignore_vcs)
            .require_git(!roles.no_require_git)
            .current_dir(cwd)
            .filter_entry(move |entry| {
                let (budget, found) = &mut *for_filter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if budget.check().is_err() || found.len() >= 16 {
                    return true; // Yield to the loop below so it can stop.
                }
                if entry.depth() != 0
                    && entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry.file_name().to_string_lossy().starts_with('.')
                {
                    if entry.file_name() != ".git" {
                        found.insert(entry.path().to_path_buf());
                    }
                    return false;
                }
                true
            });
        for entry in walk.build() {
            let (budget, found) = &mut *observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entry.is_err() {
                let _ = budget.check();
            }
            if !budget.has_capacity() || found.len() >= 16 {
                break 'roots;
            }
        }
    }
    let (_, found) = &mut *observations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::take(found).into_iter().collect()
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

struct RgArgumentRoles<'a> {
    hidden: bool,
    unrestricted: usize,
    path_indices: Vec<usize>,
    input_files: Vec<&'a str>,
    searches: bool,
    follows_links: bool,
    max_depth: Option<usize>,
    hidden_advice_has_unmodeled_filters: bool,
    no_ignore_global: bool,
    no_ignore_parent: bool,
    no_ignore_dot: bool,
    no_ignore_vcs: bool,
    no_ignore_exclude: bool,
    no_require_git: bool,
    no_config: bool,
    files_mode: bool,
    type_list: bool,
    explicit_pattern: bool,
    uses_stdin: bool,
    has_path_list: bool,
    numbered: bool,
    matching_paths: bool,
    unmodeled_output: bool,
    /// The `--` that ended option parsing; a later `--` is an operand.
    separator_index: Option<usize>,
}

impl<'a> RgArgumentRoles<'a> {
    fn can_resolve_module(&self) -> bool {
        self.searches && !self.files_mode && !self.uses_stdin
            && !self.unmodeled_output && !self.follows_links
    }

    fn search_roots(&self, argv: &[String], cwd: &Path) -> Vec<PathBuf> {
        if self.path_indices.is_empty() {
            vec![cwd.to_path_buf()]
        } else {
            self.path_indices.iter().map(|index| cwd.join(&argv[*index])).collect()
        }
    }

    fn unresolved_file_inputs(&self, argv: &[String]) -> Vec<&'static str> {
        let mut unresolved = Vec::new();
        for (present, reason) in [
            (self.uses_stdin, "stdin"),
            (self.has_path_list, "ripgrep_path_list"),
            (self.follows_links, "symlink_targets"),
            (!self.no_ignore_global, "global_ignore_configuration"),
            (!self.no_ignore_parent, "parent_ignore_files"),
            (
                !codex_shell_command::is_safe_command::is_known_safe_direct_argv(argv),
                "unsupported_transform_or_options",
            ),
        ] {
            if present {
                unresolved.push(reason);
            }
        }
        unresolved
    }

    fn input_file_or_stdin(&mut self, value: Option<&'a str>) {
        if value == Some("-") {
            self.uses_stdin = true;
        } else {
            self.input_files.extend(value);
        }
    }

    fn option(&mut self, flag: &str, value: Option<&'a str>) {
        // Classify only options seen by the argument parser, never option
        // values, patterns or paths after --. Unknown formats fail closed for
        // mixed-result diagnostics without changing any other search policy.
        // In particular, context rows can contain ":number:" in arbitrary
        // nonmatching text, so exclude -A/-B/-C and their long forms.
        match flag {
            "-n" | "--line-number" => self.numbered = true,
            "-N" | "--no-line-number" => self.numbered = false,
            "-l" | "--files-with-matches" => self.matching_paths = true,
            "--color" if value == Some("never") => {}
            "--files" | "--no-config" | "-e" | "--regexp" | "-g" | "--glob" | "--iglob" | "-G" | "--glob-not"
            | "-i" | "--ignore-case" | "-s" | "--case-sensitive" | "-S" | "--smart-case"
            | "-F" | "--fixed-strings" | "-w" | "--word-regexp" | "-x" | "--line-regexp"
            | "-H" | "--with-filename" | "--no-heading" | "--hidden" | "-." | "--no-hidden"
            | "-u" | "--unrestricted" | "--no-ignore" | "--no-ignore-vcs" | "--no-ignore-parent"
            | "--no-ignore-global" | "--no-ignore-dot" | "--no-ignore-exclude" | "--no-require-git"
            | "-t" | "--type" | "-T" | "--type-not" | "-d" | "--max-depth" | "--maxdepth"
            | "-m" | "--max-count" | "-j" | "--threads" | "--max-filesize" | "--sort" | "--sortr"
            | "-M" | "--max-columns" | "--max-columns-preview"
            | "-P" | "--pcre2" | "--engine" | "-L" | "--follow" | "--no-follow" | "--no-stats"
            | "-v" | "--invert-match" | "-o" | "--only-matching" | "--column" | "--no-column"
            | "-a" | "--text" | "--no-messages" | "--no-unicode" | "--crlf" => {}
            _ => self.unmodeled_output = true,
        }
        match flag {
            // `-.` is rg's short spelling of --hidden.
            "--hidden" | "-." => self.hidden = true,
            "--no-hidden" => self.hidden = false,
            "-u" | "--unrestricted" => {
                self.unrestricted += 1;
                self.option("--no-ignore", None);
                if self.unrestricted >= 2 {
                    self.hidden = true;
                }
            }
            "--no-ignore" | "--ignore" => {
                let disabled = flag == "--no-ignore";
                self.no_ignore_global = disabled;
                self.no_ignore_parent = disabled;
                self.no_ignore_dot = disabled;
                self.no_ignore_vcs = disabled;
                self.no_ignore_exclude = disabled;
            }
            "--no-ignore-dot" => self.no_ignore_dot = true,
            "--ignore-dot" => self.no_ignore_dot = false,
            "--no-ignore-vcs" => self.no_ignore_vcs = true,
            "--ignore-vcs" => self.no_ignore_vcs = false,
            "--no-ignore-exclude" => self.no_ignore_exclude = true,
            "--ignore-exclude" => self.no_ignore_exclude = false,
            "--no-require-git" => self.no_require_git = true,
            "--require-git" => self.no_require_git = false,
            "--no-ignore-global" => self.no_ignore_global = true,
            "--ignore-global" => self.no_ignore_global = false,
            "--no-ignore-parent" => self.no_ignore_parent = true,
            "--no-config" => self.no_config = true,
            "--ignore-parent" => self.no_ignore_parent = false,
            "--files" => self.files_mode = true,
            "--type-list" => self.type_list = true,
            "-e" | "--regexp" => self.explicit_pattern = true,
            "-f" | "--file" => {
                self.explicit_pattern = true;
                self.input_file_or_stdin(value);
            }
            "--in" | "--in0" => {
                // The list itself is an input; its entries are additional
                // operands, not covered by the literal argv dependency set.
                self.has_path_list = true;
                self.hidden_advice_has_unmodeled_filters = true;
                self.input_file_or_stdin(value);
            }
            "--ignore-file" => {
                self.input_files.extend(value);
                self.hidden_advice_has_unmodeled_filters = true;
            }
            "-d" | "--max-depth" | "--maxdepth" => {
                self.max_depth = value.and_then(|value| value.parse().ok());
                self.hidden_advice_has_unmodeled_filters |= self.max_depth.is_none();
            }
            // The diagnostic walk does not reconstruct rg's ordered glob,
            // type or other explicit path filters. A candidate would not be
            // attributable to --hidden alone, so do not run the walk.
            "-g" | "--glob" | "--iglob" | "-G" | "--glob-not" | "-t" | "--type" | "-T" | "--type-not"
            | "--max-filesize" | "--one-file-system" => {
                self.hidden_advice_has_unmodeled_filters = true;
            }
            "-L" | "--follow" => self.follows_links = true,
            "--no-follow" => self.follows_links = false,
            "-h" | "--help" | "-V" | "--version" | "--pcre2-version"
            | "--generate" => self.searches = false,
            _ => {}
        }
    }

    fn parse(argv: &'a [String]) -> Self {
        Self::parse_with_input(argv, true)
    }

    fn parse_with_input(argv: &'a [String], stdin_may_be_readable: bool) -> Self {
        let mut roles = Self {
            hidden: false,
            unrestricted: 0,
            path_indices: Vec::new(),
            input_files: Vec::new(),
            searches: true,
            follows_links: false,
            max_depth: None,
            hidden_advice_has_unmodeled_filters: false,
            no_ignore_global: false,
            no_ignore_parent: false,
            no_ignore_dot: false,
            no_ignore_vcs: false,
            no_ignore_exclude: false,
            no_require_git: false,
            no_config: false,
            files_mode: false,
            type_list: false,
            explicit_pattern: false,
            uses_stdin: false,
            has_path_list: false,
            numbered: false,
            matching_paths: false,
            unmodeled_output: false,
            separator_index: None,
        };
        let mut options_finished = false;
        let mut index = 1;
        while let Some(arg) = argv.get(index) {
            if options_finished || !arg.starts_with('-') || arg == "-" {
                roles.path_indices.push(index);
            } else if arg == "--" {
                options_finished = true;
                roles.separator_index = Some(index);
            } else if arg.starts_with("--") {
                let (flag, mut value) = arg
                    .split_once('=')
                    .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
                if value.is_none() && rg_option_consumes_next(flag) {
                    index += 1;
                    value = argv.get(index).map(String::as_str);
                }
                roles.option(flag, value);
            } else {
                // A value-taking short option consumes the rest of its cluster
                // or the next argument. Neither is another option.
                for (offset, flag) in arg.char_indices().skip(1) {
                    let flag_name = format!("-{flag}");
                    if rg_option_consumes_next(&flag_name) {
                        let remainder = &arg[offset + flag.len_utf8()..];
                        let value = if remainder.is_empty() {
                            index += 1;
                            argv.get(index).map(String::as_str)
                        } else {
                            Some(remainder)
                        };
                        roles.option(&flag_name, value);
                        break;
                    }
                    roles.option(&flag_name, None);
                }
            }
            index += 1;
        }
        roles.searches &= !roles.type_list || roles.files_mode;
        if !roles.files_mode && !roles.explicit_pattern && !roles.path_indices.is_empty() {
            roles.path_indices.remove(0);
        }
        // With no explicit path, rg may select a readable stdin stream.
        roles.uses_stdin |= stdin_may_be_readable && !roles.files_mode
            && roles.path_indices.is_empty() && !roles.has_path_list;
        roles.path_indices.retain(|&index| {
            if argv[index] == "-" {
                roles.uses_stdin = true;
                false
            } else {
                true
            }
        });
        roles
    }
}
