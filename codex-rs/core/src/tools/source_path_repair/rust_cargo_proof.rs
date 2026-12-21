//! Source-bound native Cargo evidence for managed Rust repairs.
//!
//! The standalone package contract remains distinct from a closed local
//! workspace. A cache hit or an unsupported project does not discharge a
//! repair. The host's Rustup installation and Windows runtime are trusted;
//! the checked toolchain files are bound alongside the source.
//!
//! Rust declaration diagnostics use syntax to distinguish changed multiline
//! signatures and structural declarations from removals. A supported in-place
//! interface change keeps a native completion
//! obligation for its owning Cargo project. The standalone proof covers a
//! dependency-free Windows package with a matching lockfile and its implicit
//! library and optional binary, without Cargo config, build scripts, macros,
//! attributes, or external modules. Other inputs remain open unless admitted
//! by the independently bounded closed-workspace proof.
//!
//! From that package root, run a fresh direct native `cargo.exe check --locked
//! --offline --message-format=json --lib`, adding `--bins` when the package has
//! a binary. Use the actual installed Windows Rustup toolchain's Cargo with
//! sibling `rustc.exe` as `RUSTC` and an existing absolute configuration-free
//! `CARGO_HOME`. Native launch and exact output must bind all selected artifacts
//! and current inputs. A cached artifact, missed target, stale proof, or
//! process restart requires another qualifying check.

mod launch;

pub(super) use launch::capture;
use launch::Launch;
pub(super) use launch::SourceLease;

use std::collections::BTreeSet;
use std::fs;
use std::ops::ControlFlow;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use sha2::Digest;
use sha2::Sha256;
use tree_sitter::ParseOptions;
use tree_sitter::ParseState;
use tree_sitter::Parser;
use url::Url;

use super::inventory;
use super::inventory::reparse;

mod workspace;

const MANIFEST: &str = "Cargo.toml";
const LOCKFILE: &str = "Cargo.lock";
const LIB: &str = "src/lib.rs";
const BIN: &str = "src/main.rs";
const MAX_METADATA: usize = 32 * 1024;
const MAX_SOURCE: usize = 256 * 1024;
const MAX_OUTPUT: usize = 512 * 1024;
const MAX_RECORDS: usize = 256;
const MAX_ENTRIES: usize = 256;
const MAX_TOOLCHAIN_BYTES: u64 = 512 * 1024 * 1024;
const HOST: &str = "x86_64-pc-windows-msvc";

type Hash = [u8; 32];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    package: Package,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    name: String,
    version: String,
    #[serde(default = "default_edition")]
    edition: String,
}

fn default_edition() -> String {
    "2015".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lockfile {
    version: u32,
    package: [LockedPackage; 1],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockedPackage {
    name: String,
    version: String,
}

struct Source {
    package: Package,
    has_bin: bool,
    revision: Hash,
}

#[derive(Clone, Debug)]
enum Coverage {
    Standalone {
        package_name: String,
        package_version: String,
        edition: String,
        has_bin: bool,
    },
    Workspace(workspace::Source),
}

/// Inputs retained from the checked native launch for current-source readback.
/// The caller must bind this to the actual process image, cwd, arguments and
/// environment, and require exact, closed stdout and native exit status zero.
#[derive(Clone, Debug)]
pub(super) struct Snapshot {
    launch: Launch,
    coverage: Coverage,
    revision: Hash,
}

/// Discover the Cargo owner independently from proof capability. A currently
/// unsupported Cargo graph is not permission to omit its affected consumer.
pub(super) fn project_root(checkout: &Path, relative_source: &str) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let path = checkout.join(relative_source);
    if !path.starts_with(checkout) {
        return None;
    }
    let mut nearest = None;
    for dir in path.parent()?.ancestors().take_while(|dir| dir.starts_with(checkout)) {
        let file = dir.join(MANIFEST);
        if is_absent(&file) == Some(true) {
            continue;
        }
        if nearest.is_none() {
            nearest = Some(dir.to_path_buf());
        }
        let metadata = ordinary(&file, false)
            .filter(|meta| meta.len() <= MAX_METADATA as u64)
            .and_then(|_| inventory::diagnostic_read(dir, MANIFEST, MAX_METADATA))
            .and_then(|bytes| toml::from_str::<toml::Value>(std::str::from_utf8(&bytes).ok()?).ok());
        match metadata {
            // Do not fall back to a member-only receipt when an enclosing
            // manifest cannot be classified; it could own additional consumers.
            None => return Some(dir.to_path_buf()),
            Some(metadata) if metadata.get("workspace").is_some() => {
                return Some(dir.to_path_buf());
            }
            Some(metadata) if metadata.get("package")
                .and_then(|package| package.get("workspace")).is_some() =>
            {
                // An explicit owner may not be on the ancestor chain.
                // Let full workspace capture verify membership. An external
                // or malformed pointer keeps the debt at the member without
                // allowing a package-only receipt.
                let owner = metadata["package"]["workspace"].as_str()
                    .and_then(|pointer| workspace::join_local(dir, pointer))
                    .filter(|owner| owner.starts_with(checkout));
                return owner.or_else(|| Some(dir.to_path_buf()));
            }
            Some(_) => {}
        }
    }
    nearest
}

impl Snapshot {
    pub(super) fn fingerprint(&self) -> Hash {
        self.revision
    }

    pub(super) fn is_current(&self) -> bool {
        self.launch
            .capture()
            .is_some_and(|current| current.fingerprint() == self.fingerprint())
    }

    pub(super) fn accept(&self, stdout: &[u8]) -> bool {
        if stdout.is_empty() || stdout.len() > MAX_OUTPUT || !stdout.ends_with(b"\n") {
            return false;
        }
        let Ok(stdout) = std::str::from_utf8(stdout) else {
            return false;
        };
        let has_bin = match &self.coverage {
            Coverage::Workspace(coverage) => return coverage.accept(&self.launch.root, stdout),
            Coverage::Standalone { has_bin, .. } => *has_bin,
        };
        let mut artifacts = BTreeSet::new();
        accept_messages(
            stdout,
            |unit| self.target(unit),
            |target, fresh, features, filename| {
                !fresh
                    && features.is_empty()
                    && self.metadata_path(filename)
                    && artifacts.insert(target)
            },
        ) && artifacts.len() == if has_bin { 2 } else { 1 }
    }

    fn target(&self, unit: &TargetUnit) -> Option<&'static str> {
        let Coverage::Standalone {
            package_name,
            package_version,
            edition,
            has_bin,
        } = &self.coverage
        else {
            return None;
        };
        let root = &self.launch.root;
        if !same_path(Path::new(&unit.manifest_path), &root.join(MANIFEST))
            || !package_id(&unit.package_id, root, package_name, package_version)
            || unit.target.edition != *edition
        {
            return None;
        }
        let target = &unit.target;
        let path = match (target.kind.as_slice(), target.crate_types.as_slice()) {
            ([kind], [crate_type])
                if kind == "lib"
                    && crate_type == "lib"
                    && target.name == package_name.replace('-', "_") =>
            {
                LIB
            }
            ([kind], [crate_type])
                if *has_bin
                    && kind == "bin"
                    && crate_type == "bin"
                    && target.name == *package_name =>
            {
                BIN
            }
            _ => return None,
        };
        same_path(Path::new(&target.src_path), &root.join(path)).then_some(path)
    }

    fn metadata_path(&self, path: &str) -> bool {
        metadata_path(&self.launch.root, path, false)
    }
}

fn package_id(package: &str, root: &Path, name: &str, version: &str) -> bool {
    let Some(package) = package
        .strip_prefix("path+")
        .and_then(|url| Url::parse(url).ok())
    else {
        return false;
    };
    if package.scheme() != "file" || package.has_host() || package.query().is_some() {
        return false;
    }
    let Some(fragment) = package.fragment() else {
        return false;
    };
    let exact = format!("{name}@{version}");
    let inferred = root.file_name().and_then(|part| part.to_str()) == Some(name);
    (fragment == exact || (inferred && fragment == version))
        && package
            .to_file_path()
            .is_ok_and(|path| same_path(&path, root))
}

fn metadata_path(root: &Path, path: &str, example: bool) -> bool {
    let path = Path::new(path);
    let target = root.join("target").join("debug");
    let Some(parent) = path.parent() else {
        return false;
    };
    path.extension().is_some_and(|ext| ext == "rmeta")
        && if example {
            same_path(parent, &target.join("examples"))
        } else {
            same_path(parent, &target) || same_path(parent, &target.join("deps"))
        }
}

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum CargoMessage {
    CompilerArtifact {
        #[serde(flatten)]
        unit: TargetUnit,
        profile: ArtifactProfile,
        features: Vec<String>,
        filenames: Vec<String>,
        executable: (),
        fresh: bool,
    },
    CompilerMessage {
        #[serde(flatten)]
        unit: TargetUnit,
        message: Diagnostic,
    },
    BuildFinished {
        success: bool,
    },
}

#[derive(Deserialize)]
struct TargetUnit {
    package_id: String,
    manifest_path: String,
    target: ArtifactTarget,
}

#[derive(Deserialize)]
struct ArtifactTarget {
    name: String,
    kind: Vec<String>,
    crate_types: Vec<String>,
    src_path: String,
    edition: String,
}

#[derive(Deserialize)]
struct ArtifactProfile {
    test: bool,
}

#[derive(Deserialize)]
struct Diagnostic {
    level: String,
}

// Both proof modes require the same bounded stream, target-bound diagnostics
// and one successful final record. Freshness, features and coverage are local
// to the selected graph.
fn accept_messages<T>(
    stdout: &str,
    target: impl Fn(&TargetUnit) -> Option<T>,
    mut artifact: impl FnMut(T, bool, &[String], &str) -> bool,
) -> bool {
    let mut finished = false;
    for (index, line) in stdout.lines().enumerate() {
        if index >= MAX_RECORDS || finished {
            return false;
        }
        let Ok(message) = serde_json::from_str::<CargoMessage>(line) else {
            return false;
        };
        match message {
            CargoMessage::CompilerArtifact {
                unit,
                profile,
                features,
                filenames,
                executable: (),
                fresh,
            } => {
                let (Some(unit), [filename]) = (target(&unit), filenames.as_slice()) else {
                    return false;
                };
                if profile.test || !artifact(unit, fresh, &features, filename) {
                    return false;
                }
            }
            CargoMessage::CompilerMessage { unit, message } => {
                if target(&unit).is_none()
                    || !matches!(message.level.as_str(), "warning" | "note" | "help")
                {
                    return false;
                }
            }
            CargoMessage::BuildFinished { success } => {
                if !success {
                    return false;
                }
                finished = true;
            }
        }
    }
    finished
}

fn source(root: &Path, affected: &BTreeSet<String>) -> Option<Source> {
    ordinary(root, true)?;
    // Cargo discovers enclosing manifests even without an explicit workspace
    // argument. Do not infer that an inaccessible ancestor has no settings.
    for ancestor in root.ancestors() {
        no_local_overrides(ancestor)?;
        if ancestor != root {
            absent(&ancestor.join(MANIFEST))?;
        }
    }
    for path in ["build.rs", "examples", "tests", "benches"] {
        absent(&root.join(path))?;
    }
    // Avoid project-local DLL shadowing during direct Windows execution; the
    // mutable artifact directory itself must not redirect the default output.
    check_dlls(root)?;
    let target = root.join("target");
    if !is_absent(&target)? {
        ordinary(&target, true)?;
        for output in ["debug", "debug/deps"] {
            let output = target.join(output);
            if !is_absent(&output)? {
                ordinary(&output, true)?;
            }
        }
    }
    let src = root.join("src");
    ordinary(&src, true)?;
    let paths = bounded_entries(&src)?;
    let has_bin = match paths.as_slice() {
        [lib] if lib.file_name()?.to_str()? == "lib.rs" => false,
        [lib, bin]
            if lib.file_name()?.to_str()? == "lib.rs"
                && bin.file_name()?.to_str()? == "main.rs" =>
        {
            true
        }
        _ => return None,
    };
    if affected.is_empty()
        || !affected
            .iter()
            .all(|path| path == LIB || (has_bin && path == BIN))
    {
        return None;
    }

    let manifest = inventory::diagnostic_read(root, MANIFEST, MAX_METADATA)?;
    let locked = inventory::diagnostic_read(root, LOCKFILE, MAX_METADATA)?;
    let Manifest { package } = toml::from_str(std::str::from_utf8(&manifest).ok()?).ok()?;
    let locked_package: Lockfile = toml::from_str(std::str::from_utf8(&locked).ok()?).ok()?;
    if locked_package.version != 4
        || locked_package.package[0].name != package.name
        || locked_package.package[0].version != package.version
        || !plain_name(&package.name)
        || !plain_version(&package.version)
        || !valid_edition(&package.edition)
    {
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(250);
    let mut digest = Sha256::new();
    frame(&mut digest, &manifest);
    frame(&mut digest, &locked);
    for path in [Some(LIB), has_bin.then_some(BIN)].into_iter().flatten() {
        let source = inventory::diagnostic_read(root, path, MAX_SOURCE)?;
        if !closed_rust_source(std::str::from_utf8(&source).ok()?, deadline) {
            return None;
        }
        frame(&mut digest, path.as_bytes());
        frame(&mut digest, &source);
    }
    Some(Source {
        package,
        has_bin,
        revision: digest.finalize().into(),
    })
}

fn closed_rust_source(source: &str, deadline: Instant) -> bool {
    source_modules(source, deadline, None).is_some()
}

fn workspace_modules(
    source: &str,
    deadline: Instant,
    unavailable_externs: &BTreeSet<String>,
) -> Option<Vec<Vec<String>>> {
    source_modules(source, deadline, Some(unavailable_externs))
}

fn source_modules(
    source: &str,
    deadline: Instant,
    unavailable_externs: Option<&BTreeSet<String>>,
) -> Option<Vec<Vec<String>>> {
    let mut parser = Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return None;
    }
    let mut stop = |_: &ParseState| {
        if Instant::now() >= deadline {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(ParseOptions::new().progress_callback(&mut stop)),
    )?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut modules = Vec::new();
    for _ in 0..64 * 1024 {
        let node = cursor.node();
        if Instant::now() >= deadline
            || matches!(
                node.kind(),
                "attribute_item" | "inner_attribute_item" | "macro_definition" | "macro_invocation"
            )
        {
            return None;
        }
        if let Some(unavailable) = unavailable_externs
            && !unavailable.is_empty()
            && node.kind().ends_with("identifier")
        {
            let identifier = node.utf8_text(source.as_bytes()).ok()?;
            let identifier = identifier.strip_prefix("r#").unwrap_or(identifier);
            // Rust normalizes identifiers. Do not infer independence from
            // possibly aliased non-ASCII spellings.
            if !identifier.is_ascii() || unavailable.contains(identifier) {
                return None;
            }
        }
        if node.kind() == "mod_item" && node.child_by_field_name("body").is_none() {
            unavailable_externs?;
            let mut chain = vec![module_name(node, source)?];
            let mut ancestor = node.parent();
            while let Some(node) = ancestor {
                if node.kind() == "mod_item" {
                    chain.push(module_name(node, source)?);
                }
                ancestor = node.parent();
            }
            chain.reverse();
            modules.push(chain);
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Some(modules);
            }
        }
    }
    None
}

fn module_name(node: tree_sitter::Node<'_>, source: &str) -> Option<String> {
    let name = node
        .child_by_field_name("name")?
        .utf8_text(source.as_bytes())
        .ok()?;
    let name = name.strip_prefix("r#").unwrap_or(name);
    let mut chars = name.bytes();
    (chars
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == b'_' || c.is_ascii_alphanumeric()))
    .then(|| name.to_owned())
}

fn plain_name(name: &str) -> bool {
    name.len() <= 64
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

fn plain_version(version: &str) -> bool {
    version.len() <= 32
        && version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        })
}

fn frame(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn same_path(actual: &Path, expected: &Path) -> bool {
    // Cargo's human-facing native paths and its file URLs may spell the drive
    // letter with different case. Other path components must match exactly.
    let mut a = actual.components();
    let mut b = expected.components();
    match (a.next(), b.next()) {
        (Some(Component::Prefix(a_prefix)), Some(Component::Prefix(b_prefix))) => {
            matches!((a_prefix.kind(), b_prefix.kind()),
                (std::path::Prefix::Disk(a), std::path::Prefix::Disk(b)) if a.eq_ignore_ascii_case(&b))
                && a.eq(b)
        }
        _ => false,
    }
}

fn bounded_entries(path: &Path) -> Option<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path).ok()? {
        if entries.len() == MAX_ENTRIES {
            return None;
        }
        entries.push(entry.ok()?.path());
    }
    entries.sort_unstable();
    Some(entries)
}

fn no_local_overrides(dir: &Path) -> Option<()> {
    let cargo = dir.join(".cargo");
    if !is_absent(&cargo)? {
        ordinary(&cargo, true)?;
        absent(&cargo.join("config"))?;
        absent(&cargo.join("config.toml"))?;
    }
    absent(&dir.join("rust-toolchain"))?;
    absent(&dir.join("rust-toolchain.toml"))
}

fn absent(path: &Path) -> Option<()> {
    is_absent(path)?.then_some(())
}

fn is_absent(path: &Path) -> Option<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Some(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(true),
        Err(_) => None,
    }
}

fn ordinary(path: &Path, directory: bool) -> Option<fs::Metadata> {
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
        || path.components().any(|component| match component {
            Component::Normal(part) => !safe_component(part.to_str()),
            Component::ParentDir | Component::CurDir => true,
            _ => false,
        })
    {
        return None;
    }
    for ancestor in path.ancestors().skip(1) {
        let metadata = fs::symlink_metadata(ancestor).ok()?;
        if !metadata.is_dir() || reparse(&metadata) {
            return None;
        }
    }
    let metadata = fs::symlink_metadata(path).ok()?;
    (!reparse(&metadata)
        && if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        })
    .then_some(metadata)
}

fn safe_component(part: Option<&str>) -> bool {
    part.is_some_and(|part| {
        !part.ends_with(['.', ' '])
            && !part
                .chars()
                .any(|c| c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    })
}

fn check_dlls(dir: &Path) -> Option<()> {
    bounded_entries(dir)?
        .iter()
        .all(|entry| {
            !entry
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
        })
        .then_some(())
}

fn valid_edition(edition: &str) -> bool {
    matches!(edition, "2015" | "2018" | "2021" | "2024")
}
