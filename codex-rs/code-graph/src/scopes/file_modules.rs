//! Finds the file behind a JavaScript, Python or PowerShell import.

use std::collections::HashMap;

use super::rust_modules::normalize;
use crate::graph::Family;
use crate::graph::File;
use crate::packages::Package;

const JAVASCRIPT_EXTENSIONS: [&str; 10] =
    ["ts", "tsx", "mts", "cts", "d.ts", "js", "jsx", "mjs", "cjs", "d.mts"];

pub(super) struct FileModules {
    /// Lowercase only for PowerShell, whose paths are compared without case.
    by_path: HashMap<String, u32>,
    /// Python files by their dotted path and every suffix of it, when that suffix is unique.
    python: HashMap<String, Option<u32>>,
    /// npm packages by name: directory and main file.
    packages: HashMap<String, (String, Option<String>)>,
}

/// The module name shown for a file: its path without the extension.
pub(super) fn display_name(path: &str, family: Family) -> String {
    let stem = path.rsplit_once('.').map_or(path, |(stem, _)| stem);
    match family {
        Family::Python => stem.trim_end_matches("/__init__").replace('/', "."),
        _ => path.to_owned(),
    }
}

impl FileModules {
    pub(super) fn new(files: &[File], packages: &[Package]) -> Self {
        let mut by_path = HashMap::new();
        let mut python: HashMap<String, Option<u32>> = HashMap::new();
        for (index, file) in files.iter().enumerate() {
            let index = index as u32;
            match file.family {
                Family::Rust => {}
                Family::PowerShell => {
                    by_path.insert(file.path.to_lowercase(), index);
                }
                Family::JavaScript => {
                    by_path.insert(file.path.to_string(), index);
                }
                Family::Python => {
                    by_path.insert(file.path.to_string(), index);
                    let dotted = display_name(&file.path, Family::Python);
                    let mut suffix = dotted.as_str();
                    loop {
                        python
                            .entry(suffix.to_owned())
                            .and_modify(|known| {
                                // The whole path of one file wins over a suffix of another.
                                if suffix == dotted { *known = Some(index) } else { *known = None }
                            })
                            .or_insert(Some(index));
                        match suffix.split_once('.') {
                            Some((_, rest)) => suffix = rest,
                            None => break,
                        }
                    }
                }
            }
        }
        let packages = packages
            .iter()
            .filter(|package| package.targets.is_empty())
            .map(|package| (package.name.clone(), (package.directory.clone(), package.main.clone())))
            .collect();
        Self { by_path, python, packages }
    }

    pub(super) fn resolve(&self, written: &str, file: u32, from: &str, family: Family) -> Option<u32> {
        // An empty source means the importing file itself: `export { a as b }`.
        if written.is_empty() {
            return Some(file);
        }
        let folder = from.rsplit_once('/').map_or("", |(folder, _)| folder);
        match family {
            Family::Rust => None,
            Family::JavaScript => self.javascript(written, folder),
            Family::Python => self.python_module(written, folder),
            Family::PowerShell => {
                let written = written.trim_matches(['"', '\'']);
                let written = ["$PSScriptRoot", "${PSScriptRoot}"]
                    .into_iter()
                    .find_map(|root| written.strip_prefix(root))
                    .unwrap_or(written);
                let path = normalize(&format!("{folder}/{written}")).to_lowercase();
                self.by_path.get(&path).copied()
            }
        }
    }

    fn javascript(&self, written: &str, folder: &str) -> Option<u32> {
        if written.starts_with('.') {
            return self.javascript_file(&normalize(&format!("{folder}/{written}")));
        }
        if written.starts_with('/') {
            return self.javascript_file(&normalize(written));
        }
        // `@scope/name/inner` belongs to the longest package name that starts it.
        let mut name = written;
        loop {
            if let Some((directory, main)) = self.packages.get(name) {
                let inner = written[name.len()..].trim_start_matches('/');
                return if inner.is_empty() {
                    main.as_ref()
                        .and_then(|main| self.javascript_file(main))
                        .or_else(|| self.javascript_file(&normalize(&format!("{directory}/src/index"))))
                        .or_else(|| self.javascript_file(&normalize(&format!("{directory}/index"))))
                } else {
                    self.javascript_file(&normalize(&format!("{directory}/{inner}")))
                        .or_else(|| self.javascript_file(&normalize(&format!("{directory}/src/{inner}"))))
                };
            }
            name = name.rsplit_once('/')?.0;
        }
    }

    fn javascript_file(&self, path: &str) -> Option<u32> {
        if let Some(&file) = self.by_path.get(path) {
            return Some(file);
        }
        // TypeScript sources are imported under the name of their output.
        let stem = [".js", ".mjs", ".cjs", ".jsx"].into_iter().find_map(|extension| path.strip_suffix(extension));
        let bases = [Some(path.to_owned()), stem.map(str::to_owned), Some(format!("{path}/index"))];
        bases.into_iter().flatten().find_map(|base| {
            JAVASCRIPT_EXTENSIONS
                .iter()
                .find_map(|extension| self.by_path.get(&format!("{base}.{extension}")).copied())
        })
    }

    fn python_module(&self, written: &str, folder: &str) -> Option<u32> {
        let name = written.trim_start_matches('.');
        let dots = written.len() - name.len();
        if dots == 0 {
            return self.python.get(name).copied().flatten();
        }
        let mut folder = folder;
        for _ in 1..dots {
            folder = folder.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        self.python_file(&normalize(&format!("{folder}/{}", name.replace('.', "/"))))
    }

    fn python_file(&self, path: &str) -> Option<u32> {
        [format!("{path}.py"), format!("{path}/__init__.py")]
            .iter()
            .find_map(|candidate| self.by_path.get(candidate).copied())
    }

    /// A Python module inside the package whose `__init__` file is given.
    pub(super) fn child(&self, package: &str, name: &str) -> Option<u32> {
        let folder = package.strip_suffix("__init__.py")?;
        self.python_file(&normalize(&format!("{folder}{name}")))
    }
}