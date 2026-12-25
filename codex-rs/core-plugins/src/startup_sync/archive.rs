use super::Deadline;
use super::Refresh;
use super::SyncError;
use super::activate_curated_repo;
use super::committed_revision;
use super::curated_plugins_repo_path;
use super::ensure_marketplace_manifest_exists;
use super::lock_publication_until;
use codex_http_client::RouteAwareClientPool;
use codex_http_client::RouteAwareRequestBuilder;
use serde::Deserialize;
use std::future::Future;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use zip::ZipArchive;

const GITHUB_API_ACCEPT_HEADER: &str = "application/vnd.github+json";
const GITHUB_API_VERSION_HEADER: &str = "2022-11-28";

const OPENAI_PLUGINS_OWNER: &str = "openai";
const OPENAI_PLUGINS_REPO: &str = "plugins";

const CURATED_PLUGINS_BACKUP_ARCHIVE_FALLBACK_VERSION: &str = "export-backup";

const CURATED_PLUGINS_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(30);
const CURATED_PLUGINS_MAX_ARCHIVE_BYTES: usize = 50 * 1024 * 1024;
const CURATED_PLUGINS_MAX_EXTRACTED_BYTES: u64 = 250 * 1024 * 1024;
const CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES: usize = 20_000;

const DOWNLOADING_EXPORT_ARCHIVE: &str = "downloading the curated plugins export archive";
const EXTRACTING_ARCHIVE: &str = "extracting the curated plugins archive";

#[derive(Debug, Deserialize)]
struct GitHubRepositorySummary {
    default_branch: String,
}

#[derive(Debug, Deserialize)]
struct GitHubGitRefSummary {
    object: GitHubGitRefObject,
}

#[derive(Debug, Deserialize)]
struct GitHubGitRefObject {
    sha: String,
}

#[derive(Debug, Deserialize)]
struct CuratedPluginsBackupArchiveResponse {
    download_url: String,
}

pub(super) fn sync_openai_plugins_repo_via_http(
    refresh: &Refresh<'_>,
    api_base_url: &str,
    http_clients: &RouteAwareClientPool,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let runtime = curated_sync_runtime(refresh.deadline)?;
    let remote_sha = run_curated_http(
        &runtime,
        refresh.deadline,
        "looking up the curated plugins revision",
        fetch_curated_repo_remote_sha(http_clients, api_base_url, refresh.deadline),
    )?;
    {
        let _publication = lock_publication_until(refresh.home, false, refresh.deadline)?;
        if committed_revision(refresh.home)?.as_deref() == Some(remote_sha.as_str()) {
            return Ok(remote_sha);
        }
    }

    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    let zipball_bytes = run_curated_http(
        &runtime,
        refresh.deadline,
        "downloading the curated plugins archive",
        async {
            fetch_curated_repo_zipball(http_clients, api_base_url, &remote_sha)
                .await
                .map_err(SyncError::Transport)
        },
    )?;
    extract_zipball_to_dir(&zipball_bytes, staged_repo_dir.path(), refresh.deadline)?;
    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    activate_curated_repo(refresh, staged_repo_dir, &remote_sha)
}

pub(super) fn sync_openai_plugins_repo_via_backup_archive(
    refresh: &Refresh<'_>,
    backup_archive_api_url: &str,
    http_clients: &RouteAwareClientPool,
) -> Result<String, SyncError> {
    let repo_path = curated_plugins_repo_path(refresh.home);
    let runtime = curated_sync_runtime(refresh.deadline)?;
    let staged_repo_dir = refresh.prepare_staging(&repo_path)?;
    let zipball_bytes = run_curated_http(
        &runtime,
        refresh.deadline,
        DOWNLOADING_EXPORT_ARCHIVE,
        fetch_curated_repo_backup_archive_zip(backup_archive_api_url, http_clients, refresh.deadline),
    )?;
    extract_zipball_to_dir(&zipball_bytes, staged_repo_dir.path(), refresh.deadline)?;
    ensure_marketplace_manifest_exists(staged_repo_dir.path())?;
    refresh.deadline.remaining("reading the curated plugins export revision")?;
    let export_version = read_extracted_backup_archive_git_sha(staged_repo_dir.path())
        .map_err(SyncError::Archive)?
        .unwrap_or_else(|| CURATED_PLUGINS_BACKUP_ARCHIVE_FALLBACK_VERSION.to_string());
    activate_curated_repo(refresh, staged_repo_dir, &export_version)
}

fn curated_sync_runtime(deadline: Deadline) -> Result<tokio::runtime::Runtime, SyncError> {
    deadline.remaining("preparing the curated plugins HTTP runtime")?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| SyncError::Local(format!("failed to create curated plugins sync runtime: {err}")))
}

fn run_curated_http<T>(
    runtime: &tokio::runtime::Runtime,
    deadline: Deadline,
    context: &str,
    work: impl Future<Output = Result<T, SyncError>>,
) -> Result<T, SyncError> {
    let result = runtime.block_on(async {
        let remaining = deadline.remaining(context)?;
        tokio::time::timeout(remaining, work)
            .await
            .map_err(|_| SyncError::deadline(context))?
    });
    deadline.remaining(context)?;
    result
}

async fn fetch_curated_repo_remote_sha(
    http_clients: &RouteAwareClientPool,
    api_base_url: &str,
    deadline: Deadline,
) -> Result<String, SyncError> {
    let api_base_url = api_base_url.trim_end_matches('/');
    let repo_url = format!("{api_base_url}/repos/{OPENAI_PLUGINS_OWNER}/{OPENAI_PLUGINS_REPO}");
    let repo_body = fetch_github_text(http_clients, &repo_url, "get curated plugins repository")
        .await
        .map_err(SyncError::Transport)?;
    let repo_summary: GitHubRepositorySummary =
        serde_json::from_str(&repo_body).map_err(|err| {
            SyncError::Transport(format!(
                "failed to parse curated plugins repository response from {repo_url}: {err}"
            ))
        })?;
    if repo_summary.default_branch.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins repository response from {repo_url} did not include a default branch"
        )));
    }

    deadline.remaining("looking up the curated plugins HEAD ref")?;
    let git_ref_url = format!("{repo_url}/git/ref/heads/{}", repo_summary.default_branch);
    let git_ref_body = fetch_github_text(http_clients, &git_ref_url, "get curated plugins HEAD ref")
        .await
        .map_err(SyncError::Transport)?;
    let git_ref: GitHubGitRefSummary = serde_json::from_str(&git_ref_body).map_err(|err| {
        SyncError::Transport(format!(
            "failed to parse curated plugins ref response from {git_ref_url}: {err}"
        ))
    })?;
    if git_ref.object.sha.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins ref response from {git_ref_url} did not include a HEAD sha"
        )));
    }

    Ok(git_ref.object.sha)
}

async fn fetch_curated_repo_zipball(
    http_clients: &RouteAwareClientPool,
    api_base_url: &str,
    remote_sha: &str,
) -> Result<Vec<u8>, String> {
    let api_base_url = api_base_url.trim_end_matches('/');
    let repo_url = format!("{api_base_url}/repos/{OPENAI_PLUGINS_OWNER}/{OPENAI_PLUGINS_REPO}");
    let zipball_url = format!("{repo_url}/zipball/{remote_sha}");
    fetch_github_bytes(
        http_clients,
        &zipball_url,
        "download curated plugins archive",
    )
    .await
}

async fn fetch_curated_repo_backup_archive_zip(
    backup_archive_api_url: &str,
    http_clients: &RouteAwareClientPool,
    deadline: Deadline,
) -> Result<Vec<u8>, SyncError> {
    let export_body = fetch_public_text(
        http_clients,
        backup_archive_api_url,
        "get curated plugins export archive metadata",
    )
    .await
    .map_err(SyncError::Transport)?;
    let export_response: CuratedPluginsBackupArchiveResponse = serde_json::from_str(&export_body)
        .map_err(|err| {
            SyncError::Transport(format!(
                "failed to parse curated plugins backup archive response from {backup_archive_api_url}: {err}"
            ))
        })?;
    if export_response.download_url.is_empty() {
        return Err(SyncError::Transport(format!(
            "curated plugins backup archive response from {backup_archive_api_url} did not include a download URL"
        )));
    }

    deadline.remaining(DOWNLOADING_EXPORT_ARCHIVE)?;
    fetch_public_bytes(
        http_clients,
        &export_response.download_url,
        "download curated plugins export archive",
    )
    .await
    .map_err(SyncError::Transport)
}

fn read_extracted_backup_archive_git_sha(repo_path: &Path) -> Result<Option<String>, String> {
    let git_dir = repo_path.join(".git");
    if !git_dir.is_dir() {
        return Ok(None);
    }

    let head_path = git_dir.join("HEAD");
    let head = std::fs::read_to_string(&head_path).map_err(|err| {
        format!(
            "failed to read curated plugins backup archive git HEAD {}: {err}",
            head_path.display()
        )
    })?;
    let head = head.trim();
    if head.is_empty() {
        return Err(format!(
            "curated plugins backup archive git HEAD is empty at {}",
            head_path.display()
        ));
    }

    if let Some(reference) = head.strip_prefix("ref: ") {
        let reference = validate_backup_archive_git_ref(reference.trim())?;
        return read_git_ref_sha(&git_dir, reference).map(Some);
    }

    Ok(Some(head.to_string()))
}

fn validate_backup_archive_git_ref(reference: &str) -> Result<&str, String> {
    if !reference.starts_with("refs/") {
        return Err(format!(
            "curated plugins backup archive git ref must stay under refs/: {reference}"
        ));
    }

    let path = Path::new(reference);
    if path.is_absolute() {
        return Err(format!(
            "curated plugins backup archive git ref must be relative: {reference}"
        ));
    }

    for component in path.components() {
        match component {
            std::path::Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "curated plugins backup archive git ref contains invalid path components: {reference}"
                ));
            }
        }
    }

    Ok(reference)
}

fn read_git_ref_sha(git_dir: &Path, reference: &str) -> Result<String, String> {
    let ref_path = git_dir.join(reference);
    if let Ok(sha) = std::fs::read_to_string(&ref_path) {
        let sha = sha.trim();
        if sha.is_empty() {
            return Err(format!(
                "curated plugins backup archive git ref {reference} is empty at {}",
                ref_path.display()
            ));
        }
        return Ok(sha.to_string());
    }

    let packed_refs_path = git_dir.join("packed-refs");
    if let Ok(packed_refs) = std::fs::read_to_string(&packed_refs_path)
        && let Some(sha) = packed_refs.lines().find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
                return None;
            }
            let (sha, candidate_ref) = trimmed.split_once(' ')?;
            (candidate_ref == reference).then_some(sha.to_string())
        })
    {
        return Ok(sha);
    }

    Err(format!(
        "failed to resolve curated plugins backup archive git ref {reference} from {}",
        git_dir.display()
    ))
}

fn request_failed(context: &str, url: impl std::fmt::Display, err: impl std::fmt::Display) -> String {
    format!("failed to {context} from {url}: {err}")
}

fn response_unreadable(
    context: &str,
    url: impl std::fmt::Display,
    err: impl std::fmt::Display,
) -> String {
    format!("failed to read {context} response from {url}: {err}")
}

fn entry_escapes_destination(entry: impl std::fmt::Display) -> SyncError {
    SyncError::Archive(format!(
        "curated plugins zip entry `{entry}` escapes extraction root"
    ))
}

async fn fetch_github_text(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<String, String> {
    let response = github_request(http_clients, url)
        .send()
        .await
        .map_err(|err| request_failed(context, url, err))?;
    let body =
        crate::remote::read_plugin_http_response(response, crate::remote::MAX_PLUGIN_JSON_BYTES)
            .await
            .map_err(|err| response_unreadable(context, url, err))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn fetch_github_bytes(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<Vec<u8>, String> {
    let response = github_request(http_clients, url)
        .send()
        .await
        .map_err(|err| request_failed(context, url, err))?;
    let body =
        crate::remote::read_plugin_http_response(response, CURATED_PLUGINS_MAX_ARCHIVE_BYTES)
            .await
            .map_err(|err| response_unreadable(context, url, err))?;
    Ok(body)
}

async fn fetch_public_text(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<String, String> {
    let response = http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT)
        .send()
        .await
        .map_err(|err| request_failed(context, url, err))?;
    let body =
        crate::remote::read_plugin_http_response(response, crate::remote::MAX_PLUGIN_JSON_BYTES)
            .await
            .map_err(|err| response_unreadable(context, url, err))?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

async fn fetch_public_bytes(
    http_clients: &RouteAwareClientPool,
    url: &str,
    context: &str,
) -> Result<Vec<u8>, String> {
    // The backend-supplied download URL is signed: apply the remote bundle URL policy to it and to
    // every redirect hop before that hop is routed or sent, and format only scheme://host.
    let allow_loopback_http = crate::remote_bundle::allow_test_loopback_http_bundle_downloads();
    let safe_url = crate::remote_bundle::safe_bundle_url(url);
    let parsed_url = url::Url::parse(url).map_err(|err| {
        format!("failed to {context}: backend returned an invalid download URL: {err}")
    })?;
    if !crate::remote_bundle::is_allowed_bundle_download_url(&parsed_url, allow_loopback_http) {
        return Err(format!(
            "failed to {context}: backend returned an unsupported download URL {safe_url}"
        ));
    }
    let response = http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_BACKUP_ARCHIVE_TIMEOUT)
        .redirect_filter(move |hop| {
            crate::remote_bundle::is_allowed_bundle_download_url(hop, allow_loopback_http)
        })
        .send()
        .await
        .map_err(|err| request_failed(context, &safe_url, err.without_url()))?;
    let body =
        crate::remote::read_plugin_http_response(response, CURATED_PLUGINS_MAX_ARCHIVE_BYTES)
            .await
            .map_err(|err| match err {
                // A server can echo the signed URL or its credentials in arbitrary body text.
                crate::remote::PluginHttpResponseError::Status { status, .. } => response_unreadable(
                    context,
                    &safe_url,
                    format_args!("HTTP status {status} [response body omitted]"),
                ),
                err => response_unreadable(context, &safe_url, err),
            })?;
    Ok(body)
}

fn github_request(http_clients: &RouteAwareClientPool, url: &str) -> RouteAwareRequestBuilder {
    http_clients
        .get(url)
        .timeout(CURATED_PLUGINS_HTTP_TIMEOUT)
        .header("accept", GITHUB_API_ACCEPT_HEADER)
        .header("x-github-api-version", GITHUB_API_VERSION_HEADER)
}

fn extract_zipball_to_dir(
    bytes: &[u8],
    destination: &Path,
    deadline: Deadline,
) -> Result<(), SyncError> {
    use io::Read;
    use io::Write;

    deadline.remaining("opening the curated plugins archive")?;
    std::fs::create_dir_all(destination).map_err(|err| {
        SyncError::Local(format!(
            "failed to create curated plugins extraction directory {}: {err}",
            destination.display()
        ))
    })?;

    let cursor = std::io::Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).map_err(|err| {
        SyncError::Archive(format!("failed to open curated plugins zip archive: {err}"))
    })?;

    if archive.len() > CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES {
        return Err(SyncError::Archive(format!(
            "curated plugins archive exceeds {CURATED_PLUGINS_MAX_ARCHIVE_ENTRIES} entries"
        )));
    }
    let mut extracted_bytes = 0;
    let mut buffer = [0; 64 * 1024];
    for index in 0..archive.len() {
        deadline.remaining(EXTRACTING_ARCHIVE)?;
        let mut entry = archive.by_index(index).map_err(|err| {
            SyncError::Archive(format!("failed to read curated plugins zip entry: {err}"))
        })?;
        // Some ZIP producers set permission bits without an explicit file
        // kind. Accept that encoding, but reject declared Unix special files.
        let unix_kind = entry.unix_mode().unwrap_or_default() & 0o170000;
        let regular_kind = if entry.is_dir() { 0o040000 } else { 0o100000 };
        if entry.is_symlink()
            || (!entry.is_dir() && !entry.is_file())
            || (unix_kind != 0 && unix_kind != regular_kind)
        {
            return Err(SyncError::Archive(format!(
                "unsupported curated plugins zip entry type for `{}`",
                String::from_utf8_lossy(entry.name_raw())
            )));
        }
        let Some(relative_path) = entry.enclosed_name() else {
            return Err(entry_escapes_destination(
                entry
                    .name()
                    .unwrap_or_else(|_| String::from_utf8_lossy(entry.name_raw())),
            ));
        };

        let mut components = relative_path.components();
        let Some(std::path::Component::Normal(_)) = components.next() else {
            continue;
        };

        let output_relative = components.fold(PathBuf::new(), |mut path, component| {
            if let std::path::Component::Normal(segment) = component {
                path.push(segment);
            }
            path
        });
        if output_relative.as_os_str().is_empty() {
            continue;
        }

        let output_path = destination.join(&output_relative);
        // A mid-path `C:name` segment passes `enclosed_name` as an ordinary
        // segment but is a drive prefix once pushed, replacing `destination`.
        if !output_path.starts_with(destination) {
            return Err(entry_escapes_destination(relative_path.display()));
        }
        if entry.is_dir() {
            std::fs::create_dir_all(&output_path).map_err(|err| {
                archive_output_path_error(&output_path, /*directory*/ true, err)
            })?;
            continue;
        }

        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                archive_output_path_error(parent, /*directory*/ true, err)
            })?;
        }
        let mut output = std::fs::File::create(&output_path).map_err(|err| {
            archive_output_path_error(&output_path, /*directory*/ false, err)
        })?;
        loop {
            deadline.remaining(EXTRACTING_ARCHIVE)?;
            let remaining = CURATED_PLUGINS_MAX_EXTRACTED_BYTES - extracted_bytes;
            let limit = (remaining + 1).min(buffer.len() as u64) as usize;
            let copied = match entry.read(&mut buffer[..limit]) {
                Ok(0) => break,
                Ok(copied) => copied,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    return Err(SyncError::Archive(format!(
                        "failed to read curated plugins zip entry for {}: {err}",
                        output_path.display()
                    )));
                }
            };
            if copied as u64 > remaining {
                return Err(SyncError::Archive(format!(
                    "curated plugins archive exceeds {CURATED_PLUGINS_MAX_EXTRACTED_BYTES} extracted bytes"
                )));
            }
            deadline.remaining("writing the curated plugins archive")?;
            output.write_all(&buffer[..copied]).map_err(|err| {
                SyncError::Local(format!(
                    "failed to write curated plugins file {}: {err}",
                    output_path.display()
                ))
            })?;
            extracted_bytes += copied as u64;
        }
        apply_zip_permissions(&entry, &output_path).map_err(SyncError::Local)?;
    }

    Ok(())
}

fn archive_output_path_error(path: &Path, directory: bool, err: io::Error) -> SyncError {
    let entry_type = if directory { "directory" } else { "file" };
    let detail = format!("failed to create curated plugins {entry_type} {}: {err}", path.display());
    // A file/directory collision inside the otherwise empty staging tree can
    // be specific to this archive. Disk and permission errors cannot be fixed
    // by downloading another package to the same destination.
    if matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::IsADirectory | io::ErrorKind::NotADirectory
    ) || (err.kind() == io::ErrorKind::PermissionDenied
        // Windows can report access denied when File::create targets a directory.
        && path.symlink_metadata().is_ok_and(|metadata| metadata.is_dir() != directory))
    {
        SyncError::Archive(detail)
    } else {
        SyncError::Local(detail)
    }
}

fn apply_zip_permissions(
    _entry: &zip::read::ZipFile<'_, std::io::Cursor<&[u8]>>,
    _output_path: &Path,
) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(mode) = _entry.unix_mode() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_output_path, std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|err| format!("failed to restore archive file permissions: {err}"))?;
    }
    Ok(())
}
