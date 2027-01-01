use crate::marketplace::MarketplacePluginSource;
use crate::marketplace::git::is_full_git_sha;
use crate::npm_source::materialize_npm_plugin_source;
use crate::npm_source::npm_remote_plugin_integrity;
use crate::plugin_source::plugin_source_exit_error;
use crate::plugin_source::plugin_source_runner_error;
use crate::plugin_source::plugin_source_tempdir;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::path::Path;
use tempfile::TempDir;

#[derive(Debug)]
pub struct MaterializedMarketplacePluginSource {
    pub path: AbsolutePathBuf,
    pub(super) source_revision: Option<MarketplacePluginSourceRevision>,
    _tempdir: Option<TempDir>,
}

impl MaterializedMarketplacePluginSource {
    pub(crate) fn plugin_source_revision_identity(
        &self,
        source: &MarketplacePluginSource,
        manifest_fallback: Option<&str>,
    ) -> Option<String> {
        self.source_revision.as_ref()?.identity(source, manifest_fallback)
    }
}

#[derive(Debug)]
pub(super) enum MarketplacePluginSourceRevision {
    Git(String),
    Npm(String),
    Local(String),
}

/// What an installation from a local source records about that source. Take it before
/// copying: a later edit then looks like a change, never the other way round.
pub(crate) fn local_plugin_source_identity(
    source: &MarketplacePluginSource,
    fallback: Option<&str>,
) -> Option<String> {
    let MarketplacePluginSource::Local { path } = source else {
        return None;
    };
    let state = super::tree_comparison::local_source_state(path.as_path())
        .inspect_err(|err| tracing::debug!(
            target: "codex_core_plugins::loader",
            error = %err, "could not record the state of a local plugin source"
        ))
        .ok()?;
    MarketplacePluginSourceRevision::Local(state).identity(source, fallback)
}

impl MarketplacePluginSourceRevision {
    pub(super) fn identity(&self, source: &MarketplacePluginSource, fallback: Option<&str>) -> Option<String> {
        const MAX_IDENTITY_BYTES: usize = 16 * 1024;
        if fallback.is_some_and(|contents| contents.len() > MAX_IDENTITY_BYTES) {
            return None;
        }
        // Persist separate, versioned proof of the input artifact. Leave out
        // declarations carrying potentially sensitive URI components; they can
        // still materialize and install normally without an optimization key.
        let identity = match (self, source) {
            (
                Self::Git(revision),
                MarketplacePluginSource::Git { url, path, ref_name, sha },
            ) if revision_identity_url_safe(url) => {
                serde_json::to_string(&("git1", url, path, ref_name, sha, revision, fallback))
            }
            (
                Self::Npm(integrity),
                MarketplacePluginSource::Npm { package, version, registry },
            ) if registry.as_deref().is_none_or(revision_identity_url_safe) => {
                serde_json::to_string(&("npm1", package, version, registry, integrity, fallback))
            }
            (Self::Local(state), MarketplacePluginSource::Local { path }) => {
                serde_json::to_string(&("local1", path, state, fallback))
            }
            _ => return None,
        }
        .ok()?;
        (identity.len() <= MAX_IDENTITY_BYTES).then_some(identity)
    }
}

fn revision_identity_url_safe(url: &str) -> bool {
    url::Url::parse(url).map_or(true, |url| {
        url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && (!matches!(url.scheme(), "http" | "https") || url.username().is_empty())
    })
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct RefreshGitObservationKey {
    url: String,
    ref_name: Option<String>,
    marketplace_source: String,
}

pub(super) fn refresh_git_observation_key(
    source: &MarketplacePluginSource,
    marketplace_source: &str,
) -> Option<RefreshGitObservationKey> {
    let MarketplacePluginSource::Git { url, ref_name, sha: None, .. } = source else {
        return None;
    };
    // Exact URL and selector only. Do not memoize local checkout observations
    // or sources whose upstream identity is ineligible for persisted proof.
    if !is_network_git_source(url) || !revision_identity_url_safe(url) {
        return None;
    }
    Some(RefreshGitObservationKey {
        url: url.clone(),
        ref_name: ref_name.clone(),
        marketplace_source: marketplace_source.to_owned(),
    })
}

fn is_network_git_source(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https" | "ssh" | "git") && url.has_host()
    })
}

pub(super) fn observe_refresh_plugin_source_revision(
    codex_home: &Path,
    source: &MarketplacePluginSource,
    key: Option<&RefreshGitObservationKey>,
    observations: &mut HashMap<RefreshGitObservationKey, String>,
) -> Option<MarketplacePluginSourceRevision> {
    if let Some(revision) = key.and_then(|key| observations.get(key)) {
        return Some(MarketplacePluginSourceRevision::Git(revision.clone()));
    }
    let revision = observe_marketplace_plugin_source_revision(codex_home, source)?;
    if let (Some(key), MarketplacePluginSourceRevision::Git(revision)) = (key, &revision) {
        observations.insert(key.clone(), revision.clone());
    }
    Some(revision)
}

fn observe_marketplace_plugin_source_revision(
    codex_home: &Path,
    source: &MarketplacePluginSource,
) -> Option<MarketplacePluginSourceRevision> {
    match source {
        MarketplacePluginSource::Git { url, ref_name, sha, .. } => {
            let revision = if let Some(sha) = sha.as_deref() {
                is_full_git_sha(sha).then(|| sha.to_ascii_lowercase())?
            } else {
                git_plugin_remote_revision(url, ref_name.as_deref())?
            };
            Some(MarketplacePluginSourceRevision::Git(revision))
        }
        MarketplacePluginSource::Npm { package, version, registry } => {
            npm_remote_plugin_integrity(codex_home, package, version.as_deref(), registry.as_deref())
                .map(MarketplacePluginSourceRevision::Npm)
        }
        MarketplacePluginSource::Local { .. } => None,
    }
}

pub(crate) fn materialized_path_unresolved(err: std::io::Error) -> String {
    format!("failed to resolve materialized plugin source path: {err}")
}

pub fn materialize_marketplace_plugin_source(
    codex_home: &Path,
    source: &MarketplacePluginSource,
) -> Result<MaterializedMarketplacePluginSource, String> {
    match source {
        MarketplacePluginSource::Local { path } => Ok(MaterializedMarketplacePluginSource {
            path: path.clone(),
            source_revision: None,
            _tempdir: None,
        }),
        MarketplacePluginSource::Git {
            url,
            path,
            ref_name,
            sha,
        } => {
            let tempdir = plugin_source_tempdir(codex_home)?;
            let checkout = clone_git_plugin_source(
                url,
                ref_name.as_deref(),
                sha.as_deref(),
                path.as_deref(),
                tempdir.path(),
            )?;
            let source_revision = run_git_with_timeout(
                &["rev-parse", "--verify", "HEAD"],
                Some(checkout.as_path()),
                std::time::Duration::from_secs(15),
            )
            .ok()
            .and_then(|output| parse_git_plugin_revision(&output.stdout))
            .map(MarketplacePluginSourceRevision::Git);
            let path = path.as_deref().map_or(checkout.clone(), |path| checkout.join(path));
            let path = AbsolutePathBuf::try_from(path).map_err(materialized_path_unresolved)?;
            Ok(MaterializedMarketplacePluginSource {
                path,
                source_revision,
                _tempdir: Some(tempdir),
            })
        }
        MarketplacePluginSource::Npm {
            package,
            version,
            registry,
        } => {
            let (path, tempdir, integrity) = materialize_npm_plugin_source(
                codex_home,
                package,
                version.as_deref(),
                registry.as_deref(),
            )?;
            Ok(MaterializedMarketplacePluginSource {
                path,
                source_revision: Some(MarketplacePluginSourceRevision::Npm(integrity)),
                _tempdir: Some(tempdir),
            })
        }
    }
}

fn git_plugin_remote_revision(url: &str, selector: Option<&str>) -> Option<String> {
    let name = selector.unwrap_or("HEAD");
    let candidates = if name == "HEAD"
        || name.starts_with("refs/heads/")
        || name.starts_with("refs/tags/")
    {
        vec![name.to_string()]
    } else if !name.starts_with("refs/")
        && !name.starts_with("origin/")
        && !name.starts_with("remotes/")
        && !matches!(name, "FETCH_HEAD" | "ORIG_HEAD" | "MERGE_HEAD" | "REBASE_HEAD" | "AUTO_MERGE")
        && !(name.len() >= 4 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
        })
    {
        vec![format!("refs/heads/{name}"), format!("refs/tags/{name}")]
    } else {
        // Relative revisions, object abbreviations and local tracking refs are
        // interpreted by checkout, not by the server's advertised ref list.
        return None;
    };
    let peeled_tags = candidates
        .iter()
        .filter(|candidate| candidate.starts_with("refs/tags/"))
        .map(|candidate| format!("{candidate}^{{}}"))
        .collect::<Vec<_>>();
    let mut args = vec!["ls-remote", "--", url];
    args.extend(candidates.iter().chain(peeled_tags.iter()).map(String::as_str));
    let output = run_git_with_timeout(&args, None, std::time::Duration::from_secs(15)).ok()?;
    let refs = std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(revision, name)| (name, revision))
        .collect::<HashMap<_, _>>();
    let mut selected: Option<String> = None;
    for candidate in candidates {
        let peeled = format!("{candidate}^{{}}");
        if let Some(revision) = refs.get(peeled.as_str()).or_else(|| refs.get(candidate.as_str())) {
            let revision = parse_git_plugin_revision(revision.as_bytes())?;
            // A short name can be a branch and a tag. Keep checkout as the
            // authority rather than guessing when those commits differ.
            if selected.as_ref().is_some_and(|selected| selected != &revision) {
                return None;
            }
            selected = Some(revision);
        }
    }
    selected
}

fn clone_git_plugin_source(
    url: &str,
    ref_name: Option<&str>,
    sha: Option<&str>,
    sparse_checkout_path: Option<&str>,
    staging_root: &Path,
) -> Result<std::path::PathBuf, String> {
    let target = sha.or(ref_name);
    if target.is_some_and(|target| target.starts_with('-')) {
        return Err("Git plugin selector must not start with '-'".to_string());
    }
    let pattern = sparse_checkout_path.and_then(|path| {
        // Normalize separators and redundant current-directory components.
        let path = Path::new(path)
            .components()
            .filter(|component| !matches!(component, std::path::Component::CurDir))
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if path.is_empty() {
            return None; // "." selects the complete checkout.
        }
        // Non-cone sparse checkout consumes gitignore patterns, not literal paths.
        let mut pattern = String::from("/");
        for ch in path.chars() {
            if matches!(ch, '\\' | '*' | '?' | '[' | ']' | '!' | '#' | ' ') {
                pattern.push('\\');
            }
            pattern.push(ch);
        }
        pattern.push('/');
        Some(pattern)
    });
    // Preserve Git checkout's existing interpretation of arbitrary selectors.
    // In particular, clone --branch could choose a branch where checkout of a
    // full clone would have selected a tag with the same short name.
    if target.is_none()
        || target == Some("HEAD")
        || sha.is_some_and(is_full_git_sha)
        || target.is_some_and(|target| target.starts_with("refs/heads/"))
    {
        let shallow_checkout = staging_root.join("shallow");
        // Older Git/server versions may not support targeted or shallow
        // acquisition. Retry Git status failures in a fresh destination, but
        // avoid repeating a runner timeout.
        match checkout_git_plugin_source(url, target, pattern.as_deref(), &shallow_checkout, true) {
            Ok(()) => return Ok(shallow_checkout),
            Err(GitPluginCommandError::Runner(message)) => return Err(message),
            Err(GitPluginCommandError::Exit(message)) => {
                tracing::debug!(
                    target: "codex_core_plugins::loader",
                    error = %message, "falling back to full Git plugin checkout"
                );
            }
        }
    }
    let full_checkout = staging_root.join("full");
    checkout_git_plugin_source(url, target, pattern.as_deref(), &full_checkout, false)
        .map_err(GitPluginCommandError::into_message)?;
    Ok(full_checkout)
}

fn checkout_git_plugin_source(
    url: &str,
    target: Option<&str>,
    sparse_pattern: Option<&str>,
    destination: &Path,
    shallow: bool,
) -> Result<(), GitPluginCommandError> {
    let mut args = vec!["clone"];
    if sparse_pattern.is_some() {
        args.extend(["--filter=blob:none", "--sparse"]);
    }
    if target.is_some() || sparse_pattern.is_some() {
        args.push("--no-checkout");
    }
    let revision;
    if shallow {
        args.extend(["--depth=1", "--no-local"]);
        if let Some(target) = target.filter(|target| is_full_git_sha(target)) {
            revision = format!("--revision={target}");
            args.push(&revision);
        } else if let Some(branch) = target.and_then(|target| target.strip_prefix("refs/heads/")) {
            args.extend(["--branch", branch, "--single-branch"]);
        }
    }
    let destination_arg = destination.to_string_lossy();
    args.extend(["--", url, destination_arg.as_ref()]);
    run_git(&args, /*cwd*/ None)?;
    if let Some(pattern) = sparse_pattern {
        run_git(&["sparse-checkout", "set", "--no-cone", "--", pattern], Some(destination))?;
    }
    if let Some(target) = target {
        if let Some(branch) = target.strip_prefix("refs/heads/") {
            // Resolve the remote tracking ref explicitly even in a full clone,
            // where only the default branch has a local refs/heads entry.
            let remote = format!("refs/remotes/origin/{branch}");
            run_git(&["checkout", "--detach", &remote, "--"], Some(destination))?;
        } else {
            run_git(&["checkout", target, "--"], Some(destination))?;
        }
    } else if sparse_pattern.is_some() {
        run_git(&["checkout"], Some(destination))?;
    }
    Ok(())
}

fn parse_git_plugin_revision(output: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(output).ok()?.trim();
    is_full_git_sha(value).then(|| value.to_ascii_lowercase())
}

enum GitPluginCommandError {
    Exit(String),
    Runner(String),
}

impl GitPluginCommandError {
    fn into_message(self) -> String {
        match self {
            GitPluginCommandError::Exit(message) | GitPluginCommandError::Runner(message) => message,
        }
    }
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<std::process::Output, GitPluginCommandError> {
    let command = crate::bounded_command::git_transfer_command("git");
    run_git_command(command, args, cwd, crate::bounded_command::GIT_TRANSFER_TIMEOUT)
}

fn run_git_with_timeout(
    args: &[&str],
    cwd: Option<&Path>,
    timeout: std::time::Duration,
) -> Result<std::process::Output, GitPluginCommandError> {
    run_git_command(crate::bounded_command::git_command("git"), args, cwd, timeout)
}

fn run_git_command(
    mut command: std::process::Command,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: std::time::Duration,
) -> Result<std::process::Output, GitPluginCommandError> {
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    // Do not embed the URL or argument string in command errors.
    let context = format!("git {}", args.first().copied().unwrap_or("plugin source"));
    let output = crate::bounded_command::run_command_with_timeout(
        &mut command,
        &context,
        timeout,
    )
    .map_err(|err| GitPluginCommandError::Runner(plugin_source_runner_error(&context, &err)))?;
    if output.status.success() {
        return Ok(output);
    }
    Err(GitPluginCommandError::Exit(plugin_source_exit_error(&context, &output)))
}
