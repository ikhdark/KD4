//! What the programs of an installed KD4 build were made from, by the receipt that the
//! publisher installed beside them. A session on a new build can then run a program that
//! is already there, and needs no build of its own.
use super::build::BuildBinding;
use super::build::ChangedFiles;
use super::build::Needed;
use super::build::UnlinkedReason;
use super::build::dependencies;
use super::build::package_contained;
use super::build::written;
use super::identity::endpoint;
use super::identity::identity;
use super::identity::path_key;
use super::*;
use std::path::Path;
use std::path::PathBuf;

const RECEIPT_NAME: &str = "build-receipt.json";
const RECEIPT_VERSION: u64 = 1;
const MAX_RECEIPT_BYTES: u64 = 32 * 1024 * 1024;

/// Written by scripts/install/publish-local-codex.ps1 after a successful build.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    version: u64,
    exit_code: i64,
    source_root: String,
    /// Digests by path below the source root, with forward slashes.
    source_files: BTreeMap<String, String>,
    binaries: Vec<Binary>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Binary {
    name: String,
    sha256: String,
    /// Where Cargo wrote the program. Its dependency list stays there.
    cargo_path: String,
}

struct InstalledProgram {
    name: String,
    sha256: String,
    linked: BTreeSet<PathBuf>,
}

/// The programs of one installed build and the exact sources they were made from.
pub struct Installed {
    receipt: Pin,
    root: PathBuf,
    sources: BTreeMap<String, String>,
    programs: Vec<InstalledProgram>,
}

/// The receipt of the build that installed this program, if there is one.
pub(crate) fn receipt_beside(program: &Path) -> Option<PathBuf> {
    let receipt = program.with_file_name(RECEIPT_NAME);
    receipt.is_file().then_some(receipt)
}

impl Installed {
    /// Read the build that this program was installed with. A program is left out when
    /// a later build has replaced its dependency list.
    pub fn beside(program: &Path, cancelled: impl Fn() -> bool) -> Option<Self> {
        let path = receipt_beside(program)?;
        if std::fs::metadata(&path).ok()?.len() > MAX_RECEIPT_BYTES {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let receipt: Receipt = serde_json::from_slice(&bytes).ok()?;
        if receipt.version != RECEIPT_VERSION || receipt.exit_code != 0 {
            return None;
        }
        let recorded = written(&path)?;
        let programs = receipt
            .binaries
            .into_iter()
            .filter_map(|binary| {
                let list = Path::new(&binary.cargo_path).with_extension("d");
                if written(&list)? > recorded {
                    return None;
                }
                let (linked, _) = dependencies(&list, &binary.cargo_path, &cancelled)?;
                Some(InstalledProgram {
                    name: binary.name,
                    sha256: binary.sha256,
                    linked,
                })
            })
            .collect();
        Some(Self {
            receipt: Pin {
                path: path.to_str()?.to_owned(),
                sha256: hex::encode(sha2::Sha256::digest(&bytes)),
            },
            root: endpoint(&receipt.source_root),
            sources: receipt.source_files,
            programs,
        })
    }

    /// A build receipt can list several programs. A run covers only the one that started.
    pub(crate) fn keep_binary(&mut self, sha256: &str) {
        self.programs.retain(|program| program.sha256.eq_ignore_ascii_case(sha256));
    }

    /// The content of this file that the build was made from.
    fn recorded(&self, path: impl AsRef<Path>) -> Option<&str> {
        let path = endpoint(path);
        let name = path.strip_prefix(&self.root).ok()?.to_str()?;
        self.sources.get(&name.replace('\\', "/")).map(String::as_str)
    }

    /// Whether an installed program was compiled from this file with this content.
    pub fn contains(&self, path: &Path, sha256: &str) -> bool {
        self.recorded(path) == Some(sha256)
            && self.programs.iter().any(|program| program.linked.contains(&endpoint(path)))
    }

    /// Whether the build was made while this file existed.
    pub fn lists(&self, path: &Path) -> bool {
        self.recorded(path).is_some()
    }

    /// The programs that contain this file, or that will once it is built: a new file
    /// belongs to the programs of its package. A script belongs to none.
    pub fn programs_of(&self, path: &Path) -> impl Iterator<Item = &str> {
        let known = self.lists(path);
        let owns = move |program: &&InstalledProgram| match known {
            true => program.linked.contains(&endpoint(path)),
            false => package_contained(path, &program.linked),
        };
        self.programs.iter().filter(owns).map(|program| program.name.as_str())
    }
}

/// Credit a run of an installed program with the needed files that it was made from.
/// Says nothing when the run needs none of them.
pub(crate) fn link(
    session: &mut Session,
    mut changed: ChangedFiles,
    cancelled: impl Fn() -> bool,
) -> Option<BuildBinding> {
    let installed = Installed::beside(Path::new(&session.binding.target), cancelled);
    let Some(mut installed) = installed else {
        return (!changed.is_empty()).then(|| BuildBinding::unlinked(UnlinkedReason::DependenciesUnproven));
    };
    // Other declared inputs, such as a recording, are not sources of the program.
    let source = |path: &&String| installed.recorded(path).is_some();
    // It was built without a deleted file only if the receipt does not list that file.
    changed.removed.retain(|path| installed.recorded(path).is_none());
    let needed = Needed {
        inputs: session.binding.inputs.iter().filter(source).cloned().collect(),
        changed,
    };
    if needed.is_empty() {
        return None;
    }
    installed.keep_binary(&session.pins[0].sha256);
    let Some(program) = installed.programs.first() else {
        return Some(BuildBinding::unlinked(UnlinkedReason::DependenciesUnproven));
    };
    let current = session
        .pins
        .iter()
        .chain(&needed.changed.pins)
        .map(|pin| (endpoint(&pin.path), pin.sha256.clone()))
        .collect::<BTreeMap<_, _>>();
    let outdated = |path: &str| current.get(&endpoint(path)).map(String::as_str) != installed.recorded(path);
    let program_identity = identity(json!({"installed": path_key(&session.binding.target)}));
    let (program, binding) = needed.found_in(&program.linked, outdated, None, program_identity);
    session.link_program(program, vec![installed.receipt]);
    Some(binding)
}
