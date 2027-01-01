//! Owns which functions a PowerShell file defines. Loading such a file runs none of them.

use std::cell::OnceCell;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use super::names;

const MAX_BYTES: u64 = 512 * 1024;
/// What a file without any definition lacks. This spares most scripts the parse.
const DEFINES: &[&str] = &["function ", "filter ", "class ", "enum "];
/// Statements beside its functions that do no work.
const PREPARES: &[&str] = &[
    "using ", "param", "set-strictmode", "export-modulemember", "$erroractionpreference", "[cmdletbinding",
    "add-type",
];
/// A definition can name its scope. Callers leave it out.
const SCOPES: &[&str] = &["global:", "script:", "local:", "private:"];

/// A loaded module or a dot-sourced script that only defines functions.
pub(super) struct Module {
    pub(super) file: PathBuf,
    /// In lower case.
    text: String,
    declarations: OnceCell<Option<tree_sitter::Tree>>,
}

impl Module {
    pub(super) fn of(file: PathBuf, source: &str) -> Self {
        let text = source.trim_start_matches('\u{feff}').to_lowercase();
        Self { file, text, declarations: OnceCell::new() }
    }

    fn tree(&self) -> Option<&tree_sitter::Tree> {
        self.declarations.get_or_init(|| parse(&self.text)).as_ref()
    }

    /// Whether running the script does no more than to define functions. The grammar reports
    /// errors inside many valid functions, so only the kinds of the outer statements count.
    pub(super) fn only_defines(&self) -> bool {
        if !DEFINES.iter().any(|word| self.text.contains(word)) {
            return false;
        }
        let Some(tree) = self.tree() else { return false };
        let root = tree.root_node();
        let (mut outer, mut inner) = (root.walk(), root.walk());
        let mut defines = false;
        for child in root.named_children(&mut outer) {
            let statements = match child.kind() {
                "statement_list" => child.named_children(&mut inner).collect(),
                _ => vec![child],
            };
            for statement in statements {
                match statement.kind() {
                    "function_statement" | "class_statement" | "enum_statement" => defines = true,
                    "param_block" | "empty_statement" | "comment" => {}
                    _ if PREPARES.iter().any(|start| self.text[statement.byte_range()].starts_with(start)) => {}
                    _ => return false,
                }
            }
        }
        defines
    }

    /// The files behind the arguments of an import, by path or by name.
    pub(super) fn imported(args: &[String], folder: &Path, module_folders: &str) -> Vec<Self> {
        let named = args.iter().filter(|arg| !arg.starts_with('-'));
        let mut files = Vec::new();
        for name in named {
            let stem = Path::new(name).file_name().unwrap_or_default().to_string_lossy().into_owned();
            let is_path = name.contains(['/', '\\']);
            let folders = module_folders.split(';').filter(|_| !is_path).map(|place| Path::new(place).join(name));
            for place in std::iter::once(folder.join(name)).chain(folders) {
                let inside = ["psd1", "psm1"].map(|extension| place.join(format!("{stem}.{extension}")));
                let beside = ["psd1", "psm1"].map(|extension| PathBuf::from(format!("{}.{extension}", place.display())));
                files.extend(std::iter::once(place).chain(inside).chain(beside).find(|file| file.is_file()));
            }
        }
        // A manifest names its script, and a script names the ones that it loads.
        let mut modules: Vec<Self> = Vec::new();
        while let Some(file) = files.pop() {
            if modules.iter().any(|module| module.file == file) {
                continue;
            }
            let Some(source) = read(&file) else { continue };
            let home = file.parent().unwrap_or(folder);
            files.extend(names::files(&source, &[home.to_path_buf()]).into_iter().filter(|file| is_powershell(file)));
            modules.push(Self::of(file, &source));
        }
        modules
    }

    pub(super) fn defines(&self, function: &str) -> bool {
        let function = function.to_lowercase();
        let function = without_scope(&function);
        ["function", "filter"].into_iter().flat_map(|kind| self.text.match_indices(kind)).any(|(at, word)| {
            let tail = &self.text[at + word.len()..];
            let name = tail.trim_start();
            if name.len() == tail.len() || !without_scope(name).starts_with(function) {
                return false;
            }
            // A lexical hit can be an example in a comment, string or here-string.
            // Require the grammar's declaration and exact name, not a clean parse of the whole module.
            let Some(tree) = self.tree() else { return false };
            let Some(statement) = tree.root_node().named_descendant_for_byte_range(at, at + word.len()) else {
                return false;
            };
            statement.kind() == "function_statement" && statement.start_byte() == at
                && statement.named_child(0).is_some_and(|node| {
                    node.kind() == "function_name" && !node.is_missing() && !node.has_error()
                        && without_scope(&self.text[node.byte_range()]) == function
                })
        })
    }
}

fn without_scope(name: &str) -> &str {
    SCOPES.iter().find_map(|scope| name.strip_prefix(scope)).unwrap_or(name)
}

fn parse(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&tree_sitter_powershell::LANGUAGE.into()).ok()?;
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut cancel = |_: &tree_sitter::ParseState| {
        if Instant::now() >= deadline { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
    };
    parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancel)),
    )
}

pub(super) fn read(file: &Path) -> Option<String> {
    let is_readable = file.metadata().is_ok_and(|metadata| metadata.len() <= MAX_BYTES);
    is_readable.then(|| std::fs::read_to_string(file).ok()).flatten()
}

fn is_powershell(file: &Path) -> bool {
    names::has_ending(file, &["psm1", "ps1"])
}
