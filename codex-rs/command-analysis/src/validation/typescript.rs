//! Named TypeScript repair inputs, never a success or execution proof.
//! Discovery runs only under the caller's local native-read permission.
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use codex_shell_command::validation::{TypeScriptArgument, typescript_arguments, typescript_config, typescript_imports};
use codex_utils_absolute_path::AbsolutePathBuf;
use glob::{MatchOptions, Pattern};
use serde_json::Value;

use super::CompilationInputSpec;

#[derive(Default)]
pub struct TypeScriptOptions {
    project: bool,
    vue: bool,
    allow_js: Option<bool>,
    no_resolve: Option<bool>,
}

fn supported(path: &Path, allow_js: bool, vue: bool) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else { return false; };
    match ext.to_ascii_lowercase().as_str() {
        "ts" | "tsx" | "mts" | "cts" => true,
        "js" | "jsx" | "mjs" | "cjs" => allow_js,
        "vue" => vue,
        _ => false,
    }
}

fn literal(path: &str) -> bool {
    !path.is_empty() && !path.contains("://") && !path.contains(['*', '?', '[', ']', '$', '\x60'])
}

fn resolve(base: &Path, path: impl AsRef<Path>) -> Option<PathBuf> {
    AbsolutePathBuf::try_resolve_literal_path_against_base(path, base).ok().map(|p| p.to_path_buf())
}

impl TypeScriptOptions {
    pub(super) fn parse(args: &[String], vue: bool) -> Option<CompilationInputSpec> {
        use TypeScriptArgument::*;
        let mut options = Self { vue, ..Self::default() };
        let mut paths = Vec::new();
        let mut ignore_config = false;
        for arg in typescript_arguments(args) {
            match arg {
                Source(path) if !options.project && literal(path) && supported(Path::new(path), true, true) =>
                    paths.push(PathBuf::from(path)),
                Project(path) if paths.is_empty() && literal(path) => {
                    options.project = true;
                    let path = PathBuf::from(path);
                    paths.push(if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("jsonc")) {
                        path
                    } else { path.join("tsconfig.json") });
                }
                AllowJs(value) => options.allow_js = Some(value),
                CheckJs(true) if options.allow_js.is_none() => options.allow_js = Some(true),
                CheckJs(_) => {}
                NoResolve(value) => options.no_resolve = Some(value),
                IgnoreConfig(value) => ignore_config = value,
                NoEmit(_) | CompilerOption => {}
                Source(_) | Project(_) | NonCheck | NonExecuting | Unknown => return None,
            }
        }
        options.project |= paths.is_empty();
        if ignore_config && options.project { return None; }
        Some(CompilationInputSpec { paths, typescript: Some(options) })
    }

    pub fn discover(
        self, cwd: &Path, roots: Vec<PathBuf>, mut read: impl FnMut(&Path) -> Option<String>,
    ) -> Option<Vec<PathBuf>> {
        let mut graph = Graph {
            deadline: Instant::now() + Duration::from_secs(10),
            remaining: 16 * 1024 * 1024,
            named: BTreeSet::new(),
            read: &mut read,
        };
        let mut config = Project::default();
        let mut pending = VecDeque::from(roots);
        if self.project {
            let path = if let Some(root) = pending.pop_front() { root } else {
                // tsc without operands searches from the launch cwd upwards.
                let mut selected = None;
                for base in cwd.ancestors() {
                    let path = base.join("tsconfig.json");
                    if path.is_file() { selected = Some(path); break; }
                    graph.observe(path)?;
                }
                let Some(path) = selected else { return Some(graph.paths()); };
                path
            };
            let base = path.parent()?.to_owned();
            if !graph.project(path, &mut config, 0)? { return Some(graph.paths()); }
            if let Some(files) = &config.files { pending.extend(files.iter().cloned()); }
            if config.files.is_none() && config.include.is_none() {
                config.include = Some(vec![(base, Pattern::new("**/*").ok()?)]);
            }
            if let Some(patterns) = &config.include {
                config.enumerate(patterns, self.allow_js.unwrap_or(config.allow_js), self.vue,
                    graph.deadline, &mut pending)?;
            }
        }
        let mut expanded = BTreeSet::new();
        while let Some(path) = pending.pop_front() {
            if let Some(source) = graph.observe(path.clone())?
                && !self.no_resolve.unwrap_or(config.no_resolve)
                && expanded.insert(dunce::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            {
                for reference in codex_shell_command::validation::typescript_references(&source) {
                    if literal(reference) && let Some(target) = resolve(path.parent()?, reference) {
                        pending.push_back(target);
                        if pending.len() > MAX_INPUTS { return None; }
                    }
                }
                for import in typescript_imports(&source) {
                    if !literal(import) || !(import.starts_with("./") || import.starts_with("../")) { continue; }
                    let Some(base) = resolve(path.parent()?, import) else { continue; };
                    for candidate in module_candidates(&base, self.vue) {
                        if candidate.is_file() {
                            pending.push_back(candidate);
                            break;
                        }
                        // A newly created module (or higher priority resolution)
                        // must compare against an observed missing candidate.
                        graph.observe(candidate)?;
                    }
                    if pending.len() > MAX_INPUTS { return None; }
                }
            }
        }
        (Instant::now() < graph.deadline).then(|| graph.paths())
    }
}

const MAX_INPUTS: usize = 16_384;

struct Graph<'a> {
    deadline: Instant,
    remaining: usize,
    named: BTreeSet<PathBuf>,
    read: &'a mut dyn FnMut(&Path) -> Option<String>,
}

impl Graph<'_> {
    fn observe(&mut self, path: PathBuf) -> Option<Option<String>> {
        if Instant::now() >= self.deadline { return None; }
        if !self.named.insert(path.clone()) { return Some(None); }
        if self.named.len() > MAX_INPUTS { return None; }
        self.remaining = self.remaining.checked_sub(path.as_os_str().len())?;
        Some((self.read)(&path))
    }

    fn paths(self) -> Vec<PathBuf> {
        self.named.into_iter().collect()
    }

    fn project(&mut self, path: PathBuf, config: &mut Project, depth: usize) -> Option<bool> {
        if depth > 32 { return None; }
        let root = path.parent()?;
        let Some(text) = self.observe(path.clone())? else { return Some(false); };
        let Some(json) = typescript_config(&text) else { return Some(false); };
        let parents = &json["extends"];
        for parent in parents.as_str().into_iter().chain(strings(parents)) {
            if !parent.starts_with('.') && !Path::new(parent).is_absolute() { continue; }
            let Some(mut path) = resolve(root, parent) else { continue; };
            if !path.is_file() && !parent.ends_with(".json") {
                path.as_mut_os_string().push(".json");
            }
            self.project(path, config, depth + 1)?;
        }
        if json["files"].is_array() {
            config.files = Some(strings(&json["files"]).filter_map(|name| resolve(root, name)).collect());
        }
        if json["include"].is_array() {
            config.include = Some(patterns(root, &json["include"]));
        }
        if json["exclude"].is_array() {
            config.exclude = patterns(root, &json["exclude"]);
        }
        let options = &json["compilerOptions"];
        if let Some(out_dir) = options["outDir"].as_str() { config.output = resolve(root, out_dir); }
        if let Some(value) = options["noResolve"].as_bool() { config.no_resolve = value; }
        if let Some(value) = options["allowJs"].as_bool().or_else(|| options["checkJs"].as_bool()) {
            config.allow_js = value;
        }
        Some(true)
    }
}

#[derive(Default)]
struct Project {
    files: Option<Vec<PathBuf>>,
    include: Option<Vec<(PathBuf, Pattern)>>,
    exclude: Vec<(PathBuf, Pattern)>,
    output: Option<PathBuf>,
    no_resolve: bool,
    allow_js: bool,
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str)
}

// Anchor each wildcard at its literal directory. A narrow include must
// neither scan unrelated subtrees nor miss ./ or ../ relative patterns.
fn patterns(root: &Path, value: &Value) -> Vec<(PathBuf, Pattern)> {
    strings(value).filter_map(|pattern| {
        let mut pattern = pattern.trim_end_matches(['/', '\\']).replace('\\', "/");
        if !pattern.contains(['*', '?']) && Path::new(&pattern).extension().is_none() {
            pattern.push_str("/**/*");
        }
        let prefix = pattern.find(['*', '?']).unwrap_or(pattern.len());
        let offset = pattern[..prefix].rfind('/').map_or(0, |index| index + 1);
        let (directory, pattern) = pattern.split_at(offset);
        let base = if directory.is_empty() { root.to_owned() } else { resolve(root, directory)? };
        Some((base, Pattern::new(pattern).ok()?))
    }).collect()
}

fn matches_path(patterns: &[(PathBuf, Pattern)], path: &Path) -> bool {
    let options = MatchOptions { case_sensitive: false, require_literal_separator: true, require_literal_leading_dot: true };
    patterns.iter().any(|(root, pattern)| path.strip_prefix(root).is_ok_and(|relative|
        pattern.matches_path_with(relative, options)))
}

impl Project {
    fn enumerate(
        &self, patterns: &[(PathBuf, Pattern)], js: bool, vue: bool,
        deadline: Instant, pending: &mut VecDeque<PathBuf>,
    ) -> Option<()> {
        let mut directories = patterns.iter().map(|(root, _)| root.clone()).collect::<BTreeSet<_>>();
        let mut remaining = MAX_INPUTS * 8;
        while let Some(directory) = directories.pop_first() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
            };
            for entry in entries {
                remaining = remaining.checked_sub(1)?;
                if Instant::now() >= deadline { return None; }
                let entry = entry.ok()?;
                let path = entry.path();
                let kind = entry.file_type().ok()?;
                if kind.is_dir() {
                    let name = entry.file_name();
                    let name = name.to_str()?;
                    if name.starts_with('.') || matches!(name, "node_modules" | "bower_components" | "jspm_packages")
                        || self.output.as_ref() == Some(&path)
                        || self.exclude.iter().any(|(root, pattern)| path == *root && pattern.as_str() == "**/*")
                    { continue; }
                    directories.insert(path);
                } else if kind.is_file() && supported(&path, js, vue)
                    && matches_path(patterns, &path) && !matches_path(&self.exclude, &path)
                {
                    if pending.len() >= MAX_INPUTS { return None; }
                    pending.push_back(path);
                }
            }
        }
        Some(())
    }
}

fn module_candidates(path: &Path, vue: bool) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or_default();
    let extensions: &[&str] = match ext {
        "mjs" => &["mts", "d.mts", "mjs"],
        "cjs" => &["cts", "d.cts", "cjs"],
        "js" | "jsx" => &["ts", "tsx", "d.ts", "js", "jsx"],
        _ if supported(path, true, vue) || ext == "json" => return vec![path.to_owned()],
        _ => {
            for base in [path.to_owned(), path.join("index")] {
                for extension in ["ts", "tsx", "d.ts", "js", "jsx"] {
                    let mut candidate = base.clone();
                    candidate.as_mut_os_string().push(format!(".{extension}"));
                    candidates.push(candidate);
                }
            }
            return candidates;
        }
    };
    extensions.iter().map(|ext| path.with_extension(ext)).collect()
}
