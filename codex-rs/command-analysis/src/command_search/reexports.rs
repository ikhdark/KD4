//! One-hop evidence for modules exposed by a Rust facade crate. The declaration
//! supplies the name, Cargo supplies the directory; neither is a resolution
//! verdict. Never use a guessed crate name or run Cargo for a missing path.

use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use super::SearchDiagnosticBudget;

// A Windows junction can be a directory without being a symlink.
fn ordinary(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !meta.file_type().is_symlink()
    }
}

fn read_small(path: &Path, budget: &mut SearchDiagnosticBudget) -> Option<String> {
    const LIMIT: u64 = 32 * 1024;
    let meta = budget.metadata(path)?;
    if !ordinary(&meta) || !meta.is_file() || meta.len() > LIMIT {
        return None;
    }
    budget.check().ok()?;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= LIMIT as usize && budget.has_capacity()).then_some(text)
}

/// A verified lexical route, never a ranked filename suggestion.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RustModuleResolution {
    pub resolved_path: PathBuf,
    pub declaration: PathBuf,
    pub declaration_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reexport: Option<(PathBuf, usize)>,
    #[serde(skip)]
    pub canonical_path: PathBuf,
}

enum Binding<'a> {
    Module { public: bool },
    Export(&'a str, &'a str),
}

fn declares_type(kind: &str) -> bool {
    matches!(
        kind,
        "mod_item" | "struct_item" | "enum_item" | "union_item" | "trait_item" | "type_item"
    )
}

fn identifier<'a>(node: tree_sitter::Node<'_>, source: &'a str) -> Option<&'a str> {
    let name = source.get(node.byte_range())?;
    Some(name.strip_prefix("r#").unwrap_or(name))
}

// A grouped import is not a route, but its visible names can invalidate one.
// An explicit binding wins over a glob; an extern-prelude name might not.
fn import_may_bind(
    argument: tree_sitter::Node<'_>,
    source: &str,
    wanted: &str,
    include_globs: bool,
    budget: &SearchDiagnosticBudget,
) -> Option<bool> {
    let mut pending = vec![argument];
    while let Some(node) = pending.pop() {
        if !budget.has_capacity() {
            return None;
        }
        let name = match node.kind() {
            "line_comment" | "block_comment" => continue,
            "use_list" => {
                let mut cursor = node.walk();
                pending.extend(node.named_children(&mut cursor));
                continue;
            }
            "scoped_use_list" => {
                pending.push(node.child_by_field_name("list")?);
                continue;
            }
            "use_wildcard" if !include_globs => continue,
            "use_wildcard" => return Some(true),
            "self" => {
                let path = node.parent()?.parent()?.child_by_field_name("path")?;
                path.child_by_field_name("name").unwrap_or(path)
            }
            _ => node
                .child_by_field_name("alias")
                .or_else(|| node.child_by_field_name("name"))
                .unwrap_or(node),
        };
        if identifier(name, source)? == wanted {
            return Some(true);
        }
    }
    Some(false)
}

// Keep the visible alias separate from the module's actual name. Accept
// one top-level `pub use dep::module` (including restricted visibility).
// Skip attributed declarations rather than attempting cfg evaluation.
fn binding<'a>(
    source: &'a str,
    wanted: &str,
    budget: &SearchDiagnosticBudget,
) -> Option<(Binding<'a>, usize)> {
    if wanted == "_" || !source.contains(wanted) {
        return None;
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .ok()?;
    let mut cancel = |_: &tree_sitter::ParseState| {
        if budget.has_capacity() {
            std::ops::ControlFlow::Continue(())
        } else {
            std::ops::ControlFlow::Break(())
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut cancel)),
    )?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut found = None;
    let mut attributed = false;
    let mut cursor = root.walk();
    for item in root.named_children(&mut cursor) {
        if !budget.has_capacity() {
            return None;
        }
        match item.kind() {
            "line_comment" | "block_comment" => continue,
            "attribute_item" => {
                attributed = true;
                continue;
            }
            _ => {}
        }
        let skip = std::mem::take(&mut attributed);
        let line = item.start_position().row + 1;
        if declares_type(item.kind()) || item.kind() == "extern_crate_declaration" {
            let name = item
                .child_by_field_name("alias")
                .or_else(|| item.child_by_field_name("name"))?;
            if identifier(name, source)? != wanted {
                continue;
            }
            if item.kind() != "mod_item"
                || skip
                || found.is_some()
                || item.child_by_field_name("body").is_some()
            {
                return None;
            }
            let public = item.named_child(0).is_some_and(|visibility| {
                visibility.kind() == "visibility_modifier"
                    && source.get(visibility.byte_range()) == Some("pub")
            });
            found = Some((Binding::Module { public }, line));
            continue;
        }
        if item.kind() != "use_declaration" {
            continue;
        }
        let argument = item.child_by_field_name("argument")?;
        let alias = argument.child_by_field_name("alias");
        let path = if alias.is_some() {
            argument.child_by_field_name("path")?
        } else {
            argument
        };
        if path.kind() != "scoped_identifier" {
            if import_may_bind(argument, source, wanted, false, budget)? {
                return None;
            }
            continue;
        }
        let name = path.child_by_field_name("name")?;
        if identifier(alias.unwrap_or(name), source)? != wanted {
            continue;
        }
        let owner = path.child_by_field_name("path")?;
        if skip
            || found.is_some()
            || item.named_child(0)?.kind() != "visibility_modifier"
            || owner.kind() != "identifier"
            || name.kind() != "identifier"
        {
            return None;
        }
        found = Some((
            Binding::Export(identifier(owner, source)?, identifier(name, source)?),
            line,
        ));
    }
    if let Some((Binding::Export(owner, _), _)) = &found {
        // The first segment can refer to a local module, type or import,
        // even when Cargo declares a dependency with exactly that spelling.
        for item in root.named_children(&mut cursor) {
            if !budget.has_capacity() {
                return None;
            }
            let name = match item.kind() {
                "use_declaration" => {
                    let argument = item.child_by_field_name("argument")?;
                    if import_may_bind(argument, source, owner, true, budget)? {
                        return None;
                    }
                    continue;
                }
                "extern_crate_declaration" => item.child_by_field_name("alias"),
                kind if declares_type(kind) => item.child_by_field_name("name"),
                _ => continue,
            };
            if let Some(name) = name
                && identifier(name, source)? == *owner
            {
                return None;
            }
        }
    }
    found
}

pub(super) fn module(
    src: &Path,
    cwd: &Path,
    wanted: &str,
    budget: &mut SearchDiagnosticBudget,
) -> Option<PathBuf> {
    let package = src.parent()?;
    let workspace = package.parent()?;
    if src.file_name()? != "src" || !workspace.starts_with(cwd) {
        return None;
    }
    // rg output is untrusted. Read only fixed filenames below the cwd and
    // do not descend through links or parent components supplied by a path.
    let mut dir = cwd.to_owned();
    for part in src.strip_prefix(cwd).ok()?.components() {
        let Component::Normal(part) = part else {
            return None;
        };
        dir.push(part);
        if !exists(&dir, true, budget)? {
            return None;
        }
    }
    if !budget.metadata(&package.join("Cargo.toml"))?.is_file() {
        return None;
    }
    let source = read_small(&src.join("lib.rs"), budget)?;
    let (Binding::Export(owner, name), _) = binding(&source, wanted, budget)? else {
        return None;
    };
    dependency_module(package, workspace, owner, name, budget, false)
}

fn dependency_module(
    package: &Path,
    workspace: &Path,
    owner: &str,
    name: &str,
    budget: &mut SearchDiagnosticBudget,
    strict: bool,
) -> Option<PathBuf> {
    let manifest: toml::Value =
        toml::from_str(&read_small(&package.join("Cargo.toml"), budget)?).ok()?;
    let mut deps = manifest
        .get("dependencies")?
        .as_table()?
        .iter()
        .filter(|(key, _)| key.replace('-', "_") == owner);
    let (key, dependency) = deps.next()?;
    if deps.next().is_some() {
        return None;
    }
    // Only direct siblings are in the two-climb diagnostic scope.
    let inherited;
    let mut spec = dependency;
    let sibling = if dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        // Workspace inheritance is only attributable to the sibling parent
        // when the member does not declare a different workspace owner.
        if manifest.get("workspace").is_some()
            || manifest
                .get("package")?
                .get("workspace")
                .is_some_and(|path| path.as_str().map(Path::new) != Some(Path::new("..")))
        {
            return None;
        }
        inherited =
            toml::from_str::<toml::Value>(&read_small(&workspace.join("Cargo.toml"), budget)?)
                .ok()?;
        spec = inherited.get("workspace")?.get("dependencies")?.get(key)?;
        Path::new(spec.get("path")?.as_str()?)
    } else {
        Path::new(dependency.get("path")?.as_str()?)
            .strip_prefix("..")
            .ok()?
    };
    let mut parts = sibling.components();
    let Component::Normal(part) = parts.next()? else {
        return None;
    };
    if parts.next().is_some() || matches!(part.to_str()?, ".git" | "target" | "node_modules") {
        return None;
    }
    let target = workspace.join(part);
    if target == package
        || !exists(&target, true, budget)?
        || !exists(&target.join("Cargo.toml"), false, budget)?
        || !exists(&target.join("src"), true, budget)?
    {
        return None;
    }
    if strict {
        let cargo: toml::Value =
            toml::from_str(&read_small(&target.join("Cargo.toml"), budget)?).ok()?;
        let package_name = spec
            .get("package")
            .and_then(toml::Value::as_str)
            .unwrap_or(key);
        if !standard_lib(&cargo)
            || cargo.get("package")?.get("name")?.as_str()? != package_name
            || (spec.get("package").is_none()
                && cargo
                    .get("lib")
                    .and_then(|lib| lib.get("name"))
                    .is_some_and(|n| n.as_str() != Some(owner)))
        {
            return None;
        }
    }
    Some(target.join("src").join(name))
}

fn standard_lib(manifest: &toml::Value) -> bool {
    let Some(package) = manifest.get("package").filter(|p| p.get("name").is_some()) else {
        return false;
    };
    manifest.get("lib").map_or_else(
        || package.get("autolib").and_then(toml::Value::as_bool) != Some(false),
        |lib| {
            lib.get("path")
                .is_none_or(|path| path.as_str() == Some("src/lib.rs"))
        },
    )
}

// Absence must be observed, not inferred from a failed probe. A directory
// alongside foo.rs is valid, but both source forms or a link are ambiguous.
fn exists(path: &Path, directory: bool, budget: &mut SearchDiagnosticBudget) -> Option<bool> {
    budget.check().ok()?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if ordinary(&meta) => {
            let expected = if directory {
                meta.is_dir()
            } else {
                meta.is_file()
            };
            expected.then_some(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn unique_file(module: &Path, budget: &mut SearchDiagnosticBudget) -> Option<PathBuf> {
    let flat = module.with_extension("rs");
    let nested = module.join("mod.rs");
    match (
        exists(&flat, false, budget)?,
        exists(module, true, budget)? && exists(&nested, false, budget)?,
    ) {
        (true, false) => Some(flat),
        (false, true) => Some(nested),
        _ => None,
    }
}

/// Only for local exploratory reads. Never elevate the ranked suggestion
/// list to a read target. Recompute after the stable open to reject drift.
pub fn resolve_rust_module(missing: &Path, cwd: &Path) -> Option<RustModuleResolution> {
    let budget = &mut super::suggestion_budget(tokio_util::sync::CancellationToken::new());
    let module = super::rust_module_path(missing)?;
    let wanted = module.file_name()?.to_str()?;
    let parent = module.parent()?;
    let mut dir = cwd.to_owned();
    for part in parent.strip_prefix(cwd).ok()?.components() {
        let Component::Normal(part) = part else {
            return None;
        };
        dir.push(part);
        if !exists(&dir, true, budget)? {
            return None;
        }
    }
    if missing.file_name()? == "mod.rs" {
        exists(&module, true, budget)?;
    }
    // The declaration check needs the manifest or a sibling of this parent.
    if parent == cwd || exists(missing, false, budget)? {
        return None;
    }
    let root = parent.file_name()? == "src";
    let declaration = if root {
        let manifest: toml::Value =
            toml::from_str(&read_small(&parent.parent()?.join("Cargo.toml"), budget)?).ok()?;
        if !standard_lib(&manifest) {
            return None;
        }
        parent.join("lib.rs")
    } else {
        if parent.extension().is_some()
            || !parent
                .ancestors()
                .any(|p| p.file_name().is_some_and(|n| n == "src") && p.starts_with(cwd))
        {
            return None;
        }
        unique_file(parent, budget)?
    };
    let source = read_small(&declaration, budget)?;
    let (kind, line) = binding(&source, wanted, budget)?;
    let (resolved_path, declaration, declaration_line, reexport) = match kind {
        Binding::Module { .. } => (unique_file(&module, budget)?, declaration, line, None),
        Binding::Export(owner, name) if root => {
            // A competing local file is not evidence for a re-export.
            if exists(&module.with_extension("rs"), false, budget)?
                || (exists(&module, true, budget)?
                    && exists(&module.join("mod.rs"), false, budget)?)
            {
                return None;
            }
            let package = parent.parent()?;
            let workspace = package.parent()?;
            if !workspace.starts_with(cwd) {
                return None;
            }
            let target = dependency_module(package, workspace, owner, name, budget, true)?;
            let decl = target.parent()?.join("lib.rs");
            let target_source = read_small(&decl, budget)?;
            let (Binding::Module { public: true }, target_line) =
                binding(&target_source, name, budget)?
            else {
                return None;
            };
            (
                unique_file(&target, budget)?,
                decl,
                target_line,
                Some((declaration, line)),
            )
        }
        _ => return None,
    };
    let canonical_path = std::fs::canonicalize(&resolved_path).ok()?;
    if !canonical_path.starts_with(std::fs::canonicalize(cwd).ok()?) || !budget.has_capacity() {
        return None;
    }
    Some(RustModuleResolution {
        resolved_path,
        declaration,
        declaration_line,
        reexport,
        canonical_path,
    })
}
