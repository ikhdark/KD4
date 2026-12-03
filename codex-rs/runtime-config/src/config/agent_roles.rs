use super::AgentRoleConfig;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_config::config_toml::AgentRoleToml;
use codex_config::config_toml::AgentsToml;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::DEFAULT_AGENT_ROLE_DESCRIPTION;
use codex_config::config_toml::DEFAULT_AGENT_ROLE_NAME;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::WalkEntryKind;
use codex_exec_server::WalkFilters;
use codex_exec_server::WalkOptions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::future::poll_fn;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::task::Poll;
use toml::Value as TomlValue;

const MAX_AGENT_ROLE_SCAN_DEPTH: usize = 6;
const MAX_AGENT_ROLE_DIRECTORIES: usize = 2_000;
const MAX_AGENT_ROLE_ENTRIES: usize = 20_000;
const MAX_CONCURRENT_ROLE_FILE_IO: usize = 8;

pub(crate) async fn load_agent_roles(
    fs: &dyn ExecutorFileSystem,
    cfg: &ConfigToml,
    config_layer_stack: &ConfigLayerStack,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<BTreeMap<String, AgentRoleConfig>> {
    let layers = config_layer_stack.get_layers(
        ConfigLayerStackOrdering::LowestPrecedenceFirst,
        /*include_disabled*/ false,
    );
    if layers.is_empty() {
        return load_agent_roles_without_layers(fs, cfg, startup_warnings).await;
    }

    let mut files = RoleFileCache::default();
    let mut roles: BTreeMap<String, AgentRoleConfig> = BTreeMap::new();
    let mut agent_role_files_by_dir: BTreeMap<AbsolutePathBuf, Vec<AbsolutePathBuf>> =
        BTreeMap::new();
    for layer in layers {
        let mut layer_roles: BTreeMap<String, AgentRoleConfig> = BTreeMap::new();
        let mut declared_role_files = BTreeSet::new();
        let config_folder = layer.config_folder();
        let layer_declarations = agent_roles_from_layer(
            &layer.config, config_folder.as_deref(), startup_warnings,
        );
        {
            for result in read_declared_roles(fs, &mut files, &layer_declarations).await {
                let (role_name, role) = match result {
                    Ok(role) => role,
                    Err(err) => {
                        push_agent_role_warning(startup_warnings, err);
                        continue;
                    }
                };
                if let Some(config_file) = role.config_file.clone() {
                    declared_role_files.insert(config_file);
                }
                if layer_roles.contains_key(&role_name) {
                    push_agent_role_warning(
                        startup_warnings,
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "duplicate agent role name `{role_name}` declared in the same config layer"
                            ),
                        ),
                    );
                    continue;
                }
                layer_roles.insert(role_name, role);
            }
        }

        if let Some(config_folder) = layer.config_folder() {
            let agents_dir = config_folder.join("agents");
            if !agent_role_files_by_dir.contains_key(&agents_dir) {
                let agent_role_files = match collect_agent_role_files(
                    fs,
                    &mut files,
                    &agents_dir,
                    startup_warnings,
                )
                .await
                {
                    Ok(files) => files,
                    Err(err) => {
                        let message = format!(
                            "Agent role discovery unavailable under {}: {err}",
                            agents_dir.as_path().display()
                        );
                        tracing::warn!(target: "codex_core::config::agent_roles", "{message}");
                        startup_warnings.push(message);
                        Vec::new()
                    }
                };
                agent_role_files_by_dir.insert(agents_dir.clone(), agent_role_files);
            }
            let agent_role_files = agent_role_files_by_dir.get(&agents_dir);
            let Some(agent_role_files) = agent_role_files else {
                continue;
            };
            for (role_name, role) in discover_agent_roles_in_dir(
                fs,
                &mut files,
                &agents_dir,
                agent_role_files,
                &declared_role_files,
                startup_warnings,
            )
            .await
            {
                if layer_roles.contains_key(&role_name) {
                    push_agent_role_warning(
                        startup_warnings,
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "duplicate agent role name `{role_name}` declared in the same config layer"
                            ),
                        ),
                    );
                    continue;
                }
                layer_roles.insert(role_name, role);
            }
        }

        for (role_name, role) in layer_roles {
            let mut merged_role = role;
            if let Some(existing_role) = roles.get(&role_name) {
                merge_missing_role_fields(&mut merged_role, existing_role);
            }
            roles.insert(role_name, merged_role);
        }
    }

    validate_final_roles(&mut roles, startup_warnings);
    Ok(roles)
}

fn validate_final_roles(
    roles: &mut BTreeMap<String, AgentRoleConfig>,
    startup_warnings: &mut Vec<String>,
) {
    roles.retain(|name, role| {
        if name == DEFAULT_AGENT_ROLE_NAME {
            role.description
                .get_or_insert_with(|| DEFAULT_AGENT_ROLE_DESCRIPTION.to_owned());
        }
        match validate_required_agent_role_description(name, role.description.as_deref()) {
            Ok(()) => true,
            Err(err) => {
                push_agent_role_warning(startup_warnings, err);
                false
            }
        }
    });
}

fn push_agent_role_warning(startup_warnings: &mut Vec<String>, err: std::io::Error) {
    let message = format!("Ignoring malformed agent role definition: {err}");
    tracing::warn!(target: "codex_core::config::agent_roles", "{message}");
    startup_warnings.push(message);
}

async fn load_agent_roles_without_layers(
    fs: &dyn ExecutorFileSystem,
    cfg: &ConfigToml,
    startup_warnings: &mut Vec<String>,
) -> std::io::Result<BTreeMap<String, AgentRoleConfig>> {
    let mut files = RoleFileCache::default();
    let mut roles = BTreeMap::new();
    if let Some(agents_toml) = cfg.agents.as_ref() {
        for result in read_declared_roles(fs, &mut files, &agents_toml.roles).await {
            let (role_name, role) = match result {
                Ok(role) => role,
                Err(err) => {
                    push_agent_role_warning(startup_warnings, err);
                    continue;
                }
            };
            if roles.contains_key(&role_name) {
                push_agent_role_warning(
                    startup_warnings,
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("duplicate agent role name `{role_name}` declared in config"),
                    ),
                );
                continue;
            }
            roles.insert(role_name, role);
        }
    }

    validate_final_roles(&mut roles, startup_warnings);
    Ok(roles)
}

async fn read_declared_roles(
    fs: &dyn ExecutorFileSystem,
    files: &mut RoleFileCache,
    roles: &BTreeMap<String, AgentRoleToml>,
) -> Vec<io::Result<(String, AgentRoleConfig)>> {
    let declarations = roles
        .iter()
        .map(|(name, role)| PreparedRoleDeclaration::new(name, role))
        .collect::<Vec<_>>();
    let mut requests = BTreeMap::new();
    for declaration in declarations.iter().filter_map(|result| result.as_ref().ok()) {
        if let Some(path) = &declaration.path {
            // Still validate the path for a malformed inline definition so that
            // its path error, if any, keeps precedence over its field error.
            *requests.entry(path).or_insert(false) |= declaration.inline.is_ok();
        }
    }
    files.prefetch(fs, requests, /*validate*/ true).await;
    declarations
        .into_iter()
        .map(|declaration| declaration?.resolve(files))
        .collect()
}

struct PreparedRoleDeclaration<'a> {
    name: &'a str,
    path: Option<AbsolutePathBuf>,
    inline: io::Result<AgentRoleConfig>,
}

impl<'a> PreparedRoleDeclaration<'a> {
    fn new(name: &'a str, role: &AgentRoleToml) -> io::Result<Self> {
        let name = name.trim();
        if name.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "declared agent role name cannot be blank",
            ));
        }
        let path = role
            .config_file
            .as_ref()
            .map(AbsolutePathBuf::from_absolute_path)
            .transpose()?;
        Ok(Self {
            name,
            path,
            inline: inline_agent_role_config(name, role),
        })
    }

    fn resolve(self, files: &mut RoleFileCache) -> io::Result<(String, AgentRoleConfig)> {
        if let Some(path) = &self.path {
            files.validate_declared_path(self.name, path)?;
        }
        let mut role = self.inline?;
        let Some(path) = self.path else {
            return Ok((self.name.to_owned(), role));
        };
        let metadata = files.read_metadata(&path, Some(self.name))?;
        role.description = metadata.description.or(role.description);
        role.config_file = Some(path.into_path_buf());
        role.nickname_candidates = metadata.nickname_candidates.or(role.nickname_candidates);
        Ok((metadata.role_name, role))
    }
}

fn merge_missing_role_fields(role: &mut AgentRoleConfig, fallback: &AgentRoleConfig) {
    role.description = role.description.clone().or(fallback.description.clone());
    if role.config_file.is_none() {
        role.config_file = fallback.config_file.clone();
    }
    role.nickname_candidates = role
        .nickname_candidates
        .clone()
        .or(fallback.nickname_candidates.clone());
}

fn agent_roles_from_layer(
    layer_toml: &TomlValue,
    config_base_dir: Option<&Path>,
    startup_warnings: &mut Vec<String>,
) -> BTreeMap<String, AgentRoleToml> {
    let Some(raw_agents) = layer_toml.get("agents") else {
        return BTreeMap::new();
    };
    let _guard = config_base_dir.map(AbsolutePathBufGuard::new);
    if let Ok(agents) = raw_agents.clone().try_into::<AgentsToml>() {
        return agents.roles;
    }
    let Some(agents) = raw_agents.as_table() else {
        push_agent_role_warning(startup_warnings, io::Error::new(
            ErrorKind::InvalidData, "expected an agents table",
        ));
        return BTreeMap::new();
    };
    agents.iter().filter_map(|(name, value)| {
        if matches!(name.as_str(), "max_threads" | "max_depth" | "job_max_runtime_seconds" | "interrupt_message") {
            return None;
        }
        match value.clone().try_into() {
            Ok(role) => Some((name.clone(), role)),
            Err(err) => {
                push_agent_role_warning(startup_warnings, io::Error::new(
                    ErrorKind::InvalidData, format!("invalid agents.{name} declaration: {err}"),
                ));
                None
            }
        }
    }).collect()
}

fn inline_agent_role_config(role_name: &str, role: &AgentRoleToml) -> io::Result<AgentRoleConfig> {
    let description = normalize_agent_role_description(
        &format!("agents.{role_name}.description"),
        role.description.as_deref(),
    )?;
    let nickname_candidates = normalize_agent_role_nickname_candidates(
        &format!("agents.{role_name}.nickname_candidates"),
        role.nickname_candidates.as_deref(),
    )?;

    Ok(AgentRoleConfig {
        description,
        config_file: None,
        nickname_candidates,
    })
}

#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
struct RawAgentRoleFileToml {
    name: Option<String>,
    description: Option<String>,
    nickname_candidates: Option<Vec<String>>,
    #[serde(flatten)]
    config: ConfigToml,
}

#[derive(Clone)]
struct AgentRoleFileMetadata {
    role_name: String,
    description: Option<String>,
    nickname_candidates: Option<Vec<String>>,
}

#[derive(Clone)]
struct AgentRoleFileBase {
    role_name: Option<String>,
    description: Option<String>,
    nickname_candidates: CachedRoleResult<Option<Vec<String>>>,
    has_developer_instructions: bool,
}

fn parse_agent_role_file_base(
    contents: &str,
    role_file_label: &Path,
    config_base_dir: &Path,
) -> io::Result<AgentRoleFileBase> {
    let role_file_toml: TomlValue = toml::from_str(contents).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "failed to parse agent role file at {}: {}",
                role_file_label.display(), err.message()
            ),
        )
    })?;
    // Consume the TOML value, while retaining full ConfigToml deserialization
    // and its field validation under the same synchronous path-resolution guard.
    let _guard = AbsolutePathBufGuard::new(config_base_dir);
    let parsed: RawAgentRoleFileToml = role_file_toml.try_into().map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "failed to deserialize agent role file at {}: {}",
                role_file_label.display(), err.message()
            ),
        )
    })?;
    let description = normalize_agent_role_description(
        &format!("agent role file {}.description", role_file_label.display()),
        parsed.description.as_deref(),
    )?;
    validate_agent_role_file_developer_instructions(
        role_file_label,
        parsed.config.developer_instructions.as_deref(),
        /*require_present*/ false,
    )?;
    let role_name = parsed.name.as_deref().map(str::trim)
        .filter(|name| !name.is_empty()).map(ToOwned::to_owned);
    let nickname_candidates = normalize_agent_role_nickname_candidates(
        &format!("agent role file {}.nickname_candidates", role_file_label.display()),
        parsed.nickname_candidates.as_deref(),
    ).map_err(|error| (error.kind(), error.to_string()));
    Ok(AgentRoleFileBase {
        role_name, description, nickname_candidates,
        has_developer_instructions: parsed.config.developer_instructions.is_some(),
    })
}

type CachedRoleResult<T> = Result<T, (ErrorKind, String)>;

/// Observe each file once per configuration load. Keep only parsed metadata
/// so aliases need neither a second read nor another full config parse.
#[derive(Default)]
struct RoleFileCache {
    file_kinds: BTreeMap<AbsolutePathBuf, io::Result<bool>>,
    parsed: BTreeMap<AbsolutePathBuf, CachedRoleResult<AgentRoleFileBase>>,
}

impl RoleFileCache {
    async fn prefetch(
        &mut self,
        fs: &dyn ExecutorFileSystem,
        requests: BTreeMap<&AbsolutePathBuf, bool>,
        validate: bool,
    ) {
        let jobs = requests.into_iter().filter_map(|(path, read_contents)| {
            let kind = self.file_kinds.get(path);
            let probe_kind = validate && kind.is_none();
            let read_contents = read_contents
                && !self.parsed.contains_key(path)
                && (!validate || kind.is_none_or(|kind| matches!(kind, Ok(true))));
            if !probe_kind && !read_contents {
                return None;
            }

            Some(async move {
                let uri = PathUri::from_abs_path(path);
                let kind = if probe_kind {
                    Some(
                        fs.get_metadata(&uri, /*sandbox*/ None)
                            .await
                            .map(|metadata| metadata.is_file),
                    )
                } else {
                    None
                };
                let contents = if read_contents
                    && kind.as_ref().is_none_or(|kind| matches!(kind, Ok(true)))
                {
                    Some(
                        fs.read_file_text(&uri, /*sandbox*/ None)
                            .await
                            .and_then(|contents| {
                                let base = path.parent().unwrap_or_else(|| path.clone());
                                parse_agent_role_file_base(&contents, path.as_path(), base.as_path())
                            })
                            .map_err(|error| (error.kind(), error.to_string())),
                    )
                } else {
                    None
                };
                (path, kind, contents)
            })
        });

        for (path, kind, contents) in collect_role_io(jobs).await {
            if let Some(kind) = kind {
                self.file_kinds.insert(path.clone(), kind);
            }
            if let Some(contents) = contents {
                self.parsed.insert(path.clone(), contents);
            }
        }
    }

    fn validate_declared_path(&self, role_name: &str, path: &AbsolutePathBuf) -> io::Result<()> {
        match &self.file_kinds[path] {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "agents.{role_name}.config_file must point to a file: {}",
                    path.as_path().display()
                ),
            )),
            Err(error) => Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "agents.{role_name}.config_file must point to an existing file at {}: {error}",
                    path.as_path().display()
                ),
            )),
        }
    }

    fn read_metadata(
        &mut self,
        path: &AbsolutePathBuf,
        role_name_hint: Option<&str>,
    ) -> io::Result<AgentRoleFileMetadata> {
        let base = self.parsed[path].as_ref().map_err(|(kind, message)| io::Error::new(*kind, message.clone()))?;
        if role_name_hint.is_none() && !base.has_developer_instructions {
            validate_agent_role_file_developer_instructions(path.as_path(), None, true)?;
        }
        let role_name = base.role_name.clone().or_else(|| {
            role_name_hint.map(str::trim).filter(|name| !name.is_empty()).map(ToOwned::to_owned)
        }).ok_or_else(|| io::Error::new(
            ErrorKind::InvalidInput,
            format!("agent role file at {} must define a non-empty `name`", path.as_path().display()),
        ))?;
        let nickname_candidates = base.nickname_candidates.clone()
            .map_err(|(kind, message)| io::Error::new(kind, message))?;
        Ok(AgentRoleFileMetadata {
            role_name, description: base.description.clone(), nickname_candidates,
        })
    }
}

/// Poll borrowed jobs without spawning tasks. Refill freed slots immediately;
/// the caller applies completions in declaration or discovery order.
async fn collect_role_io<F: Future>(jobs: impl Iterator<Item = F>) -> Vec<F::Output> {
    let mut jobs = jobs.fuse();
    let mut in_flight = Vec::with_capacity(MAX_CONCURRENT_ROLE_FILE_IO);
    let mut results = Vec::new();
    poll_fn(|cx| {
        let mut index = 0;
        loop {
            let slots = MAX_CONCURRENT_ROLE_FILE_IO - in_flight.len();
            in_flight.extend(jobs.by_ref().take(slots).map(Box::pin));
            let Some(job) = in_flight.get_mut(index) else {
                return if in_flight.is_empty() {
                    Poll::Ready(std::mem::take(&mut results))
                } else {
                    Poll::Pending
                };
            };
            match job.as_mut().poll(cx) {
                Poll::Ready(result) => {
                    drop(in_flight.swap_remove(index));
                    results.push(result);
                }
                Poll::Pending => index += 1,
            }
        }
    })
    .await
}

fn normalize_agent_role_description(
    field_label: &str,
    description: Option<&str>,
) -> std::io::Result<Option<String>> {
    match description.map(str::trim) {
        Some("") => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{field_label} cannot be blank"),
        )),
        Some(description) => Ok(Some(description.to_string())),
        None => Ok(None),
    }
}

fn validate_required_agent_role_description(
    role_name: &str,
    description: Option<&str>,
) -> std::io::Result<()> {
    if description.is_some() {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("agent role `{role_name}` must define a description"),
        ))
    }
}

fn validate_agent_role_file_developer_instructions(
    role_file_label: &Path,
    developer_instructions: Option<&str>,
    require_present: bool,
) -> std::io::Result<()> {
    match developer_instructions.map(str::trim) {
        Some("") => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "agent role file at {}.developer_instructions cannot be blank",
                role_file_label.display()
            ),
        )),
        Some(_) => Ok(()),
        None if require_present => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "agent role file at {} must define `developer_instructions`",
                role_file_label.display()
            ),
        )),
        None => Ok(()),
    }
}

fn normalize_agent_role_nickname_candidates(
    field_label: &str,
    nickname_candidates: Option<&[String]>,
) -> std::io::Result<Option<Vec<String>>> {
    let Some(nickname_candidates) = nickname_candidates else {
        return Ok(None);
    };

    if nickname_candidates.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{field_label} must contain at least one name"),
        ));
    }

    let mut normalized_candidates = Vec::with_capacity(nickname_candidates.len());
    let mut seen_candidates = BTreeSet::new();

    for nickname in nickname_candidates {
        let normalized_nickname = nickname.trim();
        if normalized_nickname.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{field_label} cannot contain blank names"),
            ));
        }

        if !seen_candidates.insert(normalized_nickname.to_owned()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{field_label} cannot contain duplicates"),
            ));
        }

        if !normalized_nickname
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "{field_label} may only contain ASCII letters, digits, spaces, hyphens, and underscores"
                ),
            ));
        }

        normalized_candidates.push(normalized_nickname.to_owned());
    }

    Ok(Some(normalized_candidates))
}

async fn discover_agent_roles_in_dir(
    fs: &dyn ExecutorFileSystem,
    files: &mut RoleFileCache,
    agents_dir: &AbsolutePathBuf,
    agent_role_files: &[AbsolutePathBuf],
    declared_role_files: &BTreeSet<PathBuf>,
    startup_warnings: &mut Vec<String>,
) -> BTreeMap<String, AgentRoleConfig> {
    let mut roles = BTreeMap::new();
    let candidates = agent_role_files
        .iter()
        .filter(|file| !declared_role_files.contains(file.as_path()));
    files
        .prefetch(
            fs,
            candidates.clone().map(|path| (path, true)).collect(),
            /*validate*/ false,
        )
        .await;
    for agent_file in candidates {
        let parsed_file = match files.read_metadata(agent_file, /*role_name_hint*/ None) {
            Ok(parsed_file) => parsed_file,
            Err(err) => {
                push_agent_role_warning(startup_warnings, err);
                continue;
            }
        };
        let role_name = parsed_file.role_name;
        if roles.contains_key(&role_name) {
            push_agent_role_warning(
                startup_warnings,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "duplicate agent role name `{role_name}` discovered in {}",
                        agents_dir.as_path().display()
                    ),
                ),
            );
            continue;
        }
        let role = AgentRoleConfig {
            description: parsed_file.description,
            config_file: Some(agent_file.to_path_buf()),
            nickname_candidates: parsed_file.nickname_candidates,
        };
        roles.insert(role_name, role);
    }

    roles
}

async fn collect_agent_role_files(
    fs: &dyn ExecutorFileSystem,
    file_cache: &mut RoleFileCache,
    dir: &AbsolutePathBuf,
    startup_warnings: &mut Vec<String>,
) -> io::Result<Vec<AbsolutePathBuf>> {
    let root = PathUri::from_abs_path(dir);
    let mut options = WalkOptions {
        max_depth: MAX_AGENT_ROLE_SCAN_DEPTH,
        max_directories: MAX_AGENT_ROLE_DIRECTORIES,
        max_entries: MAX_AGENT_ROLE_ENTRIES,
        follow_directory_symlinks: true,
        summary_only: false,
        include_metadata: false,
        prune_hidden_directories: false,
        apply_gitignore: false,
        filters: WalkFilters {
            // Require a nonempty stem, so the basename ".toml" is not an extension.
            include: vec!["?*.toml".to_owned()],
            ..WalkFilters::default()
        },
    };
    let mut walk = fs.walk(&root, options.clone(), /*sandbox*/ None).await;
    if matches!(&walk, Err(error) if error.kind() == ErrorKind::Unsupported) {
        // Older peers may support bounded walks but not server-side filters.
        options.filters = WalkFilters::default();
        walk = fs.walk(&root, options, /*sandbox*/ None).await;
    }
    let walk = match walk {
        Ok(walk) => walk,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    let mut problems = Vec::new();
    if walk.truncated {
        problems.push("reached its traversal limit".to_owned());
    }
    let mut files = Vec::new();
    for entry in walk.entries {
        if entry.kind != WalkEntryKind::File {
            continue;
        }
        match entry.path.to_abs_path() {
            Ok(path) if is_agent_role_path(&path) => files.push(path),
            Ok(_) => {}
            Err(error) => problems.push(format!("{}: {error}", entry.path)),
        }
    }
    // Text filters cannot classify opaque native names, but a lossless
    // path can still have a TOML extension. Recover exact files without
    // rescanning the tree or repeating their validation in later declarations.
    let walk_errors = walk
        .errors
        .into_iter()
        .map(|error| {
            let candidate = error.path.to_abs_path().ok().filter(|path| {
                is_agent_role_path(path)
                    && path
                        .as_path()
                        .file_name()
                        .is_some_and(|name| name.to_str().is_none())
            });
            (error, candidate)
        })
        .collect::<Vec<_>>();
    let requests = walk_errors
        .iter()
        .filter_map(|(_, path)| path.as_ref().map(|path| (path, false)))
        .collect();
    file_cache.prefetch(fs, requests, /*validate*/ true).await;
    for (error, candidate) in walk_errors {
        if let Some(path) = candidate
            && matches!(file_cache.file_kinds.get(&path), Some(Ok(true)))
        {
            files.push(path);
        } else {
            problems.push(format!("{}: {}", error.path, error.message));
        }
    }
    files.sort();
    files.dedup();
    if files.len() > MAX_AGENT_ROLE_ENTRIES {
        files.truncate(MAX_AGENT_ROLE_ENTRIES);
        problems.push("reached its role file limit".to_owned());
    }
    if !problems.is_empty() {
        let message = format!(
            "Agent role discovery was incomplete under {}: {}",
            dir.as_path().display(),
            problems.join("; ")
        );
        tracing::warn!(target: "codex_core::config::agent_roles", "{message}");
        startup_warnings.push(message);
    }
    Ok(files)
}

fn is_agent_role_path(path: &AbsolutePathBuf) -> bool {
    path.as_path()
        .extension()
        .is_some_and(|extension| extension == "toml")
}
