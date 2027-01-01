use super::MarketplaceAddError;
use crate::marketplace::validate_marketplace_root;
use codex_utils_absolute_path::is_windows_absolute_path;
use std::path::Path;
use std::path::PathBuf;

const EMPTY_SOURCE: &str = "marketplace source must not be empty";
pub(super) const PATH_NOT_REPRESENTABLE: &str = "resolved marketplace path cannot be represented in configuration";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarketplaceSource {
    Git {
        url: String,
        ref_name: Option<String>,
    },
    Local {
        path: PathBuf,
    },
}

pub(crate) fn parse_marketplace_source(
    source: &str,
    explicit_ref: Option<String>,
) -> Result<MarketplaceSource, MarketplaceAddError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(MarketplaceAddError::InvalidRequest(
            EMPTY_SOURCE.to_string(),
        ));
    }

    if looks_like_local_path(source) {
        if explicit_ref.is_some() {
            return Err(MarketplaceAddError::InvalidRequest(
                "--ref is only supported for git marketplace sources".to_string(),
            ));
        }
        let path = resolve_local_source_path(source)?;
        if path.to_str().is_none() {
            return Err(MarketplaceAddError::InvalidRequest(
                PATH_NOT_REPRESENTABLE.to_string(),
            ));
        }
        if path.is_file() {
            return Err(MarketplaceAddError::InvalidRequest(
                "local marketplace source must be a directory, not a file".to_string(),
            ));
        }
        return Ok(MarketplaceSource::Local { path });
    }

    let (base_source, parsed_ref) = split_source_ref(source);
    let ref_name = explicit_ref.as_deref().and_then(non_empty_ref).or(parsed_ref);

    if let Some((repository, rest)) = split_github_tree_url(&base_source) {
        return Err(MarketplaceAddError::InvalidRequest(format!(
            "`{rest}` may name a branch or a folder; add `{repository}` with the branch as its ref"
        )));
    }

    if is_ssh_git_url(&base_source) || is_git_url(&base_source) {
        return Ok(MarketplaceSource::Git {
            url: normalize_git_url(&base_source),
            ref_name,
        });
    }

    if let Some(url) = normalize_github_shorthand_url(base_source.trim_end_matches('/')) {
        return Ok(MarketplaceSource::Git { url, ref_name });
    }

    Err(MarketplaceAddError::InvalidRequest(
        "invalid marketplace source format; expected owner/repo, a git URL, or a local marketplace path"
            .to_string(),
    ))
}

pub(crate) fn canonicalize_configured_git_source(
    source: &str,
    explicit_ref: Option<String>,
) -> Result<(String, Option<String>), MarketplaceAddError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(MarketplaceAddError::InvalidRequest(
            EMPTY_SOURCE.to_string(),
        ));
    }

    let (base_source, parsed_ref) = split_source_ref(source);
    let ref_name = explicit_ref.as_deref().and_then(non_empty_ref).or(parsed_ref);
    let url = if !looks_like_local_path(&base_source)
        && let Some(url) = normalize_github_shorthand_url(base_source.trim_end_matches('/'))
    {
        url
    } else {
        normalize_git_url(&base_source)
    };

    Ok((url, ref_name))
}

pub(super) fn validate_marketplace_source_root(root: &Path) -> Result<String, MarketplaceAddError> {
    validate_marketplace_root(root)
        .map_err(|err| MarketplaceAddError::InvalidRequest(err.to_string()))
}

fn split_source_ref(source: &str) -> (String, Option<String>) {
    if looks_like_local_path(source) {
        return (source.to_string(), None);
    }
    if let Some((base, ref_name)) = source.rsplit_once('#') {
        return (base.to_string(), non_empty_ref(ref_name));
    }
    if !source.contains("://")
        && !is_ssh_git_url(source)
        && let Some((base, ref_name)) = source.rsplit_once('@')
    {
        return (base.to_string(), non_empty_ref(ref_name));
    }
    if let Some((repository, ref_name)) = split_github_tree_url(source)
        && !ref_name.contains('/')
    {
        return (repository.to_string(), non_empty_ref(ref_name));
    }
    (source.to_string(), None)
}

/// Splits a copied `https://github.com/owner/repo/tree/<ref>` address. What follows
/// a slash in `<ref>` may be more of the ref or a folder, so that case stays open.
fn split_github_tree_url(source: &str) -> Option<(&str, &str)> {
    let source = source.trim_end_matches('/');
    let path = source.strip_prefix("https://github.com/")?;
    let (repository, ref_name) = path.split_once("/tree/")?;
    (repository.split('/').count() == 2)
        .then(|| (&source[..source.len() - path.len() + repository.len()], ref_name))
}

// A blank explicit ref is absent and does not override an inline ref.
fn non_empty_ref(ref_name: &str) -> Option<String> {
    let ref_name = ref_name.trim();
    (!ref_name.is_empty()).then(|| ref_name.to_string())
}

/// Canonicalize directory sets without changing the effective Git sparse mode.
/// Plain, positive paths are order-independent even when Git is configured to
/// use non-cone mode. Leave the entire list alone if it may contain patterns.
pub(crate) fn canonicalize_git_sparse_paths(paths: &mut Vec<String>) {
    if paths.iter().all(|path| {
        !path.contains(['!', '#', '\\', '*', '?', '[', ']'])
            && !path.chars().any(char::is_control)
            && path.trim_end() == path
            && path
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."))
    }) {
        paths.sort_unstable();
        paths.dedup();
    }
}

pub(crate) fn normalize_git_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.starts_with("https://github.com/") && !url.ends_with(".git") {
        format!("{url}.git")
    } else {
        url.to_string()
    }
}

fn looks_like_local_path(source: &str) -> bool {
    Path::new(source).is_absolute()
        || is_windows_absolute_path(source)
        || source.starts_with("./")
        || source.starts_with(".\\")
        || source.starts_with("../")
        || source.starts_with("..\\")
        || source.starts_with("~/")
        || source.starts_with("~\\")
        || source == "."
        || source == ".."
}

fn resolve_local_source_path(source: &str) -> Result<PathBuf, MarketplaceAddError> {
    let path = expand_tilde_path(source);
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|err| {
                MarketplaceAddError::Internal(format!(
                    "failed to read current working directory for local marketplace source: {err}"
                ))
            })?
            .join(path)
    };

    path.canonicalize().map_err(|err| {
        MarketplaceAddError::InvalidRequest(format!(
            "failed to resolve local marketplace source path: {err}"
        ))
    })
}

fn expand_tilde_path(source: &str) -> PathBuf {
    let Some(rest) = source.strip_prefix("~/").or_else(|| source.strip_prefix("~\\")) else {
        return PathBuf::from(source);
    };
    let Some(home) = std::env::var_os("USERPROFILE") else {
        return PathBuf::from(source);
    };
    PathBuf::from(home).join(rest)
}

fn is_ssh_git_url(source: &str) -> bool {
    if source.starts_with("ssh://") {
        return true;
    }
    let Some((user, endpoint)) = source.split_once('@') else {
        return false;
    };
    !user.is_empty()
        && !user.contains(['/', '\\', ':', '@'])
        && endpoint.split_once(':').is_some_and(|(host, path)| {
            !host.is_empty() && (!path.is_empty() || host.starts_with('['))
                && !host.contains(['/', '\\', '@'])
        })
}

fn is_git_url(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

pub(crate) fn normalize_github_shorthand_url(source: &str) -> Option<String> {
    let (owner, repo) = source.split_once('/')?;
    if !is_github_shorthand_segment(owner) || !is_github_shorthand_segment(repo) {
        return None;
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() {
        return None;
    }
    Some(format!("https://github.com/{owner}/{repo}.git"))
}

fn is_github_shorthand_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

impl MarketplaceSource {
    pub(crate) fn display(&self) -> String {
        match self {
            Self::Git { url, ref_name } => match ref_name {
                Some(ref_name) => format!("{url}#{ref_name}"),
                None => url.clone(),
            },
            Self::Local { path } => path.display().to_string(),
        }
    }
}
