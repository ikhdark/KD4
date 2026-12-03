use crate::loader::plugin_source_exit_error;
use crate::loader::plugin_source_runner_error;
use crate::plugin_bundle_archive::unpack_plugin_bundle_tar_gz;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use sha2::Digest;
use sha2::Sha512;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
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
    let archive_path = acquire_npm_package(tempdir.path(), package, version, registry)?;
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

fn acquire_npm_package(
    destination: &Path,
    package: &str,
    version: Option<&str>,
    registry: Option<&str>,
) -> Result<PathBuf, String> {
    let (node, npm_cli) = npm_runtime(destination)?;
    let helper_path = destination.join("codex-npm-acquire.cjs");
    let mut helper = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&helper_path)
        .map_err(|err| format!("failed to prepare npm streaming helper: {err}"))?;
    helper
        .write_all(include_bytes!("npm_acquire.cjs"))
        .map_err(|err| format!("failed to write npm streaming helper: {err}"))?;
    drop(helper);

    let archive_path = destination.join("package.tgz");
    let mut command = Command::new(node);
    command
        .current_dir(destination)
        .arg(helper_path)
        .arg(npm_cli)
        .arg(&archive_path)
        .arg(NPM_PLUGIN_SOURCE_MAX_ARCHIVE_BYTES.to_string())
        .arg(npm_package_spec(package, version));
    if let Some(registry) = registry {
        command.arg(registry);
    }

    let operation = "npm package download";
    let output = crate::startup_sync::run_git_command_with_timeout(
        &mut command,
        operation,
        std::time::Duration::from_secs(60),
    )
    .map_err(|err| plugin_source_runner_error(operation, &err))?;
    if output.status.success() {
        Ok(archive_path)
    } else {
        Err(plugin_source_exit_error(operation, &output))
    }
}

/// Resolve the node/npm pair actually selected by the npm launcher. This also
/// works when npm.cmd selects an npm under the configured global prefix, or
/// when a version manager owns PATH. Never retry via an unbounded acquisition.
fn npm_runtime(destination: &Path) -> Result<(PathBuf, PathBuf), String> {
    let operation = "npm runtime discovery";
    let mut command = Command::new(npm_command());
    command.current_dir(destination).args([
        "--loglevel=verbose",
        "--color=false",
        "--logs-max=0",
        "--version",
    ]);
    let output = crate::startup_sync::run_git_command_with_timeout(
        &mut command,
        operation,
        std::time::Duration::from_secs(10),
    )
    .map_err(|err| plugin_source_runner_error(operation, &err))?;
    if !output.status.success() {
        return Err(plugin_source_exit_error(operation, &output));
    }

    let diagnostic = String::from_utf8_lossy(&output.stderr);
    let mut candidates = diagnostic.lines().filter_map(|line| {
        line.strip_prefix("npm verbose cli ")
            .or_else(|| line.strip_prefix("npm verb cli "))
    }).flat_map(|paths| {
        // npm prints the two paths separated by a space, without quoting.
        // Keep only an unambiguous pair of existing absolute paths.
        paths.match_indices(' ').filter_map(move |(separator, _)| {
            let node = Path::new(&paths[..separator]);
            let cli = Path::new(&paths[separator + 1..]);
            (node.is_absolute()
                && cli.is_absolute()
                && cli.file_name().is_some_and(|name| name == "npm-cli.js")
                && node.is_file()
                && cli.is_file()).then(|| (node.to_path_buf(), cli.to_path_buf()))
        })
    });
    match (candidates.next(), candidates.next()) {
        (Some(runtime), None) => Ok(runtime),
        _ => Err("the selected npm installation did not report a usable node/npm pair for bounded plugin downloads".to_string()),
    }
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
    let package_json = crate::manifest::read_manifest_text(&package_json_path).map_err(|err| {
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
