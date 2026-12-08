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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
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

#[path = "rust_cargo_workspace.rs"]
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
struct Launch {
    root: PathBuf,
    program: PathBuf,
    cargo_home: PathBuf,
    affected: BTreeSet<String>,
    context: Hash,
    selection: Selection,
}

#[derive(Clone, Copy, Debug)]
enum Selection {
    Standalone { bins: bool },
    Workspace { examples: bool },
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

/// Read-sharing only lets the native compiler read these files while holding
/// their byte identity against concurrent writers and replacements.
#[derive(Debug)]
pub(super) struct SourceLease {
    _files: Vec<fs::File>,
}

impl SourceLease {
    #[cfg(windows)]
    fn acquire(paths: impl IntoIterator<Item = PathBuf>) -> Option<Self> {
        use std::os::windows::fs::OpenOptionsExt;

        let mut files = Vec::new();
        for path in paths {
            ordinary(&path, false)?;
            // FILE_SHARE_READ; deny writes and deletes while this handle lives.
            files.push(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(path)
                    .ok()?,
            );
        }
        Some(Self { _files: files })
    }

    #[cfg(not(windows))]
    fn acquire(_paths: impl IntoIterator<Item = PathBuf>) -> Option<Self> {
        None
    }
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

pub(super) fn capture(
    root: &Path,
    command: &[String],
    effective_env: &HashMap<String, String>,
    affected: &BTreeSet<String>,
) -> Option<(Snapshot, SourceLease)> {
    if !cfg!(windows) {
        return None;
    }
    let (program, args) = command.split_first()?;
    let (subcommand, flags) = args.split_first()?;
    if subcommand != "check" {
        return None;
    }
    let selection = Selection::parse(flags)?;
    let program = PathBuf::from(program);
    let effective_env = ordered_env(effective_env)?;
    let cargo_home = environment(&program, &effective_env)?;
    let context = serde_json::to_vec(&(command, effective_env)).ok()?;
    let launch = Launch {
        root: root.to_path_buf(),
        program,
        cargo_home,
        affected: affected.clone(),
        context: Sha256::digest(context).into(),
        selection,
    };
    let paths = match selection {
        Selection::Standalone { bins } => [
            Some(MANIFEST),
            Some(LOCKFILE),
            Some(LIB),
            bins.then_some(BIN),
        ]
        .into_iter()
        .flatten()
        .map(|relative| root.join(relative))
        .collect(),
        Selection::Workspace { .. } => workspace::Source::capture(root, affected)?.paths(root),
    };
    let lease = SourceLease::acquire(paths.iter().cloned())?;
    let snapshot = launch.capture()?;
    if let Coverage::Workspace(coverage) = &snapshot.coverage
        && coverage.paths(root) != paths
    {
        return None;
    }
    Some((snapshot, lease))
}

impl Selection {
    fn parse(flags: &[String]) -> Option<Self> {
        let flags_set: BTreeSet<_> = flags.iter().map(String::as_str).collect();
        let required = ["--locked", "--offline", "--message-format=json", "--lib"];
        if flags_set.len() != flags.len() || !required.iter().all(|flag| flags_set.contains(flag)) {
            return None;
        }
        let extra: BTreeSet<_> = flags_set
            .into_iter()
            .filter(|flag| !required.contains(flag))
            .collect();
        match extra.len() {
            0 => Some(Self::Standalone { bins: false }),
            1 if extra.contains("--bins") => Some(Self::Standalone { bins: true }),
            3 | 4
                if ["--all-features", "--bins", "--workspace"]
                    .iter()
                    .all(|flag| extra.contains(flag))
                    && (extra.len() == 3 || extra.contains("--examples")) =>
            {
                Some(Self::Workspace {
                    examples: extra.contains("--examples"),
                })
            }
            _ => None,
        }
    }
}

impl Launch {
    fn capture(&self) -> Option<Snapshot> {
        let (coverage, source_revision) = match self.selection {
            Selection::Standalone { bins } => {
                let source = source(&self.root, &self.affected)?;
                if source.has_bin != bins {
                    return None;
                }
                (
                    Coverage::Standalone {
                        package_name: source.package.name,
                        package_version: source.package.version,
                        edition: source.package.edition,
                        has_bin: bins,
                    },
                    source.revision,
                )
            }
            Selection::Workspace { examples } => {
                let source = workspace::Source::capture(&self.root, &self.affected)?;
                if source.has_examples() && !examples {
                    return None;
                }
                let revision = source.revision;
                (Coverage::Workspace(source), revision)
            }
        };
        ordinary(&self.cargo_home, true)?;
        absent(&self.cargo_home.join("config"))?;
        absent(&self.cargo_home.join("config.toml"))?;
        let toolchain = toolchain(&self.program)?;
        let mut digest = Sha256::new();
        frame(
            &mut digest,
            match self.selection {
                Selection::Standalone { .. } => b"managed-rust-cargo-proof-v1".as_slice(),
                Selection::Workspace { .. } => b"managed-rust-cargo-workspace-proof-v1".as_slice(),
            },
        );
        frame(&mut digest, self.root.to_str()?.as_bytes());
        frame(&mut digest, self.cargo_home.to_str()?.as_bytes());
        frame(&mut digest, &self.context);
        frame(&mut digest, &source_revision);
        frame(&mut digest, &toolchain);
        for path in &self.affected {
            frame(&mut digest, path.as_bytes());
        }
        Some(Snapshot {
            launch: self.clone(),
            coverage,
            revision: digest.finalize().into(),
        })
    }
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
        if let Coverage::Workspace(coverage) = &self.coverage {
            return coverage.accept(&self.launch.root, stdout);
        }
        let Coverage::Standalone { has_bin, .. } = &self.coverage else {
            return false;
        };
        let mut artifacts = BTreeSet::new();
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
                    let Some(target) = self.target(&unit) else {
                        return false;
                    };
                    if fresh
                        || profile.test
                        || !features.is_empty()
                        || filenames.len() != 1
                        || !self.metadata_path(&filenames[0])
                        || !artifacts.insert(target)
                    {
                        return false;
                    }
                }
                CargoMessage::CompilerMessage { unit, message } => {
                    if self.target(&unit).is_none()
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
        finished && artifacts.len() == if *has_bin { 2 } else { 1 }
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

fn source(root: &Path, affected: &BTreeSet<String>) -> Option<Source> {
    ordinary(root, true)?;
    // Cargo discovers enclosing manifests even without an explicit workspace
    // argument. Do not infer that an inaccessible ancestor has no settings.
    for ancestor in root.ancestors() {
        no_cargo_directory_config(ancestor)?;
        absent(&ancestor.join("rust-toolchain"))?;
        absent(&ancestor.join("rust-toolchain.toml"))?;
        if ancestor != root {
            absent(&ancestor.join(MANIFEST))?;
        }
    }
    for path in ["build.rs", "examples", "tests", "benches"] {
        absent(&root.join(path))?;
    }
    // Avoid project-local DLL shadowing during direct Windows execution; the
    // mutable artifact directory itself must not redirect the default output.
    for entry in bounded_entries(root)? {
        if entry
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
        {
            return None;
        }
    }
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
        || !matches!(package.edition.as_str(), "2015" | "2018" | "2021" | "2024")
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
    let Some(tree) = parser.parse_with_options(
        &mut |offset, _| &source.as_bytes()[offset..],
        None,
        Some(ParseOptions::new().progress_callback(&mut stop)),
    ) else {
        return None;
    };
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

fn environment(program: &Path, env: &BTreeMap<String, &str>) -> Option<PathBuf> {
    let cargo_home = PathBuf::from(*env.get("CARGO_HOME")?);
    let sibling = program.parent()?.join("rustc.exe");
    if Path::new(*env.get("RUSTC")?) != sibling {
        return None;
    }
    for (key, value) in env {
        match key.as_str() {
            "CARGO_HOME"
            | "RUSTC"
            | "RUST_LOG"
            | "RUST_TEST_THREADS"
            | "CARGO_BUILD_JOBS"
            | "CARGO_TERM_COLOR"
            | "CARGO_TERM_PROGRESS_WHEN" => {}
            "RUSTUP_HOME" => {
                if Path::new(value) != rustup_home()? {
                    return None;
                }
            }
            "PATH" | "SYSTEMROOT" | "WINDIR" => {
                // Do not admit a caller-selected DLL search path or system root.
                if std::env::var_os(key).as_deref() != Some(std::ffi::OsStr::new(value)) {
                    return None;
                }
            }
            key if key.starts_with("CARGO")
                || key.starts_with("RUST")
                || key.starts_with("__CARGO")
                || key.starts_with("__RUST") =>
            {
                return None;
            }
            _ => {}
        }
    }
    Some(cargo_home)
}

fn ordered_env(env: &HashMap<String, String>) -> Option<BTreeMap<String, &str>> {
    let mut ordered = BTreeMap::new();
    for (key, value) in env {
        if key.is_empty()
            || !key.is_ascii()
            || key
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b'=')
            || value.contains('\0')
            || ordered
                .insert(key.to_ascii_uppercase(), value.as_str())
                .is_some()
        {
            return None;
        }
    }
    Some(ordered)
}

fn rustup_home() -> Option<PathBuf> {
    // Trust the host tool installation, never the invocation's own RUSTUP_HOME.
    std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".rustup")))
}

fn toolchain(program: &Path) -> Option<Hash> {
    let bin = program.parent()?;
    let toolchain = bin.parent()?;
    let rustup = rustup_home()?.join("toolchains");
    if program.file_name()?.to_str()? != "cargo.exe"
        || bin.file_name()?.to_str()? != "bin"
        || toolchain.parent()? != rustup
    {
        return None;
    }
    let label = toolchain.file_name()?.to_str()?;
    let channel = label.strip_suffix(HOST)?.strip_suffix('-')?;
    if !matches!(channel, "stable" | "beta" | "nightly") && !plain_version(channel) {
        return None;
    }
    ordinary(bin, true)?;
    let rustlib = toolchain.join("lib").join("rustlib");
    let stdlib = rustlib.join(HOST).join("lib");
    ordinary(&stdlib, true)?;

    let mut paths = vec![
        program.to_path_buf(),
        bin.join("rustc.exe"),
        rustlib.join("manifest-cargo-".to_owned() + HOST),
        rustlib.join("manifest-rustc-".to_owned() + HOST),
        rustlib.join("manifest-rust-std-".to_owned() + HOST),
    ];
    paths.extend(bounded_entries(bin)?.into_iter().filter(|path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"))
    }));
    let library_files = bounded_entries(&stdlib)?;
    if library_files.is_empty() {
        return None;
    }
    paths.extend(library_files);
    paths.sort_unstable();
    let mut budget = MAX_TOOLCHAIN_BYTES;
    let mut digest = Sha256::new();
    for path in paths {
        let metadata = ordinary(&path, false)?;
        budget = budget.checked_sub(metadata.len())?;
        frame(&mut digest, path.to_str()?.as_bytes());
        frame(&mut digest, &inventory::diagnostic_program_hash(&path)?);
    }
    Some(digest.finalize().into())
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

fn no_cargo_directory_config(dir: &Path) -> Option<()> {
    let cargo = dir.join(".cargo");
    if !is_absent(&cargo)? {
        ordinary(&cargo, true)?;
        absent(&cargo.join("config"))?;
        absent(&cargo.join("config.toml"))?;
    }
    Some(())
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

fn reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
