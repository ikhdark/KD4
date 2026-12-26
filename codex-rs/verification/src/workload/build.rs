//! Authenticate a fresh Rust executable's source dependencies before exercising it.
use super::identity::identity;
use super::identity::path_key;
use super::sources::absent;
use super::*;
use crate::assurance::CommandScope;
use crate::assurance::command_scope;
use crate::assurance::tool_name;
use std::path::Path;
use std::path::PathBuf;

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
    Unarmed { reason: UnarmedReason },
    Armed,
    Unlinked { reason: UnlinkedReason },
    PartiallyLinked { unlinked_inputs: Vec<String> },
    Linked,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnarmedReason {
    CompilerPathNotAbsolute,
    CompilerUnreadable,
    CompilerNotExe,
    TargetNotExe,
    TargetNotAbsent,
    InvalidCompilerDigest,
    UnsupportedTarget,
    DependencyFileNotAbsent,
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
    DependenciesUnproven,
    NoDeclaredInputLinked,
}

impl BuildBinding {
    pub(crate) fn armed(&self) -> bool {
        matches!(self, Self::Armed)
    }

    fn unlinked(reason: UnlinkedReason) -> Self {
        Self::Unlinked { reason }
    }
}

enum Link {
    Entry(String),
    Rustc(String, PathBuf),
    Cargo(PathBuf),
}

pub(crate) struct Prerequisite {
    pub feature: String,
    pub command: Build,
    target: String,
    pins: Vec<Pin>,
    inputs: BTreeSet<String>,
    absent: Vec<String>,
    compiler: Pin,
    link: Link,
}

fn is_exe(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

impl Build {
    pub(crate) fn prepare(
        self,
        binding: &Binding,
        pins: Vec<Pin>,
        compiler: Pin,
    ) -> Result<Prerequisite, UnarmedReason> {
        let target = Path::new(&binding.target);
        if !is_exe(Path::new(&self.program)) {
            return Err(UnarmedReason::CompilerNotExe);
        }
        if !is_exe(target) {
            return Err(UnarmedReason::TargetNotExe);
        }
        if !absent(target) {
            return Err(UnarmedReason::TargetNotAbsent);
        }
        if !valid_digest(&compiler.sha256) {
            return Err(UnarmedReason::InvalidCompilerDigest);
        }
        if binding.cases.iter().any(|case| {
            command_scope(&binding.target, &case.args) != CommandScope::Unclassified
        }) {
            return Err(UnarmedReason::UnsupportedTarget);
        }
        let dep = target.with_extension("d");
        let link = match (tool_name(&self.program).as_str(), self.args.as_slice()) {
            ("cargo" | "cargo-real", [verb, flags @ ..])
                if verb == "build" && flags.iter().any(|s| s == "--message-format=json") =>
            {
                if !absent(&dep) {
                    return Err(UnarmedReason::DependencyFileNotAbsent);
                }
                Link::Cargo(dep)
            }
            ("rustc", [entry, flags @ .., output, path])
                if Path::new(entry).is_absolute()
                    && entry.ends_with(".rs")
                    && output == "-o"
                    && path == &binding.target =>
            {
                let emit = format!("--emit=link,dep-info={}", dep.display());
                let mut link = Link::Entry(entry.clone());
                for flag in flags {
                    if flag == &emit {
                        if !absent(&dep) {
                            return Err(UnarmedReason::DependencyFileNotAbsent);
                        }
                        link = Link::Rustc(entry.clone(), dep.clone());
                    } else if !matches!(
                        flag.as_str(),
                        "--edition=2015" | "--edition=2018" | "--edition=2021" | "--edition=2024"
                    ) {
                        return Err(UnarmedReason::UnsupportedRustcFlags);
                    }
                }
                link
            }
            _ => return Err(UnarmedReason::UnsupportedCommand),
        };
        Ok(Prerequisite {
            feature: binding.feature.clone(),
            command: self,
            target: binding.target.clone(),
            pins,
            inputs: binding.inputs.iter().cloned().collect(),
            absent: binding.absent.clone(),
            compiler,
            link,
        })
    }
}

impl Prerequisite {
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
            || self.absent != session.binding.absent
            || !session.pins[1..].starts_with(&self.pins)
        {
            return BuildBinding::unlinked(UnlinkedReason::RecipeMismatch);
        }
        // A repaired Rust workload may use a fresh disposable output path.
        // Compare the authenticated compiler, entry, flags and directory,
        // not rustc's transient output executable or dep-info path.
        let rustc_flags = match (&self.link, self.command.args.as_slice()) {
            (Link::Entry(_) | Link::Rustc(_, _), [_, flags @ .., _, _]) => Some(
                flags
                    .iter()
                    .filter(|flag| !flag.starts_with("--emit=link,dep-info="))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        let mut pins = vec![self.compiler];
        let (entry, dep) = match self.link {
            Link::Entry(path) => (path, None),
            Link::Rustc(entry, path) => (entry, Some(path)),
            Link::Cargo(path) => {
                let Some(bytes) = observed.complete_stdout() else {
                    return BuildBinding::unlinked(UnlinkedReason::CargoOutputUnavailable);
                };
                let Some(entry) = cargo_product(bytes, &self.target) else {
                    return BuildBinding::unlinked(UnlinkedReason::CargoProductUnproven);
                };
                (entry, Some(path))
            }
        };
        let linked = if let Some(dep) = dep {
            let Some((paths, pin)) = dependencies(&dep, &self.target, cancelled) else {
                return BuildBinding::unlinked(UnlinkedReason::DependenciesUnproven);
            };
            pins.push(pin);
            paths
        } else {
            BTreeSet::from([PathBuf::from(&entry)])
        };
        let sources: BTreeSet<_> = self
            .pins
            .into_iter()
            .map(|pin| pin.path)
            .filter(|path| linked.contains(Path::new(path)))
            .collect();
        let input_count = self.inputs.len();
        let unlinked_inputs: Vec<_> = self
            .inputs
            .into_iter()
            .filter(|path| !sources.contains(path))
            .collect();
        let build = identity(json!({
            "compiler": [path_key(&pins[0].path), pins[0].sha256],
            "workdir": self.command.workdir.as_deref().map(path_key),
            "entry": path_key(&entry),
            "rustc_flags": rustc_flags,
            "cargo_args": rustc_flags.is_none().then_some(&self.command.args),
        }));
        session.link_build(entry, sources, pins, build);
        match (unlinked_inputs.len() == input_count, unlinked_inputs.is_empty()) {
            (true, _) => BuildBinding::unlinked(UnlinkedReason::NoDeclaredInputLinked),
            (false, false) => BuildBinding::PartiallyLinked { unlinked_inputs },
            (false, true) => BuildBinding::Linked,
        }
    }
}

// A successful cargo process could have built an entirely different binary.
fn cargo_product(bytes: &[u8], target: &str) -> Option<String> {
    let mut product = None;
    let mut finished = false;
    for line in bytes.trim_ascii_end().split(|b| *b == b'\n') {
        let Ok(item) = serde_json::from_slice::<Value>(line) else {
            return None;
        };
        if finished {
            return None;
        }
        if item["reason"] == "compiler-artifact"
            && item["executable"]
                .as_str()
                .is_some_and(|s| same_path(s, target))
        {
            if product.is_some()
                || item["fresh"] != false
                || item["target"]["kind"] != json!(["bin"])
            {
                return None;
            }
            product = Some(item["target"]["src_path"].as_str()?.to_owned());
        }
        finished = item["reason"] == "build-finished" && item["success"] == true;
    }
    product.filter(|_| finished)
}

// Read only the newly generated sibling .d. No path in this report is opened.
// Accept absolute dependency tokens on the exact executable's makefile rule.
fn dependencies(
    path: &Path,
    target: &str,
    cancelled: impl Fn() -> bool,
) -> Option<(BTreeSet<PathBuf>, Pin)> {
    let mut linked = None;
    let pin = crate::recorded::lines(path, None, &cancelled, |_, line| {
        if let Some((product, deps)) = line.split_once(": ")
            && same_path(&product.replace("\\ ", " "), target)
        {
            if linked.is_some() {
                return Err("duplicate executable dependency rule".into());
            }
            let names = deps.replace("\\ ", "\0");
            linked = Some(
                names
                    .split_ascii_whitespace()
                    .map(|s| s.replace('\0', " "))
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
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
