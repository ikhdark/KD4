use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

use super::command_preflight::is_rg_program;
use super::command_preflight::rg_argv_commands;
use super::command_preflight::rg_option_consumes_next;

/// Classify an attributable search exit without filesystem probes or result reuse.
pub fn rg_search_no_match_eligible(command: &[String], shell_wrapper_is_owned: bool) -> bool {
    // Explicit shell argv keeps the shell's exit status. Only an actual rg
    // process or an owned PowerShell wrapper can attribute exit 1 to rg.
    if !shell_wrapper_is_owned && !command.first().is_some_and(|program| is_rg_program(program)) {
        return false;
    }
    let Ok(commands) = rg_argv_commands(command) else { return false };
    let [argv] = commands.as_slice() else { return false };
    if !argv.first().is_some_and(|program| is_rg_program(program)) { return false; }
    let roles = RgArgumentRoles::parse(argv);
    // Ignore-file dependencies affect result reuse, not rg's exit-status contract.
    // Keep stdin and executable transforms excluded; exact terminal streams and
    // empty stderr are checked by the command owner before accepting exit 1.
    roles.searches
        && !roles.uses_stdin
        && codex_shell_command::is_safe_command::is_known_safe_direct_argv(argv)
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
    let targets = if roles.path_indices.is_empty() {
        vec![cwd.to_path_buf()]
    } else {
        roles
            .path_indices
            .iter()
            .map(|index| cwd.join(&argv[*index]))
            .collect()
    };
    let inputs = roles
        .input_files
        .iter()
        .map(|path| cwd.join(path))
        .collect::<Vec<_>>();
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

pub fn rg_search_path_indices(argv: &[String]) -> Option<Vec<usize>> {
    let roles = RgArgumentRoles::parse(argv);
    roles.searches.then_some(roles.path_indices)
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
    let roots = if roles.path_indices.is_empty() {
        vec![cwd.to_path_buf()]
    } else {
        roles
            .path_indices
            .iter()
            .map(|index| cwd.join(&argv[*index]))
            .collect()
    };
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

const MAX_MISSING_PATH_NOTES: usize = 3;

const MAX_PATH_SUGGESTIONS: usize = 3;

const MAX_SUGGESTION_DEPTH: usize = 3;
const MAX_SUGGESTION_ENTRIES: usize = 4_000;
const MAX_SUGGESTION_CLIMBS: usize = 2;


pub fn missing_rg_path_advisory_with_cancellation(
    output: &str,
    cwd: &Path,
    cancellation: CancellationToken,
) -> Option<String> {
    let mut budget = suggestion_budget(cancellation);
    missing_rg_path_advisory_with_budget(output, cwd, &mut budget)
}

fn missing_rg_path_advisory_with_budget(
    output: &str,
    cwd: &Path,
    budget: &mut SearchDiagnosticBudget,
) -> Option<String> {
    #[expect(
        clippy::expect_used,
        reason = "the fixed regex recognizes rg missing-path and Windows invalid-name errors"
    )]
    static PATH_ERROR: LazyLock<regex_lite::Regex> = LazyLock::new(|| {
        regex_lite::Regex::new(r"^rg: (.+?): [^\r\n]*\(os error ([23]|123)\)\r?$")
            .expect("valid rg path-error regex")
    });
    let mut reported = Vec::<&str>::new();
    let mut seen = HashSet::new();
    let mut wildcards = Vec::<&str>::new();
    let mut lines = output.lines();
    // Check between lines so even a long stretch without a match can be cancelled.
    // Collect both error kinds before directory probes can use up the shared budget.
    while budget.has_capacity() {
        let Some(line) = lines.next() else { break };
        if !line.starts_with("rg: ") {
            continue;
        }
        if budget.check().is_err() {
            break;
        }
        let Some(capture) = PATH_ERROR.captures(line) else {
            continue;
        };
        let path = capture.get(1).map_or("", |path| path.as_str()).trim();
        if capture.get(2).is_some_and(|code| code.as_str() == "123") {
            // Windows reports a literal wildcard path as an invalid name.
            if wildcards.len() < MAX_MISSING_PATH_NOTES
                && path.contains(['*', '?'])
                && !wildcards.contains(&path)
            {
                wildcards.push(path);
            }
        } else if !path.is_empty() && seen.insert(path) {
            reported.push(path);
        }
    }
    let mut notes = Vec::new();
    for reported in reported {
        if budget.check().is_err() {
            break;
        }
        let missing = cwd.join(reported);
        // A script can search from another directory; never contradict it.
        if missing.exists() {
            continue;
        }
        let suggestions = nearest_existing_paths_with_budget(&missing, cwd, budget);
        if suggestions.is_empty() {
            continue;
        }
        let suggestions = suggestions
            .iter()
            .map(|path| format!("`{}`", display_suggestion(path, cwd)))
            .collect::<Vec<_>>()
            .join(", ");
        notes.push(format!("`{reported}` -> {suggestions}"));
        if notes.len() == MAX_MISSING_PATH_NOTES {
            break;
        }
    }
    let missing_hint = (!notes.is_empty()).then(|| {
        format!(
            "Hint: `rg` could not open these search paths; possible existing paths (not verified replacements) are {}. The other paths still ran, and a path error is not evidence of no matches.",
            notes.join("; ")
        )
    });
    let wildcard_hint = (!wildcards.is_empty()).then(|| {
        format!(
            "Hint: `rg` does not expand wildcard path operands, and PowerShell or cmd leave them literal for a native command, so {} reached it as a literal path (os error 123). Search the parent directory and pass the wildcard through `--glob`, for example `rg PATTERN src --glob \"gate*\"`. The other paths still ran, and a path error is not evidence of no matches.",
            wildcards.iter().map(|path| format!("`{path}`")).collect::<Vec<_>>().join(", ")
        )
    });
    match (missing_hint, wildcard_hint) {
        (Some(missing), Some(wildcard)) => Some(format!("{missing}\n{wildcard}")),
        (missing, wildcard) => missing.or(wildcard),
    }
}

/// Search below the deepest existing ancestor, climbing at most two levels and
/// never above the working directory for a path requested inside it.
pub fn nearest_existing_paths(missing: &Path, cwd: &Path) -> Vec<PathBuf> {
    nearest_existing_paths_with_budget(
        missing,
        cwd,
        &mut suggestion_budget(CancellationToken::new()),
    )
}

fn suggestion_budget(cancellation: CancellationToken) -> SearchDiagnosticBudget {
    SearchDiagnosticBudget {
        remaining: MAX_SUGGESTION_ENTRIES,
        deadline: Instant::now() + Duration::from_millis(25),
        cancellation,
    }
}

fn nearest_existing_paths_with_budget(
    missing: &Path,
    cwd: &Path,
    budget: &mut SearchDiagnosticBudget,
) -> Vec<PathBuf> {
    let Some(name) = missing
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return Vec::new();
    };
    let stem = Path::new(&name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&name)
        .to_string();
    let mut base = missing.parent();
    while let Some(directory) = base.filter(|directory| !directory.is_dir()) {
        if budget.check().is_err() {
            return Vec::new();
        }
        base = directory.parent();
    }
    let within_cwd = missing.starts_with(cwd);
    let mut climbs = 0;
    let mut completed_subtrees = [None; MAX_SUGGESTION_CLIMBS];
    while let Some(directory) = base {
        if budget.check().is_err() {
            break;
        }
        let SuggestionScan {
            mut candidates,
            complete,
        } = suggestion_candidates(directory, &name, &stem, &completed_subtrees, budget);
        if !candidates.is_empty() {
            candidates.sort();
            return candidates
                .into_iter()
                .take(MAX_PATH_SUGGESTIONS)
                .map(|(_, _, _, path)| path)
                .collect();
        }
        if climbs == MAX_SUGGESTION_CLIMBS || (within_cwd && directory == cwd) {
            break;
        }
        if complete {
            // A later climb has less depth below this root. Its parent still
            // scores the root entry before considering whether to descend.
            completed_subtrees[climbs] = Some(directory);
        }
        climbs += 1;
        base = directory.parent();
    }
    Vec::new()
}

struct SuggestionScan {
    candidates: Vec<(std::cmp::Reverse<u8>, usize, usize, PathBuf)>,
    complete: bool,
}

/// Breadth-first so a bounded walk covers the nearest levels first; ranked by
/// match strength, then depth, then name length.
fn suggestion_candidates(
    base: &Path,
    name: &str,
    stem: &str,
    completed_subtrees: &[Option<&Path>],
    budget: &mut SearchDiagnosticBudget,
) -> SuggestionScan {
    let mut candidates = Vec::new();
    let mut complete = true;
    let mut pending = std::collections::VecDeque::from([(base.to_path_buf(), 1)]);
    'walk: while let Some((directory, depth)) = pending.pop_front() {
        // Use exact path equality, not case folding: Windows directories may
        // be case-sensitive, and an alias is not proof of an earlier scan.
        if completed_subtrees.contains(&Some(directory.as_path())) {
            continue;
        }
        if budget.check().is_err() {
            complete = false;
            break;
        }
        let Ok(mut entries) = std::fs::read_dir(&directory) else {
            complete = false;
            continue;
        };
        // Charge before advancing the iterator. Sorting an unbounded read_dir
        // first defeats the advisory budget on very large directories.
        loop {
            if budget.check().is_err() {
                complete = false;
                break 'walk;
            }
            let Some(entry) = entries.next() else {
                break;
            };
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let Some(entry_name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
                continue;
            };
            let is_dir = match entry.file_type() {
                Ok(kind) => kind.is_dir(),
                Err(_) => {
                    complete = false;
                    false
                }
            };
            if let Some(score) = suggestion_score(&entry_name, is_dir, name, stem) {
                candidates.push((
                    std::cmp::Reverse(score),
                    depth,
                    entry_name.len(),
                    entry.path(),
                ));
            }
            if is_dir
                && depth < MAX_SUGGESTION_DEPTH
                && !matches!(entry_name.as_str(), ".git" | "target" | "node_modules")
            {
                pending.push_back((entry.path(), depth + 1));
            }
        }
    }
    SuggestionScan {
        candidates,
        complete,
    }
}

/// Exact names first, then the same stem (`code_mode.rs` -> `code_mode/`),
/// then a boundary-delimited prefix or suffix (`spec` -> `spec_plan`,
/// `report` -> `implementation-report`).
fn suggestion_score(candidate: &str, is_dir: bool, name: &str, stem: &str) -> Option<u8> {
    if candidate == name {
        return Some(3);
    }
    let candidate_stem = if is_dir {
        candidate
    } else {
        Path::new(candidate)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(candidate)
    };
    if candidate_stem == stem {
        return Some(2);
    }
    let extends = |longer: &str, shorter: &str| {
        shorter.len() >= 3
            && longer
                .strip_prefix(shorter)
                .is_some_and(|rest| rest.starts_with(['_', '-', '.']))
    };
    let ends_with = |longer: &str, shorter: &str| {
        shorter.len() >= 3
            && longer
                .strip_suffix(shorter)
                .is_some_and(|rest| rest.ends_with(['_', '-', '.']))
    };
    (extends(candidate_stem, stem) || extends(stem, candidate_stem)
        || ends_with(candidate_stem, stem) || ends_with(stem, candidate_stem)).then_some(1)
}

pub(super) fn display_suggestion(path: &Path, cwd: &Path) -> String {
    let mut display = path.strip_prefix(cwd).map_or_else(
        |_| path.display().to_string(),
        |relative| relative.to_string_lossy().replace('\\', "/"),
    );
    if path.is_dir() {
        display.push('/');
    }
    display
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
    /// The `--` that ended option parsing; a later `--` is an operand.
    separator_index: Option<usize>,
}

impl<'a> RgArgumentRoles<'a> {
    fn unresolved_file_inputs(&self, argv: &[String]) -> Vec<&'static str> {
        let mut unresolved = Vec::new();
        for (present, reason) in [
            (self.uses_stdin, "stdin"),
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

    fn option(&mut self, flag: &str, value: Option<&'a str>) {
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
                if value == Some("-") {
                    self.uses_stdin = true;
                } else {
                    self.input_files.extend(value);
                }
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
            "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-T" | "--type-not"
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
        roles.uses_stdin |= !roles.files_mode && roles.path_indices.is_empty();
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

#[cfg(test)]
pub(crate) mod audit_command_tests {
    use super::*;

    /// Isolated directories; never follow a pre-existing name as a fixture.
    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            loop {
                let order = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let candidate = std::env::temp_dir().join(format!("command-audit-{}-{order}", std::process::id()));
                match std::fs::create_dir(&candidate) {
                    Ok(()) => return Self(candidate),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create disposable fixture: {error}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn missing_path_climb_skips_only_an_exhaustively_scanned_empty_subtree() {
        let fixture = TempDir::new();
        let outer = fixture.0.join("outer");
        let inner = outer.join("inner");
        std::fs::create_dir_all(&inner).expect("fixture directory");
        for i in 0..16 {
            std::fs::write(inner.join(format!("unrelated-{i}.txt")), []).expect("fixture file");
        }
        let requested = inner.join("requested_symbol.rs");
        let sibling = outer.join("requested_symbol.rs");
        std::fs::write(&sibling, []).expect("fixture sibling");
        let budget = || SearchDiagnosticBudget {
            remaining: 128,
            deadline: Instant::now() + std::time::Duration::from_secs(5),
            cancellation: CancellationToken::new(),
        };
        let mut climbed = budget();
        assert_eq!(
            nearest_existing_paths_with_budget(&requested, &fixture.0, &mut climbed),
            [sibling]
        );
        assert!(128 - climbed.remaining <= 30, "rescanned the 16-entry subtree");

        std::fs::write(&requested, []).expect("nearer candidate");
        let mut near = budget();
        assert_eq!(
            nearest_existing_paths_with_budget(&requested, &fixture.0, &mut near),
            [requested.clone()]
        );
        let mut canceled = budget();
        canceled.cancellation.cancel();
        assert!(nearest_existing_paths_with_budget(&requested, &fixture.0, &mut canceled).is_empty());
    }

    #[test]
    fn incomplete_or_differently_spelled_subtree_is_not_reused() {
        let fixture = TempDir::new();
        let lower = fixture.0.join("inner");
        let upper = fixture.0.join("INNER");
        let expected = lower.join("needle.rs");
        std::fs::create_dir(&lower).expect("fixture directory");
        std::fs::write(&expected, []).expect("fixture file");
        let budget = || SearchDiagnosticBudget {
            remaining: 128,
            deadline: Instant::now() + Duration::from_secs(5),
            cancellation: CancellationToken::new(),
        };
        let candidates = suggestion_candidates(
            &fixture.0, "needle.rs", "needle", &[Some(&upper)], &mut budget(),
        );
        assert!(candidates.complete);
        assert_eq!(candidates.candidates[0].3, expected);

        let incomplete = suggestion_candidates(
            &fixture.0.join("missing"), "needle.rs", "needle", &[], &mut budget(),
        );
        assert!(!incomplete.complete);
        assert!(incomplete.candidates.is_empty());

        let mut spent = budget();
        spent.remaining = 1;
        let interrupted = suggestion_candidates(&fixture.0, "needle.rs", "needle", &[], &mut spent);
        assert!(!interrupted.complete);
        assert!(interrupted.candidates.is_empty());
    }
}
