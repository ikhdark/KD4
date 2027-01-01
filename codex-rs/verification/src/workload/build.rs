//! Authenticate a Rust program's source dependencies before exercising it.
use super::identity::Identity;
use super::identity::endpoint;
use super::identity::identity;
use super::identity::path_key;
use super::sources::Program;
use super::*;
use crate::assurance::check_only;
use codex_file_system::file_change_time;
use codex_file_system::open_regular_file_for_read;
use codex_shell_command::launch::program_name;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

pub(super) const CARGO_JSON: &str = "--message-format=json";
const CRATE_ROOTS: [&str; 2] = ["src/lib.rs", "src/main.rs"];

#[derive(Deserialize)]
pub struct Build {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: Option<String>,
}

/// Build linkage is diagnostic, not source proof or permission to launch.
#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum BuildBinding {
    Ordinary,
    Unarmed {
        reason: UnarmedReason,
    },
    Armed,
    Unlinked {
        reason: UnlinkedReason,
    },
    PartiallyLinked {
        unlinked_inputs: Vec<String>,
        /// Changed after the program was built, so it may contain older content.
        outdated_inputs: Vec<String>,
    },
    Linked,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnarmedReason {
    CompilerPathNotAbsolute,
    CompilerUnreadable,
    CompilerNotExe,
    TargetNotExe,
    InvalidCompilerDigest,
    UnsupportedTarget,
    UnsupportedCommand,
    UnsupportedRustcFlags,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnlinkedReason {
    BuildFailed,
    RecipeMismatch,
    CargoOutputUnavailable,
    CargoProductUnproven,
    ProgramNotWritten,
    DependenciesUnproven,
    ProgramOlderThanInputs,
    NoInputLinked,
}

impl BuildBinding {
    pub(crate) fn armed(&self) -> bool {
        matches!(self, Self::Armed)
    }

    pub(super) fn unlinked(reason: UnlinkedReason) -> Self {
        Self::Unlinked { reason }
    }
}

enum Link {
    Rustc { entry: String, dep: Option<PathBuf> },
    Cargo { dep: PathBuf },
}

/// Changed files that the host has to see run. They need no declaration by the caller.
#[derive(Default)]
pub(crate) struct ChangedFiles {
    pub(crate) pins: Vec<Pin>,
    pub(crate) removed: Vec<String>,
}

impl ChangedFiles {
    pub(super) fn is_empty(&self) -> bool {
        self.pins.is_empty() && self.removed.is_empty()
    }
}

pub(crate) struct Prerequisite {
    pub feature: String,
    pub command: Build,
    target: String,
    pins: Vec<Pin>,
    pub(crate) changed: ChangedFiles,
    inputs: BTreeSet<String>,
    compiler: Pin,
    link: Link,
    armed: SystemTime,
}

fn is_exe(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

pub(super) fn written(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Cargo compares write times, and a copied file can keep an old one. Ask the
/// file system when this file last changed in any way.
fn unchanged_since(path: &str, program: SystemTime) -> bool {
    open_regular_file_for_read(Path::new(path))
        .and_then(|(file, _)| file_change_time(&file))
        .is_ok_and(|changed| changed <= program)
}

impl Build {
    pub(crate) fn prepare(
        self,
        binding: &Binding,
        pins: Vec<Pin>,
        changed: ChangedFiles,
        compiler: Pin,
    ) -> Result<Prerequisite, UnarmedReason> {
        let target = Path::new(&binding.target);
        if !is_exe(Path::new(&self.program)) {
            return Err(UnarmedReason::CompilerNotExe);
        }
        if !is_exe(target) {
            return Err(UnarmedReason::TargetNotExe);
        }
        if !valid_digest(&compiler.sha256) {
            return Err(UnarmedReason::InvalidCompilerDigest);
        }
        if binding.cases.iter().any(|case| check_only(&binding.target, &case.args)) {
            return Err(UnarmedReason::UnsupportedTarget);
        }
        let dep = target.with_extension("d");
        let link = match (program_name(&self.program).as_str(), self.args.as_slice()) {
            ("cargo" | "cargo-real", [verb, flags @ ..])
                if verb == "build" && flags.iter().any(|s| s == CARGO_JSON) =>
            {
                Link::Cargo { dep }
            }
            ("rustc", [entry, flags @ .., output, path])
                if Path::new(entry).is_absolute()
                    && entry.ends_with(".rs")
                    && output == "-o"
                    && path == &binding.target =>
            {
                let emit = format!("--emit=link,dep-info={}", dep.display());
                let mut link_dep = None;
                for flag in flags {
                    if flag == &emit {
                        link_dep = Some(dep.clone());
                    } else if !matches!(
                        flag.as_str(),
                        "--edition=2015" | "--edition=2018" | "--edition=2021" | "--edition=2024"
                    ) {
                        return Err(UnarmedReason::UnsupportedRustcFlags);
                    }
                }
                Link::Rustc {
                    entry: entry.clone(),
                    dep: link_dep,
                }
            }
            _ => return Err(UnarmedReason::UnsupportedCommand),
        };
        Ok(Prerequisite {
            feature: binding.feature.clone(),
            command: self,
            target: binding.target.clone(),
            pins,
            changed,
            inputs: binding.inputs.iter().cloned().collect(),
            compiler,
            link,
            armed: SystemTime::now(),
        })
    }
}

impl Prerequisite {
    pub(crate) fn launch_identity(&self) -> Identity {
        identity(json!([
            self.compiler, self.command.args, self.command.workdir, self.target, self.inputs
        ]))
    }

    pub(crate) fn link(
        self,
        session: &mut Session,
        observed: Observation,
        cancelled: impl Fn() -> bool,
    ) -> BuildBinding {
        if observed.exit_code != 0 {
            return BuildBinding::unlinked(UnlinkedReason::BuildFailed);
        }
        if self.feature != session.binding.feature
            || self.target != session.binding.target
            || !session.pins[1..].starts_with(&self.pins)
        {
            return BuildBinding::unlinked(UnlinkedReason::RecipeMismatch);
        }
        let target = Path::new(&self.target);
        let Some(program_written) = written(target) else {
            return BuildBinding::unlinked(UnlinkedReason::ProgramNotWritten);
        };
        // A repaired Rust workload may use a fresh disposable output path.
        // Compare the authenticated compiler, entry, flags and directory,
        // not rustc's transient output executable or dep-info path.
        let rustc_flags = match (&self.link, self.command.args.as_slice()) {
            (Link::Rustc { .. }, [_, flags @ .., _, _]) => Some(
                flags
                    .iter()
                    .filter(|flag| !flag.starts_with("--emit=link,dep-info="))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        let mut pins = vec![self.compiler];
        let (entry, dep, reused) = match self.link {
            Link::Rustc { entry, dep } => {
                // rustc reports no product. It replaces the program whenever it succeeds.
                if program_written < self.armed {
                    return BuildBinding::unlinked(UnlinkedReason::ProgramNotWritten);
                }
                (entry, dep, Reused::default())
            }
            Link::Cargo { dep } => {
                let Some(bytes) = observed.complete_stdout() else {
                    return BuildBinding::unlinked(UnlinkedReason::CargoOutputUnavailable);
                };
                let Some(product) = cargo_product(bytes, &self.target) else {
                    return BuildBinding::unlinked(UnlinkedReason::CargoProductUnproven);
                };
                (product.entry, Some(dep), product.reused)
            }
        };
        let linked = if let Some(dep) = dep {
            let Some((paths, pin)) = dependencies(&dep, &self.target, cancelled) else {
                return BuildBinding::unlinked(UnlinkedReason::DependenciesUnproven);
            };
            pins.push(pin);
            paths
        } else {
            BTreeSet::from([endpoint(&entry)])
        };
        let outdated = |path: &str| reused.predates(path, program_written);
        let build = identity(json!({
            "compiler": [path_key(&pins[0].path), pins[0].sha256],
            "workdir": self.command.workdir.as_deref().map(path_key),
            "entry": path_key(&entry),
            "rustc_flags": rustc_flags,
            "cargo_args": rustc_flags.is_none().then_some(&self.command.args),
        }));
        let needed = Needed {
            inputs: self.inputs,
            changed: self.changed,
        };
        let (program, binding) = needed.found_in(&linked, outdated, Some(entry), build);
        session.link_program(program, pins);
        binding
    }
}

/// The files that a run has to cover, declared by its author or known to the host.
pub(super) struct Needed {
    pub(super) inputs: BTreeSet<String>,
    pub(super) changed: ChangedFiles,
}

impl Needed {
    pub(super) fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.changed.is_empty()
    }

    /// Sort them by what is known about one program: the sources it was compiled from,
    /// and whether it may hold an older revision of one.
    pub(super) fn found_in(
        self,
        linked: &BTreeSet<PathBuf>,
        outdated: impl Fn(&str) -> bool,
        entry: Option<String>,
        identity: Identity,
    ) -> (Program, BuildBinding) {
        let contained = |path: &str| linked.contains(&endpoint(path));
        let mut inputs = BTreeSet::new();
        let mut unlinked_inputs = Vec::new();
        let mut outdated_inputs = Vec::new();
        for path in self.inputs {
            if !contained(&path) {
                unlinked_inputs.push(path);
            } else if outdated(&path) {
                outdated_inputs.push(path);
            } else {
                inputs.insert(path);
            }
        }
        let mut changed = Vec::new();
        for pin in self.changed.pins {
            if !contained(&pin.path) {
                continue;
            }
            if outdated(&pin.path) {
                outdated_inputs.push(pin.path);
            } else {
                changed.push(pin);
            }
        }
        let removed = self
            .changed
            .removed
            .into_iter()
            .filter(|path| package_contained(Path::new(path), linked))
            .collect::<BTreeSet<_>>();
        let nothing_linked = inputs.is_empty() && changed.is_empty() && removed.is_empty();
        let binding = if unlinked_inputs.is_empty() && outdated_inputs.is_empty() && !nothing_linked {
            BuildBinding::Linked
        } else if !nothing_linked {
            BuildBinding::PartiallyLinked {
                unlinked_inputs,
                outdated_inputs,
            }
        } else if !outdated_inputs.is_empty() {
            BuildBinding::unlinked(UnlinkedReason::ProgramOlderThanInputs)
        } else {
            BuildBinding::unlinked(UnlinkedReason::NoInputLinked)
        };
        let program = Program {
            entry,
            identity,
            inputs,
            changed,
            removed,
        };
        (program, binding)
    }
}

/// Whether the program was built from the package that a deleted file belonged to.
/// It then runs without that file. A deleted package leaves only its workspace.
pub(crate) fn package_contained(removed: &Path, linked: &BTreeSet<PathBuf>) -> bool {
    let removed = endpoint(removed);
    let Some(package) = removed
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("Cargo.toml").is_file())
    else {
        return false;
    };
    let roots = CRATE_ROOTS.map(|root| package.join(root));
    if roots.iter().any(|root| root.is_file()) {
        roots.iter().any(|root| linked.contains(root))
    } else {
        linked.iter().any(|path| path.starts_with(package))
    }
}

struct CargoProduct {
    entry: String,
    reused: Reused,
}

/// What Cargo found up to date and did not compile again. It compares write times,
/// and a copied file can keep an old one.
#[derive(Default)]
struct Reused {
    program: bool,
    /// One compiled file of each reused library, by the folder of its package.
    libraries: BTreeMap<PathBuf, PathBuf>,
}

impl Reused {
    /// Whether the compiled code may hold an older content of this file.
    fn predates(&self, path: &str, program: SystemTime) -> bool {
        if self.program {
            return !unchanged_since(path, program);
        }
        let library = endpoint(path).ancestors().find_map(|dir| self.libraries.get(dir)).and_then(|file| written(file));
        // A newer write time would have made Cargo compile every library that uses the file.
        library.is_some_and(|built| {
            written(Path::new(path)).is_some_and(|content| content <= built) && !unchanged_since(path, built)
        })
    }
}

// Cargo may retain `..` in an absolute --target-dir while Windows reports
// the executable without it. Compare only absolute names on this fallback;
// never open a path supplied by a build report or infer a working directory.
fn same_product(reported: &str, target: &str) -> bool {
    if same_path(reported, target) {
        return true;
    }
    if !Path::new(reported).is_absolute() || !Path::new(target).is_absolute() {
        return false;
    }
    matches!(
        (
            AbsolutePathBuf::from_absolute_path_checked(reported),
            AbsolutePathBuf::from_absolute_path_checked(target),
        ),
        (Ok(left), Ok(right)) if same_path(&left.to_string_lossy(), &right.to_string_lossy())
    )
}

// A successful cargo process could have built an entirely different binary.
fn cargo_product(bytes: &[u8], target: &str) -> Option<CargoProduct> {
    let mut product = None;
    let mut libraries = BTreeMap::new();
    let mut finished = false;
    for line in bytes.trim_ascii_end().split(|b| *b == b'\n') {
        let Ok(item) = serde_json::from_slice::<Value>(line) else {
            return None;
        };
        if finished {
            return None;
        }
        let artifact = item["reason"] == "compiler-artifact";
        if artifact && item["executable"].as_str().is_some_and(|s| same_product(s, target)) {
            if product.is_some() || item["target"]["kind"] != json!(["bin"]) {
                return None;
            }
            product = Some((item["target"]["src_path"].as_str()?.to_owned(), item["fresh"].as_bool()?));
        } else if artifact
            && item["fresh"] == true
            && item["target"]["kind"] != json!(["custom-build"])
            && let Some(package) = item["manifest_path"].as_str().and_then(|path| Path::new(path).parent())
            && let Some(file) = item["filenames"][0].as_str()
        {
            libraries.insert(endpoint(package), PathBuf::from(file));
        }
        finished = item["reason"] == "build-finished" && item["success"] == true;
    }
    let (entry, program) = product.filter(|_| finished)?;
    Some(CargoProduct { entry, reused: Reused { program, libraries } })
}

// The list lies beside its product, so the name of the file tells which rule is its own. Cargo can
// spell the folder in another way, with `..` or through a link. rustc leaves out the ending.
fn names_product(reported: &str, target: &str) -> bool {
    let lower = |name: Option<&std::ffi::OsStr>| name.map(|name| name.to_string_lossy().to_lowercase());
    let target = Path::new(target);
    lower(Path::new(reported).file_name()).is_some_and(|reported| {
        Some(&reported) == lower(target.file_name()).as_ref() || Some(&reported) == lower(target.file_stem()).as_ref()
    })
}

/// Without the `..` that a source such as `#[path = "../calc.rs"]` leaves in its name.
fn plain(path: PathBuf) -> PathBuf {
    if !path.components().any(|part| part == std::path::Component::ParentDir) {
        return path;
    }
    AbsolutePathBuf::from_absolute_path_checked(&path).map_or(path, |path| path.to_path_buf())
}

// Read only the product's sibling .d. No path in this report is opened.
// Accept absolute dependency tokens on the product's own makefile rule.
pub(crate) fn dependencies(
    path: &Path,
    target: &str,
    cancelled: impl Fn() -> bool,
) -> Option<(BTreeSet<PathBuf>, Pin)> {
    let mut linked = None;
    let pin = crate::recorded::lines(path, None, None, &cancelled, |_, line| {
        if let Some((product, deps)) = line.split_once(": ")
            && names_product(&product.replace("\\ ", " "), target)
        {
            if linked.is_some() {
                return Err("duplicate executable dependency rule".into());
            }
            let names = deps.replace("\\ ", "\0");
            linked = Some(
                names
                    .split_ascii_whitespace()
                    .map(|s| PathBuf::from(s.replace('\0', " ")))
                    .filter(|path| path.is_absolute())
                    .map(|path| endpoint(plain(path)))
                    .collect(),
            );
        }
        Ok(())
    })
    .ok()?;
    (pin["complete"] == true).then_some((
        linked?,
        Pin {
            path: path.to_str()?.into(),
            sha256: pin["prefix_sha256"].as_str()?.into(),
        },
    ))
}
