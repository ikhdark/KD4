use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use super::absent;
use super::BIN;
use super::bounded_entries;
use super::Coverage;
use super::frame;
use super::Hash;
use super::HOST;
use super::LIB;
use super::LOCKFILE;
use super::MANIFEST;
use super::MAX_TOOLCHAIN_BYTES;
use super::ordinary;
use super::plain_version;
use super::Snapshot;
use super::source;
use super::super::inventory;
use super::workspace;

#[derive(Clone, Debug)]
pub(super) struct Launch {
    pub(super) root: PathBuf,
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

/// Read-sharing only lets the native compiler read these files while holding
/// their byte identity against concurrent writers and replacements.
#[derive(Debug)]
pub(in crate::tools::source_path_repair) struct SourceLease {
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

pub(in crate::tools::source_path_repair) fn capture(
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
    pub(super) fn capture(&self) -> Option<Snapshot> {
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
