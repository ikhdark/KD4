//! Owns which functions a PowerShell file defines. Loading such a file runs none of them.

use std::cell::OnceCell;
use std::ops::ControlFlow;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use super::names;

const MAX_BYTES: u64 = 512 * 1024;
/// Statements beside its functions that do no work.
const PREPARES: &[&str] = &[
    "function ", "filter ", "class ", "enum ", "using ", "param", "set-strictmode", "export-modulemember",
    "$erroractionpreference", "[cmdletbinding", "add-type",
];

/// A loaded module or a dot-sourced script that only defines functions.
pub(super) struct Module {
    pub(super) file: PathBuf,
    /// In lower case.
    text: String,
    declarations: OnceCell<Option<tree_sitter::Tree>>,
}

impl Module {
    pub(super) fn of(file: PathBuf, source: &str) -> Self {
        Self { file, text: source.to_lowercase(), declarations: OnceCell::new() }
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
        ["function", "filter"].into_iter().flat_map(|kind| self.text.match_indices(kind)).any(|(at, word)| {
            let tail = &self.text[at + word.len()..];
            let name = tail.trim_start();
            if name.len() == tail.len() || !name.starts_with(function.as_str()) {
                return false;
            }
            // A lexical hit can be an example in a comment, string or here-string.
            // Require the grammar's declaration and exact name, not a clean parse of the whole module.
            let Some(tree) = self.declarations.get_or_init(|| parse(&self.text)) else { return false };
            let Some(statement) = tree.root_node().named_descendant_for_byte_range(at, at + word.len()) else {
                return false;
            };
            statement.kind() == "function_statement" && statement.start_byte() == at
                && statement.named_child(0).is_some_and(|node| {
                    node.kind() == "function_name" && !node.is_missing() && !node.has_error()
                        && &self.text[node.byte_range()] == function.as_str()
                })
        })
    }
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

/// Whether running the script does no more than to define functions.
pub(super) fn only_defines(source: &str) -> bool {
    let (mut top, mut quote, mut depth) = (String::new(), None, 0_usize);
    let mut chars = source.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '#' if quote.is_none() => while chars.next_if(|char| *char != '\n').is_some() {},
            '<' if quote.is_none() && chars.peek() == Some(&'#') => {
                let mut last = ' ';
                for char in chars.by_ref() {
                    if last == '#' && char == '>' {
                        break;
                    }
                    last = char;
                }
            }
            '`' => { let _ = chars.next(); }
            '"' | '\'' if quote == Some(char) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(char),
            '{' | '(' | '[' if quote.is_none() => {
                if depth == 0 {
                    top.push(char);
                }
                depth += 1;
            }
            '}' | ')' | ']' if quote.is_none() => {
                depth = depth.saturating_sub(1);
                if depth == 0 && char == '}' {
                    top.push('\n');
                }
            }
            char if depth == 0 && quote.is_none() => top.push(char),
            _ => {}
        }
    }
    let top = top.trim_start_matches('\u{feff}').to_lowercase();
    let mut statements = top.split(['\n', ';', '\r']).map(str::trim).filter(|statement| !statement.is_empty()).peekable();
    let defines = ["function ", "filter ", "class ", "enum "].iter().any(|word| top.contains(word));
    defines && statements.all(|statement| PREPARES.iter().any(|start| statement.starts_with(start)) || statement == "[" || statement == "(")
}
