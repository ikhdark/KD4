//! Owns which files a text names, such as a command line or the source of a script, and the one
//! name under which two spellings of a file are compared.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use crate::changes::can_run;
use crate::workload::identity::endpoint;

/// Files that a script can run or load as text.
const RUNNABLE: &[&str] = &[
    "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "vue", "svelte", "html", "htm", "py", "pyw", "ps1", "psm1",
    "psd1", "sh", "cmd", "bat", "rb", "php", "lua", "pl",
];
/// A long text names its files early or not at all.
const MAX_WORDS: usize = 4_000;
const MAX_PATH_CHARS: usize = 260;

/// The same for every link and spelling that leads to a file.
pub(super) fn file_key(path: &Path) -> String {
    let real = path.ancestors().find_map(|folder| {
        let real = folder.canonicalize().ok()?;
        match path.strip_prefix(folder) {
            Ok(rest) if !rest.as_os_str().is_empty() => Some(real.join(rest)),
            _ => Some(real),
        }
    });
    endpoint(real.as_deref().unwrap_or(path)).to_string_lossy().replace('/', "\\").to_lowercase()
}

pub(super) fn keys<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> BTreeSet<String> {
    files.into_iter().map(|file| file_key(file)).collect()
}

/// Everything that can be a path, without the folder that PowerShell puts in front of it.
fn words(text: &str) -> impl Iterator<Item = &str> {
    let words = text.split(|char: char| !char.is_alphanumeric() && !"._-/\\:$~@+".contains(char));
    words.filter(|word| !word.is_empty()).take(MAX_WORDS).map(|word| {
        let word = word.strip_prefix("file:///").unwrap_or(word);
        word.strip_prefix("$PSScriptRoot").map_or(word, |rest| rest.trim_start_matches(['/', '\\']))
    })
}

/// A quoted path can contain spaces.
fn quoted(text: &str) -> impl Iterator<Item = &str> {
    let parts = ['"', '\''].into_iter().flat_map(|quote| text.split(quote).skip(1).step_by(2).take(MAX_WORDS));
    parts.filter(|part| part.contains(' ') && part.len() <= MAX_PATH_CHARS && !part.contains('\n'))
}

pub(super) fn has_ending(file: &Path, endings: &[&str]) -> bool {
    file.extension().and_then(|extension| extension.to_str())
        .is_some_and(|extension| endings.iter().any(|ending| extension.eq_ignore_ascii_case(ending)))
}

/// Every name of a code file in the text, whether or not it exists.
pub(super) fn code_names(text: &str) -> BTreeSet<&str> {
    let has_ending = |word: &&str| Path::new(word).extension().is_some_and(|extension| !extension.is_empty());
    words(text).chain(quoted(text)).filter(has_ending).filter(|word| can_run(Path::new(word))).collect()
}

/// The existing files that the text names, from one of these folders.
pub(super) fn files(text: &str, folders: &[PathBuf]) -> BTreeSet<PathBuf> {
    paths(text, folders, RUNNABLE).filter(|path| path.is_file()).collect()
}

/// Configuration data may hold a module name, but is never itself code to run.
pub(super) fn configs(text: &str, folders: &[PathBuf]) -> BTreeSet<PathBuf> {
    paths(text, folders, &["json"]).filter(|path| path.is_file()).collect()
}

fn paths<'a>(text: &'a str, folders: &'a [PathBuf], extensions: &[&str]) -> impl Iterator<Item = PathBuf> + 'a {
    let named = words(text).chain(quoted(text)).filter(|word| has_ending(Path::new(word), extensions)).collect::<BTreeSet<_>>();
    let paths = named.into_iter().flat_map(|word| folders.iter().map(move |folder| folder.join(word)));
    paths.filter_map(|path| std::path::absolute(path).ok())
}

/// The paths of a text, in lower case. Reading a text once answers for every file.
#[derive(Clone, Debug, Default)]
pub(super) struct Words {
    paths: BTreeSet<String>,
    parts: BTreeSet<String>,
}

impl Words {
    pub(super) fn of(text: &str) -> Self {
        let paths: BTreeSet<String> = words(text).chain(quoted(text)).map(|word| word.to_lowercase().replace('\\', "/")).collect();
        let parts = paths.iter().flat_map(|path| path.split('/')).map(str::to_owned).collect();
        Self { paths, parts }
    }

    /// Whether it names this file by its own name and that of its folder. Code that joins the
    /// parts of a path names them one by one.
    pub(super) fn name_file(&self, path: &Path) -> bool {
        let names = |part: Option<&std::ffi::OsStr>| {
            part.is_some_and(|part| self.parts.contains(&part.to_string_lossy().to_lowercase()))
        };
        if names(path.file_name()) && names(path.parent().and_then(Path::file_name)) {
            return true;
        }
        // importlib and settings files name a Python module as pkg.core.calc.
        if !has_ending(path, &["py", "pyw"]) {
            return false;
        }
        let mut module = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        if module == "__init__" {
            module.clear();
        }
        for folder in path.ancestors().skip(1).filter_map(Path::file_name) {
            if !module.is_empty() {
                module.insert(0, '.');
            }
            module.insert_str(0, &folder.to_string_lossy().to_lowercase());
            if module.contains('.') && self.paths.contains(&module) {
                return true;
            }
        }
        false
    }

    /// Whether it names the last part of the path, or one of the folders in it.
    pub(super) fn name_part(&self, path: &Path) -> bool {
        path.iter().any(|part| self.parts.contains(&part.to_string_lossy().to_lowercase()))
    }

    /// Whether it names the folder that this file lies in, and not only another file of it.
    pub(super) fn name_folder(&self, path: &Path) -> bool {
        let Some(folder) = path.parent().and_then(Path::file_name) else { return false };
        let folder = folder.to_string_lossy().to_lowercase();
        self.paths.iter().any(|path| path.trim_end_matches('/').rsplit('/').next() == Some(folder.as_str()))
    }
}
