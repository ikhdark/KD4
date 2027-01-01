//! Bounded missing-path diagnostics shared by search, reads and directory listings.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

use super::MAX_SUGGESTION_ENTRIES;
use super::RG_PATH_ERROR_NOTE;
use super::follow_up::LeftOut;
use super::SearchDiagnosticBudget;
use super::reexports;
use super::rust_module_path;
use super::suggestion_budget;

const MAX_MISSING_PATH_NOTES: usize = 3;

const MAX_PATH_SUGGESTIONS: usize = 3;

const MAX_SUGGESTION_DEPTH: usize = 3;
const MAX_SUGGESTION_CLIMBS: usize = 2;

/// The paths that rg said it could not open.
#[derive(Default)]
pub struct RgPathErrors {
    /// Each with the existing paths like it.
    missing: Vec<(String, Vec<String>)>,
    wildcards: Vec<String>,
}

impl RgPathErrors {
    pub(super) fn only_suggestion(&self, requested: &str) -> Option<&str> {
        let (_, found) = self.missing.iter().find(|(path, _)| path == requested)?;
        match found.as_slice() {
            [only] => Some(only),
            _ => None,
        }
    }

    /// The paths of this search have been searched, so that no advice is needed for them.
    pub fn settle(&mut self, left_out: &LeftOut) {
        match left_out {
            LeftOut::Moved { requested, .. } => self.missing.retain(|(path, _)| path != requested),
            LeftOut::Wildcard(wildcard) => self.wildcards.retain(|path| path != wildcard),
            LeftOut::Hidden(_) => {}
        }
    }

    pub fn advisory(&self) -> Option<String> {
        let path_hint = |detail: std::fmt::Arguments<'_>| {
            format!("Hint: {detail} The other paths still ran, and {RG_PATH_ERROR_NOTE}")
        };
        let missing_hint = (!self.missing.is_empty()).then(|| {
            let notes = self.missing.iter().map(|(requested, found)| {
                let found = found.iter().map(|path| format!("`{path}`")).collect::<Vec<_>>().join(", ");
                format!("`{requested}` -> {found}")
            }).collect::<Vec<_>>();
            path_hint(format_args!(
                "`rg` could not open these search paths; possible existing paths (not verified replacements) are {}.",
                notes.join("; ")
            ))
        });
        let wildcard_hint = (!self.wildcards.is_empty()).then(|| {
            path_hint(format_args!(
                "`rg` does not expand wildcard path operands, so {} reached it as a literal path (os error 123). Search the parent directory and pass the wildcard through `--glob`, for example `rg PATTERN src --glob \"gate*\"`.",
                self.wildcards.iter().map(|path| format!("`{path}`")).collect::<Vec<_>>().join(", ")
            ))
        });
        match (missing_hint, wildcard_hint) {
            (Some(missing), Some(wildcard)) => Some(format!("{missing}\n{wildcard}")),
            (missing, wildcard) => missing.or(wildcard),
        }
    }
}

pub fn rg_path_errors(output: &str, cwd: &Path, cancellation: CancellationToken) -> RgPathErrors {
    let budget = &mut suggestion_budget(cancellation);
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
                && codex_utils_absolute_path::has_path_wildcards(path)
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
        let suggestions = suggestions.iter().map(|path| display_suggestion(path, cwd)).collect::<Vec<_>>();
        notes.push((reported.to_owned(), suggestions));
        if notes.len() == MAX_MISSING_PATH_NOTES {
            break;
        }
    }
    RgPathErrors { missing: notes, wildcards: wildcards.into_iter().map(str::to_owned).collect() }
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

fn add_module_files(module: &Path, files: &mut Vec<PathBuf>, budget: &mut SearchDiagnosticBudget) {
    let flat = module.with_extension("rs");
    if budget.metadata(&flat).is_some_and(|m| m.is_file()) {
        files.push(flat);
    }
    let nested = module.join("mod.rs");
    if budget.metadata(module).is_some_and(|m| m.is_dir())
        && budget.metadata(&nested).is_some_and(|m| m.is_file())
    {
        files.push(nested);
    }
}

/// A split crate can retain the same src-relative module path. Only consider
/// related sibling names when the missing subtree starts immediately under
/// src, so the siblings' parent lies within the normal two-climb limit.
fn sibling_module_files(
    src: &Path,
    cwd: &Path,
    module: &Path,
    budget: &mut SearchDiagnosticBudget,
) -> Option<Vec<PathBuf>> {
    let package = src.parent()?;
    let siblings = package.parent()?;
    if src.file_name()? != "src" || (src.starts_with(cwd) && !siblings.starts_with(cwd)) {
        return None;
    }
    let relative = module.strip_prefix(src).ok()?;
    if relative.components().count() >= MAX_SUGGESTION_DEPTH
        || !relative.iter().all(|part| part.to_str().is_some_and(|name| {
            !matches!(name, "target" | "node_modules")
                && name.chars().all(|c| c == '_' || c.is_alphanumeric())
        }))
    {
        return None;
    }
    let owner = package.file_name()?.to_str()?;
    let leaf = relative.file_name()?.to_str()?;
    if !budget.metadata(&package.join("Cargo.toml"))?.is_file() {
        return None;
    }
    let mut files = Vec::new();
    budget.check().ok()?;
    let mut entries = std::fs::read_dir(siblings).ok()?;
    // Leave room for the normal fallback walk in large workspaces.
    for _ in 0..MAX_SUGGESTION_ENTRIES / 8 {
        if budget.check().is_err() {
            break;
        }
        let Some(entry) = entries.next() else { break };
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == owner
            || matches!(name, ".git" | "target" | "node_modules")
            || (suggestion_score(name, true, owner, owner).is_none()
                && suggestion_score(name, true, leaf, leaf).is_none())
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let mut directory = entry.path();
        if !budget.metadata(&directory.join("Cargo.toml")).is_some_and(|m| m.is_file()) {
            continue;
        }
        let mut parents = Path::new("src").iter().chain(relative.parent()?.iter());
        if !parents.all(|part| {
            directory.push(part);
            budget.metadata(&directory).is_some_and(|m| m.is_dir())
        }) {
            continue;
        }
        let module = directory.join(leaf);
        add_module_files(&module, &mut files, budget);
    }
    Some(files)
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
    let module = rust_module_path(missing);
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
        } = suggestion_candidates(
            directory, &name, &stem, module.as_deref(), &completed_subtrees, budget,
        );
        // An explicit export can beat same-named files in unrelated
        // submodules. Keep a local module and the existing fallback hints.
        if climbs == 0
            && directory.file_name().is_some_and(|part| part == "src")
            && !candidates.iter().any(|(score, ..)| score.0 == 6)
            && let Some(request) = module
                .as_deref()
                .or_else(|| missing.extension().is_none().then_some(missing))
            && request.parent() == Some(directory)
            && let Some(wanted) = request.file_name().and_then(|name| name.to_str())
            && let Some(target) = reexports::module(directory, cwd, wanted, budget)
        {
            let mut files = Vec::new();
            add_module_files(&target, &mut files, budget);
            candidates.extend(files.into_iter().map(|file| (std::cmp::Reverse(5), 0, 0, file)));
        }
        if climbs == 0
            && let Some(module) = module.as_deref()
        {
            // An existing foo/ can contain children even when foo.rs owns it.
            // The initial walk inside foo/ cannot see its sibling foo.rs.
            if directory == module && directory != cwd {
                let flat = module.with_extension("rs");
                if budget.metadata(&flat).is_some_and(|m| m.is_file()) {
                    candidates.push((std::cmp::Reverse(6), 0, 0, flat));
                }
            } else if missing.parent() != Some(directory)
                && !candidates.iter().any(|(score, ..)| score.0 >= 4)
                && let Some(files) = sibling_module_files(directory, cwd, module, budget)
            {
                candidates.extend(files.into_iter().map(|file| (std::cmp::Reverse(5), 0, 0, file)));
            }
        }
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
    module: Option<&Path>,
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
            let kind = entry.file_type().ok();
            complete &= kind.is_some();
            let is_dir = kind.is_some_and(|kind| kind.is_dir());
            // A bare mod.rs is a weak match. Rank the logical module name
            // ahead of unrelated modules and same-stem directories.
            let module_score = module.and_then(|wanted| {
                if !entry_name.ends_with(".rs") || !kind.is_some_and(|kind| kind.is_file()) {
                    return None;
                }
                let candidate = rust_module_path(&entry.path())?;
                if candidate == wanted {
                    Some(6)
                } else {
                    (candidate.file_name() == wanted.file_name()).then_some(4)
                }
            });
            if let Some(score) = module_score.or_else(|| suggestion_score(&entry_name, is_dir, name, stem))
            {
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
