//! Owns which files a script loads, followed through the modules that its text names.

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::Script;
use codex_shell_command::launch::ScriptCode;
use codex_shell_command::launch::ScriptLanguage;
use codex_shell_command::launch::ScriptLoads;
use codex_shell_command::launch::script_loads;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use super::names;
use super::names::has_ending;
use super::packages::entry;
use super::packages::is_installed;
use super::packages::linked;

const MAX_FILES: usize = 400;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const MAX_TEXT_BYTES: usize = 256 * 1024;
const JAVASCRIPT: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "tsx", "jsx", "vue", "svelte"];
const PAGES: &[&str] = &["html", "htm"];
const BUILD_NAMES: &[&str] = &["build", "compile", "publish"];
/// Code that waits for requests.
const SERVERS: &[&str] = &[
    "createServer", ".listen(", "Deno.serve", "Bun.serve", "HTTPServer", "TCPServer", "serve_forever", "app.run(",
    "uvicorn.run",
];

/// What a script runs, as far as its text and that of its modules tell.
#[derive(Default)]
pub(super) struct Loaded {
    pub(super) entry: Option<PathBuf>,
    pub(super) files: BTreeSet<PathBuf>,
    /// Where the path of a computed import starts, not the whole of every linked package.
    pub(super) folders: BTreeSet<PathBuf>,
    /// It loads more than was followed.
    pub(super) is_partial: bool,
    pub(super) serves: bool,
    pub(super) requests: bool,
    pub(super) browser: bool,
    /// It can load code which its text does not name.
    pub(super) loads_unnamed: bool,
    /// Its imports are only inspected, not exercised.
    pub(super) is_only_loaded: bool,
    pub(super) only_defines: bool,
    pub(super) tool: Option<CommandClass>,
    pub(super) text: String,
}

impl Loaded {
    pub(super) fn from_file(file: PathBuf) -> Self {
        let file = std::path::absolute(&file).unwrap_or(file);
        let language = if has_ending(&file, PAGES) {
            ScriptLanguage::JavaScript
        } else if let Some(language) = [ScriptLanguage::JavaScript, ScriptLanguage::Python]
            .into_iter()
            .find(|language| is_code(*language, &file))
        {
            language
        } else {
            return Self { entry: Some(file.clone()), files: BTreeSet::from([file]), ..Self::default() };
        };
        let folder = file.parent().unwrap_or(Path::new(""));
        let name = file.to_string_lossy();
        let code = ScriptCode::File(&name);
        Self::by(Script { language, code }, folder)
    }

    pub(super) fn is_named_like_a_build(&self) -> bool {
        let name = self.entry.as_deref().and_then(Path::file_stem).unwrap_or_default().to_string_lossy();
        let name = name.to_ascii_lowercase();
        BUILD_NAMES.iter().any(|word| name.contains(word))
    }

    pub(super) fn by(script: Script<'_>, directory: &Path) -> Self {
        let language = script.language;
        let mut loaded = Self::default();
        // The flag distinguishes a bare import for side effects from a call into a module.
        let mut pending = Vec::new();
        match script.code {
            ScriptCode::Inline(source) => {
                let loads = script_loads(language, source);
                loaded.follow(language, source, loads, directory, directory, true, &mut pending);
            }
            ScriptCode::File(name) => {
                loaded.entry = resolved(language, &directory.join(name));
                if let Some(file) = loaded.entry.as_ref().filter(|file| !is_installed(file)) {
                    pending.push((file.clone(), false));
                }
            }
            ScriptCode::Module(name) => {
                let mut files = python_module(name, directory, directory).unwrap_or_default();
                // A namespace package can have __main__.py without an __init__.py.
                if let Some(main) = python_module(&format!("{name}.__main__"), directory, directory)
                    .and_then(|mut files| files.pop())
                    .filter(|file| file.ends_with("__main__.py"))
                {
                    files.push(main);
                }
                loaded.entry = files.last().cloned();
                pending.extend(files.into_iter().map(|file| (file, false)));
            }
        }
        let mut seen = BTreeSet::new();
        while let Some((file, for_effect)) = pending.pop() {
            if loaded.files.contains(&file) || !seen.insert((file.clone(), for_effect)) {
                continue;
            }
            if seen.len() > MAX_FILES {
                loaded.is_partial = true;
                break;
            }
            let is_entry = loaded.entry.as_ref() == Some(&file);
            let folder = file.parent().unwrap_or(directory);
            if is_entry && has_ending(&file, PAGES) {
                if let Some(page) = read(&file) {
                    loaded.page(&page, folder, &mut pending);
                }
            } else if is_code(language, &file) && let Some(source) = read(&file) {
                let loads = script_loads(language, &source);
                if for_effect && declares_only(&loads) {
                    continue;
                }
                loaded.follow(language, &source, loads, folder, directory, is_entry, &mut pending);
            } else if has_ending(&file, &["json"]) && let Some(data) = read(&file) {
                // An open loader may take its module name from a configuration file.
                loaded.remember(&data);
            }
            loaded.files.insert(file);
        }
        loaded
    }

    /// For a language whose imports nobody reads: the files of its kind around the entry file that a
    /// loaded one names.
    pub(super) fn by_names(entry: PathBuf) -> Self {
        let kind = entry.extension().map(ToOwned::to_owned);
        let folder = entry.parent().map(Path::to_path_buf).unwrap_or_default();
        let around = [Some(folder.as_path()), folder.parent()].into_iter().flatten();
        let mut others = Vec::new();
        for folder in around.flat_map(|folder| [folder.to_path_buf(), folder.join("lib"), folder.join("src")]) {
            let entries = folder.read_dir().into_iter().flatten().flatten().map(|entry| entry.path());
            others.extend(entries.filter(|file| file.extension() == kind.as_deref() && file.is_file()).take(MAX_FILES));
        }
        let mut loaded = Self { entry: Some(entry.clone()), ..Self::default() };
        let mut pending = vec![entry];
        while let Some(file) = pending.pop() {
            if !loaded.files.insert(file.clone()) || loaded.files.len() > MAX_FILES {
                continue;
            }
            let source = read(&file).unwrap_or_default();
            loaded.serves |= SERVERS.iter().any(|server| source.contains(server));
            let words = source.split(|char: char| !char.is_alphanumeric() && char != '_').collect::<BTreeSet<_>>();
            let is_named = |file: &&PathBuf| file.file_stem().is_some_and(|stem| words.contains(&*stem.to_string_lossy()));
            pending.extend(others.iter().filter(is_named).cloned());
        }
        loaded
    }

    fn remember(&mut self, source: &str) {
        if self.text.len() + source.len() <= MAX_TEXT_BYTES {
            self.text.push_str(source);
            self.text.push('\n');
        }
    }

    fn follow(
        &mut self,
        language: ScriptLanguage,
        source: &str,
        loads: ScriptLoads,
        folder: &Path,
        directory: &Path,
        is_entry: bool,
        pending: &mut Vec<(PathBuf, bool)>,
    ) {
        let serves = SERVERS.iter().any(|server| source.contains(server));
        self.serves |= serves;
        self.requests |= loads.connects && !serves;
        self.browser |= loads.browser;
        self.loads_unnamed |= loads.loads_unnamed;
        if is_entry {
            self.is_only_loaded = declares_only(&loads)
                || if self.entry.is_some() { loads.uses_none } else { loads.only_loads };
            self.only_defines = loads.only_defines;
            self.tool = loads.tool;
        }
        self.remember(source);
        if self.is_only_loaded {
            return;
        }
        let folders = loads.folders.iter().filter_map(|name| std::path::absolute(folder.join(name)).ok());
        self.folders.extend(folders.filter(|path| path.is_dir() && !is_installed(path)));
        let mut add = |path| pending.push((path, loads.only_imports));
        if loads.loads_unnamed {
            for file in names::configs(source, &[folder.to_path_buf(), directory.to_path_buf()]) {
                add(file);
            }
        }
        for path in &loads.paths {
            if let Some(file) = local_file(language, folder, path) {
                add(file);
            }
        }
        let places = match language {
            ScriptLanguage::Python => python_places(source, folder, directory),
            ScriptLanguage::JavaScript => Vec::new(),
        };
        for name in &loads.names {
            match language {
                ScriptLanguage::JavaScript => {
                    let file = match linked(name, folder) {
                        Some(package) => entry(name, &package).and_then(|path| resolved(language, &path)),
                        None => aliased(name, folder),
                    };
                    if let Some(file) = file.filter(|file| !is_installed(file)) {
                        add(file);
                    }
                }
                ScriptLanguage::Python => {
                    let named = python_module(name, folder, directory).or_else(|| {
                        places.iter().find_map(|place| python_module(name, place, place))
                    });
                    for file in named.unwrap_or_default() {
                        add(file);
                    }
                }
            }
        }
    }

    /// A browser executes script tags, not arbitrary file names in the page.
    fn page(&mut self, page: &str, folder: &Path, pending: &mut Vec<(PathBuf, bool)>) {
        let lower = page.to_ascii_lowercase();
        let mut remaining = lower.as_str();
        let language = ScriptLanguage::JavaScript;
        while let Some((_, tag)) = remaining.split_once('<') {
            if let Some(comment) = tag.strip_prefix("!--") {
                remaining = comment.split_once("-->").map_or("", |(_, rest)| rest);
                continue;
            }
            remaining = tag;
            let Some(attributes) = tag.strip_prefix("script").filter(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace)) else {
                continue;
            };
            let Some((attributes, body)) = attributes.split_once('>') else { break };
            let Some((script, after)) = body.split_once("</script") else { break };
            remaining = after;
            let offset = page.len() - body.len() - 1 - attributes.len();
            let (src, kind) = script_attributes(&page[offset..offset + attributes.len()]);
            if !matches!(kind.to_ascii_lowercase().as_str(), "" | "module" | "text/javascript" | "application/javascript" | "text/ecmascript" | "application/ecmascript") {
                continue;
            }
            if let Some(src) = src {
                if let Some(file) = local_file(language, folder, src) {
                    pending.push((file, false));
                }
            } else {
                let offset = page.len() - body.len();
                let source = &page[offset..offset + script.len()];
                self.follow(language, source, script_loads(language, source), folder, folder, false, pending);
            }
        }
    }
}

/// Attributes may be unquoted or have whitespace on either side of the equals sign.
fn script_attributes(mut text: &str) -> (Option<&str>, &str) {
    let (mut src, mut kind) = (None, "");
    while !text.trim_start().is_empty() {
        text = text.trim_start();
        let end = text.find(|ch: char| ch == '=' || ch.is_whitespace()).unwrap_or(text.len());
        let name = &text[..end];
        text = text[end..].trim_start();
        let Some(value) = text.strip_prefix('=') else { continue };
        let value = value.trim_start();
        let (value, rest) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split_once(quote).unwrap_or(("", "")),
            _ => value.split_once(char::is_whitespace).unwrap_or((value, "")),
        };
        text = rest;
        if name.eq_ignore_ascii_case("src") {
            src = Some(value.trim());
        } else if name.eq_ignore_ascii_case("type") {
            kind = value.trim();
        }
    }
    (src, kind)
}

/// An otherwise empty module can still start another script via a bare import.
fn declares_only(loads: &ScriptLoads) -> bool {
    loads.only_defines && (!loads.only_imports || loads.uses_none)
}
fn local_file(language: ScriptLanguage, folder: &Path, name: &str) -> Option<PathBuf> {
    let name = name.strip_prefix("file:///").unwrap_or(name);
    let name = name.split(['?', '#']).next()?;
    if name.is_empty() || name.starts_with("//") || name.contains("://") {
        return None;
    }
    resolved(language, &folder.join(name.replace("%20", " "))).filter(|file| !is_installed(file))
}

/// The folders that a Python script adds to its search path, from its own folder or the one that it
/// was started in.
fn python_places(source: &str, folder: &Path, directory: &Path) -> Vec<PathBuf> {
    let lines = source.lines().filter(|line| line.contains("sys.path") || line.contains("addsitedir"));
    let words = lines.flat_map(|line| ['"', '\''].into_iter().flat_map(|quote| line.split(quote).skip(1).step_by(2)));
    let words = words.filter(|word| !word.is_empty()).collect::<BTreeSet<_>>();
    let bases = [Some(directory), Some(folder), folder.parent(), folder.parent().and_then(Path::parent)];
    let places = words.iter().flat_map(|word| bases.iter().flatten().map(move |base| base.join(word)));
    places.filter(|place| place.is_dir()).collect()
}

fn read(file: &Path) -> Option<String> {
    let size = file.metadata().ok()?.len();
    (size <= MAX_FILE_BYTES).then(|| std::fs::read_to_string(file).ok()).flatten()
}

fn is_code(language: ScriptLanguage, file: &Path) -> bool {
    match language {
        ScriptLanguage::JavaScript => has_ending(file, JAVASCRIPT),
        ScriptLanguage::Python => has_ending(file, &["py", "pyw"]),
    }
}

/// The file that a module name means. JavaScript leaves out extensions and index files, and
/// TypeScript names the file that it compiles to.
fn resolved(language: ScriptLanguage, path: &Path) -> Option<PathBuf> {
    // `src/./math.js` and `src/math.js` are one file.
    let path = &std::path::absolute(path).ok()?;
    if path.is_file() {
        return Some(path.clone());
    }
    if language == ScriptLanguage::Python {
        return None;
    }
    let source = match path.extension().and_then(|extension| extension.to_str()) {
        Some("js") => &["ts", "tsx"][..],
        Some("mjs") => &["mts"],
        Some("cjs") => &["cts"],
        _ => &[],
    };
    let with_extension = |base: &Path| {
        let base = base.as_os_str().to_owned();
        JAVASCRIPT.iter().chain(&["json"]).map(move |extension| {
            let mut name = base.clone();
            name.push(".");
            name.push(extension);
            PathBuf::from(name)
        })
    };
    let candidates = source.iter().map(|extension| path.with_extension(extension));
    candidates.chain(with_extension(path)).chain(with_extension(&path.join("index"))).find(|path| path.is_file())
}

/// The file behind a name such as `@/lib/map`, which bundlers resolve from the project's root.
fn aliased(name: &str, folder: &Path) -> Option<PathBuf> {
    let rest = ["@/", "~/", "$lib/", "#"].iter().find_map(|alias| name.strip_prefix(alias))?;
    let root = super::packages::home(folder)?;
    let bases = ["", "src", "app", "src/lib", "lib"];
    bases.iter().find_map(|base| resolved(ScriptLanguage::JavaScript, &root.join(base).join(rest)))
}

/// The files of a module of the project, with those of the packages around it.
fn python_module(name: &str, folder: &Path, directory: &Path) -> Option<Vec<PathBuf>> {
    let dots = name.len() - name.trim_start_matches('.').len();
    let bases = match dots.checked_sub(1) {
        Some(up) => vec![folder.ancestors().nth(up)?.to_path_buf()],
        None => vec![folder.to_path_buf(), directory.to_path_buf(), directory.join("src")],
    };
    bases.into_iter().find_map(|base| {
        let mut files = Vec::new();
        let mut path = base;
        for part in name[dots..].split('.').filter(|part| !part.is_empty()) {
            path.push(part);
            if let Some(file) = [path.join("__init__.py"), path.with_extension("py")].into_iter().find(|file| file.is_file()) {
                files.push(file);
            }
        }
        (!files.is_empty()).then_some(files)
    })
}
