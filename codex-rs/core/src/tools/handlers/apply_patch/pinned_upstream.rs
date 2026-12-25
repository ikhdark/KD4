//! Only immutable build inputs supply pins. Never trust a caller's digest,
//! the patch, or a lockfile from the mutable target checkout.
use codex_apply_patch::{ApplyPatchAction, ApplyPatchFileChange};
use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::LazyLock;

const MAX_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;

struct Pin {
    destination: String,
    member_root: String,
    archive: String,
    sha256: String,
}

fn bootstrap_pin() -> Option<Pin> {
    // Use the same immutable upstream identity as the shipped build owner.
    let script = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/build/build-vendored-cargo.ps1"));
    let value = |prefix: &str| script.lines().find_map(|line| line.strip_prefix(prefix))?.strip_suffix('\'');
    let commit = value("$commit = '")?;
    let digest = value("$archiveDigest = '")?;
    let project = script.lines().find_map(|line| line.strip_prefix("$archiveName = \""))?
        .strip_suffix("-$commit.tar.gz\"")?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    Some(Pin {
        destination: project.into(),
        member_root: format!("{project}-{commit}"),
        archive: format!("{project}-{commit}.tar.gz"),
        sha256: digest.into(),
    })
}

static PINS: LazyLock<Vec<Pin>> = LazyLock::new(|| {
    #[derive(Deserialize)]
    struct Lock { package: Vec<Package> }
    #[derive(Deserialize)]
    struct Package {
        name: String,
        version: String,
        source: Option<String>,
        checksum: Option<String>,
    }

    let mut pins: Vec<_> = bootstrap_pin().into_iter().collect();
    // Official registry packages have an independently pinned archive hash
    // and a versioned member prefix. Git/path dependencies do not.
    if let Ok(lock) = toml::from_str::<Lock>(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"))) {
        for package in lock.package {
            if package.source.as_deref() != Some("registry+https://github.com/rust-lang/crates.io-index") { continue; }
            let Some(sha256) = package.checksum else { continue; };
            let stem = format!("{}-{}", package.name, package.version);
            pins.push(Pin {
                destination: stem.clone(),
                archive: format!("{stem}.crate"),
                member_root: stem,
                sha256,
            });
        }
    }
    pins
});

fn resolve(root: &PathUri, path: &PathUri) -> Option<(PathUri, String, &'static Pin)> {
    let vendor = root.join("third_party").ok()?;
    if !path.starts_with(&vendor) { return None; }
    let mut components = Vec::new();
    for part in path.ancestors().take_while(|part| part != &vendor) {
        let name = part.basename()?;
        if name.is_empty() || name.ends_with(['.', ' ']) || name.contains(['/', '\\', ':']) { return None; }
        components.push(name);
    }
    let destination = components.pop()?;
    if components.is_empty() { return None; }
    let pin = PINS.iter().find(|pin| pin.destination == destination)?;
    components.reverse();
    let member = format!("{}/{}", pin.member_root, components.join("/"));
    let archive = root.join(&format!(".scratch/{}", pin.archive)).ok()?;
    Some((archive, member, pin))
}

pub(super) async fn preserves_pinned_upstream(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> bool {
    let Some((path, ApplyPatchFileChange::Add { content })) = action.changes().iter().next() else {
        return false;
    };
    if !action.is_single_creation(path, content) || content.len() > MAX_ARCHIVE_BYTES { return false; }
    if !action.mutation_endpoints().all(|(requested, actual)| requested == actual) { return false; }
    let Some((archive, member, pin)) = action.cwd.ancestors().find_map(|root| resolve(&root, path))
        else { return false; };
    let Ok(Some(bytes)) = fs.read_file_bounded(&archive, MAX_ARCHIVE_BYTES, Some(sandbox)).await
        else { return false; };
    let expected = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        if hex::encode(Sha256::digest(&bytes)) != pin.sha256 { return false; }
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let Ok(entries) = archive.entries() else { return false; };
        let mut found = false;
        for entry in entries {
            let Ok(entry) = entry else { return false; };
            if entry.path_bytes().as_ref() != member.as_bytes() { continue; }
            if found || !entry.header().entry_type().is_file() || entry.size() != expected.len() as u64 {
                return false;
            }
            let mut source = Vec::new();
            if entry.take(expected.len() as u64).read_to_end(&mut source).is_err() || source != expected {
                return false;
            }
            found = true;
        }
        found
    }).await.unwrap_or(false)
}
