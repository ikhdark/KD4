use super::*;
use std::io::ErrorKind;
use codex_execpolicy::PolicyParser;
use codex_execpolicy::read_policy_file;
use tokio::fs;

pub async fn check_execpolicy_for_warnings(
    config_stack: &ConfigLayerStack,
) -> Result<Option<ExecPolicyError>, ExecPolicyError> {
    match load_exec_policy(config_stack).await {
        Ok(_) => Ok(None),
        Err(error @ ExecPolicyError::ParsePolicy { .. }) => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

fn exec_policy_message_for_display(source: &codex_execpolicy::Error) -> String {
    let message = source.to_string();
    if let Some(line) = message
        .lines()
        .find(|line| line.trim_start().starts_with("error: "))
    {
        return line.to_owned();
    }
    if let Some(first_line) = message.lines().next()
        && let Some((_, detail)) = first_line.rsplit_once(": starlark error: ")
    {
        return detail.trim().to_string();
    }

    message
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn parse_starlark_line_from_message(message: &str) -> Option<(PathBuf, usize)> {
    let first_line = message.lines().next()?.trim();
    let (path_and_position, _) = first_line.rsplit_once(": starlark error:")?;

    let mut parts = path_and_position.rsplitn(3, ':');
    let _column = parts.next()?.parse::<usize>().ok()?;
    let line = parts.next()?.parse::<usize>().ok()?;
    let path = PathBuf::from(parts.next()?);

    if line == 0 {
        return None;
    }

    Some((path, line))
}

pub fn format_exec_policy_error_with_source(error: &ExecPolicyError) -> String {
    match error {
        ExecPolicyError::ParsePolicy { path, source } => {
            let rendered_source = source.to_string();
            let structured_location = source
                .location()
                .map(|location| (PathBuf::from(location.path), location.range.start.line));
            let parsed_location = parse_starlark_line_from_message(&rendered_source);
            let location = match (structured_location, parsed_location) {
                (Some((_, 1)), Some((parsed_path, parsed_line))) if parsed_line > 1 => {
                    Some((parsed_path, parsed_line))
                }
                (Some(structured), _) => Some(structured),
                (None, parsed) => parsed,
            };
            let message = exec_policy_message_for_display(source);
            match location {
                Some((path, line)) => {
                    format!(
                        "{}:{}: {} (problem is on or around line {})",
                        path.display(),
                        line,
                        message,
                        line
                    )
                }
                None => format!("{path}: {message}"),
            }
        }
        _ => error.to_string(),
    }
}

pub async fn load_exec_policy(config_stack: &ConfigLayerStack) -> Result<Policy, ExecPolicyError> {
    // Disabled project layers already represent the trust decision, so hooks
    // and exec-policy loading can reuse the normal trusted-layer view.
    // Iterate the layers in increasing order of precedence, adding the *.rules
    // from each layer, so that higher-precedence layers can override
    // rules defined in lower-precedence ones.
    let mut policy_paths = Vec::new();
    for config_folder in exec_policy_config_folders(config_stack) {
        let policy_dir = config_folder.join(RULES_DIR_NAME);
        policy_paths.extend(collect_policy_files(&policy_dir).await?);
    }
    tracing::trace!(target: "codex_core::exec_policy",
        policy_paths = ?policy_paths,
        "loaded exec policies"
    );

    let mut parser = PolicyParser::new();
    for policy_path in &policy_paths {
        let path = policy_path.clone();
        let contents = spawn_blocking(move || read_policy_file(&path))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result)
            .map_err(|source| ExecPolicyError::ReadFile {
                path: policy_path.clone(),
                source,
            })?;
        let identifier = policy_path.to_string_lossy();
        parser
            .parse_owned(&identifier, contents)
            .map_err(|source| ExecPolicyError::ParsePolicy {
                path: identifier.into_owned(),
                source,
            })?;
    }

    let policy = parser.build();
    tracing::debug!(target: "codex_core::exec_policy", "loaded rules from {} files", policy_paths.len());
    tracing::trace!(target: "codex_core::exec_policy", rules = ?policy, "exec policy rules loaded");

    let policy = match config_stack.requirements().exec_policy.as_deref() {
        Some(requirements_policy) => policy.merge_requirements(requirements_policy.as_ref()),
        None => policy,
    };
    if !policy.network_rules().is_empty() {
        return Err(ExecPolicyError::UnsupportedNetworkRules);
    }
    Ok(policy)
}

async fn collect_policy_files(dir: impl AsRef<Path>) -> Result<Vec<PathBuf>, ExecPolicyError> {
    let dir = dir.as_ref();
    let mut read_dir = match fs::read_dir(dir).await {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            });
        }
    };

    let mut policy_paths = Vec::new();
    while let Some(entry) =
        read_dir
            .next_entry()
            .await
            .map_err(|source| ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            })?
    {
        let path = entry.path();
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == RULE_EXTENSION)
        {
            continue;
        }
        let file_type = entry
            .file_type()
            .await
            .map_err(|source| ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            })?;
        // Amendments are written through a symlinked policy file, so its target
        // must be loaded too. A dangling link is equivalent to a missing file.
        let is_file = if file_type.is_symlink() {
            match fs::metadata(&path).await {
                Ok(metadata) => metadata.is_file(),
                Err(err) if err.kind() == ErrorKind::NotFound => false,
                Err(source) => return Err(ExecPolicyError::ReadFile { path, source }),
            }
        } else {
            file_type.is_file()
        };
        if is_file {
            policy_paths.push(path);
        }
    }

    policy_paths.sort();

    tracing::debug!(target: "codex_core::exec_policy",
        "loaded {} .rules files in {}",
        policy_paths.len(),
        dir.display()
    );
    Ok(policy_paths)
}
