use crate::loader::plugin_source_exit_error;
use crate::loader::plugin_source_runner_error;
use crate::plugin_bundle_archive::unpack_plugin_bundle_tar_gz;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha512;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

const NPM_PLUGIN_SOURCE_STAGING_DIR: &str = "plugins/.marketplace-plugin-source-staging";
const NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES: u64 = 50 * 1024 * 1024;
const NPM_PLUGIN_SOURCE_MAX_EXTRACTED_BYTES: u64 = 250 * 1024 * 1024;
const NPM_PACKAGE_ARCHIVE_ROOT: &str = "package";

pub(crate) fn materialize_npm_plugin_source(
    codex_home: &Path,
    package: &str,
    version: Option<&str>,
    registry: Option<&str>,
) -> Result<(AbsolutePathBuf, TempDir, String), String> {
    let tempdir = npm_source_tempdir(codex_home)?;
    pack_npm_package(tempdir.path(), package, version, registry)?;
    let archive_path = find_npm_package_archive(tempdir.path())?;
    let archive_bytes = read_npm_package_archive(&archive_path)?;

    let extraction_root = tempdir.path().join("extracted");
    unpack_plugin_bundle_tar_gz(
        &archive_bytes,
        &extraction_root,
        NPM_PLUGIN_SOURCE_MAX_EXTRACTED_BYTES,
    )
    .map_err(|err| format!("failed to extract npm plugin package: {err}"))?;
    let plugin_root = extraction_root.join(NPM_PACKAGE_ARCHIVE_ROOT);
    if !plugin_root.is_dir() {
        return Err(format!(
            "npm pack completed without creating plugin package directory {}",
            plugin_root.display()
        ));
    }
    validate_npm_package_metadata(&plugin_root, package)?;
    let plugin_root = AbsolutePathBuf::try_from(plugin_root)
        .map_err(|err| format!("failed to resolve materialized plugin source path: {err}"))?;
    // Derive proof from the exact bounded archive bytes we validated and
    // extracted, without requesting npm pack's potentially large file listing.
    let integrity = format!("sha512-{}", STANDARD.encode(&Sha512::digest(&archive_bytes)[..]));
    Ok((plugin_root, tempdir, integrity))
}

pub(crate) fn npm_remote_plugin_integrity(
    codex_home: &Path,
    package: &str,
    version: Option<&str>,
    registry: Option<&str>,
) -> Option<String> {
    // Use the same npm config discovery context as pack. Npm may return an
    // array for a selector matching several releases; do not guess which
    // artifact pack would choose when the observation is not singular.
    let staging = npm_source_tempdir(codex_home).ok()?;
    let mut command = Command::new(npm_command());
    command
        .current_dir(staging.path())
        .args(["view", "--json", "--prefer-online"]);
    if let Some(registry) = registry {
        command.arg("--registry").arg(registry);
    }
    command
        .arg("--")
        .arg(npm_package_spec(package, version))
        .arg("dist.integrity");
    let output = crate::startup_sync::run_git_command_with_timeout(
        &mut command,
        "npm view plugin integrity",
        std::time::Duration::from_secs(15),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice::<String>(&output.stdout)
        .ok()
        .filter(|integrity| is_immutable_npm_integrity(integrity))
}

fn npm_source_tempdir(codex_home: &Path) -> Result<TempDir, String> {
    let staging_root = codex_home.join(NPM_PLUGIN_SOURCE_STAGING_DIR);
    fs::create_dir_all(&staging_root).map_err(|err| {
        format!(
            "failed to create marketplace plugin source staging directory {}: {err}",
            staging_root.display()
        )
    })?;
    tempfile::Builder::new()
        .prefix("marketplace-plugin-source-")
        .tempdir_in(&staging_root)
        .map_err(|err| {
            format!(
                "failed to create marketplace plugin source staging directory in {}: {err}",
                staging_root.display()
            )
        })
}

fn npm_package_spec(package: &str, version: Option<&str>) -> String {
    version.map_or_else(
        || package.to_string(),
        |version| format!("{package}@{version}"),
    )
}

fn is_immutable_npm_integrity(integrity: &str) -> bool {
    integrity
        .strip_prefix("sha512-")
        .filter(|digest| digest.len() == 88)
        .and_then(|digest| STANDARD.decode(digest).ok())
        .is_some_and(|digest| digest.len() == 64)
}

fn pack_npm_package(
    destination: &Path,
    package: &str,
    version: Option<&str>,
    registry: Option<&str>,
) -> Result<(), String> {
    let package_spec = npm_package_spec(package, version);
    let mut command = Command::new(npm_command());
    command
        .current_dir(destination)
        .arg("pack")
        .arg("--ignore-scripts")
        .arg("--pack-destination")
        .arg(destination);
    if let Some(registry) = registry {
        command.arg("--registry").arg(registry);
    }
    command.arg("--").arg(package_spec);

    let output = crate::startup_sync::run_git_command_with_timeout(
        &mut command,
        "npm pack",
        std::time::Duration::from_secs(60),
    )
    .map_err(|err| plugin_source_runner_error("npm pack", &err))?;
    if output.status.success() {
        return Ok(());
    }

    Err(plugin_source_exit_error("npm pack", &output))
}

fn find_npm_package_archive(destination: &Path) -> Result<PathBuf, String> {
    let entries = fs::read_dir(destination)
        .map_err(|err| format!("failed to read npm pack destination: {err}"))?;
    find_npm_package_archive_in(entries)
}

fn find_npm_package_archive_in(
    entries: impl IntoIterator<Item = io::Result<fs::DirEntry>>,
) -> Result<PathBuf, String> {
    let mut archives = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|err| format!("failed to read npm pack destination entry: {err}"))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("failed to inspect npm pack destination entry: {err}"))?;
        let path = entry.path();
        if file_type.is_file() && path.extension() == Some(OsStr::new("tgz")) {
            archives.push(path);
        }
    }
    if archives.len() != 1 {
        return Err(format!(
            "npm pack completed with {} package archives; expected exactly one",
            archives.len()
        ));
    }
    Ok(archives.remove(0))
}

fn read_npm_package_archive(archive_path: &Path) -> Result<Vec<u8>, String> {
    let archive = fs::File::open(archive_path)
        .map_err(|err| format!("failed to open npm package archive: {err}"))?;
    let archive_size = archive
        .metadata()
        .map_err(|err| format!("failed to inspect npm package archive: {err}"))?
        .len();
    if archive_size > NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES {
        return Err(format!(
            "npm package archive is {archive_size} bytes, exceeding maximum size of {NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES} bytes"
        ));
    }
    read_npm_package_archive_bytes(archive)
}

fn read_npm_package_archive_bytes(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read npm package archive: {err}"))?;
    if bytes.len() as u64 > NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES {
        return Err(format!(
            "npm package archive exceeds maximum size of {NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES} bytes"
        ));
    }
    Ok(bytes)
}

fn validate_npm_package_metadata(plugin_root: &Path, package: &str) -> Result<(), String> {
    #[derive(Deserialize)]
    struct NpmPackageMetadata {
        name: String,
    }

    let package_json_path = plugin_root.join("package.json");
    let package_json = fs::read_to_string(&package_json_path).map_err(|err| {
        format!(
            "failed to read npm plugin package metadata {}: {err}",
            package_json_path.display()
        )
    })?;
    let metadata: NpmPackageMetadata = serde_json::from_str(&package_json).map_err(|err| {
        format!(
            "failed to parse npm plugin package metadata {}: {err}",
            package_json_path.display()
        )
    })?;
    if metadata.name != package {
        return Err(format!(
            "npm plugin package name '{}' does not match requested package '{package}'",
            metadata.name
        ));
    }
    Ok(())
}

fn npm_command() -> &'static str {
    if cfg!(windows) { "npm.cmd" } else { "npm" }
}
