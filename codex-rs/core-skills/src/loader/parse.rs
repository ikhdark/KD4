//! Parse SKILL.md frontmatter and optional agents/openai.yaml metadata.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use super::SKILLS_METADATA_DIR;
use super::SKILLS_METADATA_FILENAME;
use super::discovery::DiscoveredSkill;
use super::discovery::SkillMetadataDiscovery;
use crate::model::SkillDependencies;
use crate::model::SkillError;
use crate::model::SkillInterface;
use crate::model::SkillMetadata;
use crate::model::SkillPolicy;
use crate::model::SkillToolDependency;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_protocol::protocol::Product;
use codex_protocol::protocol::SkillScope;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use noyalib::compat::serde_yaml;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    metadata: SkillFrontmatterMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct SkillFrontmatterMetadata {
    #[serde(default, rename = "short-description")]
    short_description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct SkillMetadataFile {
    #[serde(default)]
    interface: Option<serde_yaml::Value>,
    #[serde(default)]
    pub(super) dependencies: Option<serde_yaml::Value>,
    #[serde(default)]
    pub(super) policy: Option<Policy>,
}

#[derive(Default)]
struct LoadedSkillMetadata {
    interface: Option<SkillInterface>,
    dependencies: Option<SkillDependencies>,
    policy: Option<SkillPolicy>,
    diagnostics: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Interface {
    display_name: Option<String>,
    short_description: Option<String>,
    icon_small: Option<PathBuf>,
    icon_large: Option<PathBuf>,
    brand_color: Option<String>,
    default_prompt: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Dependencies {
    #[serde(default)]
    tools: Vec<DependencyTool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Policy {
    #[serde(default)]
    allow_implicit_invocation: Option<bool>,
    #[serde(default)]
    products: Vec<Product>,
}

#[derive(Debug, Default, Deserialize)]
struct DependencyTool {
    #[serde(rename = "type")]
    kind: Option<String>,
    value: Option<String>,
    description: Option<String>,
    transport: Option<String>,
    command: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedSkillFrontmatter {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) short_description: Option<String>,
}

const MAX_NAME_LEN: usize = 64;
const MAX_DESCRIPTION_LEN: usize = 1024;
const MAX_SHORT_DESCRIPTION_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEFAULT_PROMPT_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_TYPE_LEN: usize = MAX_NAME_LEN;
const MAX_DEPENDENCY_TRANSPORT_LEN: usize = MAX_NAME_LEN;
const MAX_DEPENDENCY_VALUE_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_DESCRIPTION_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_COMMAND_LEN: usize = MAX_DESCRIPTION_LEN;
const MAX_DEPENDENCY_URL_LEN: usize = MAX_DESCRIPTION_LEN;

#[derive(Debug)]
pub(super) enum SkillParseError {
    Read(std::io::Error),
    MissingFrontmatter,
    InvalidYaml(serde_yaml::Error),
    MissingField(&'static str),
    InvalidField { field: &'static str, reason: String },
}

impl fmt::Display for SkillParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkillParseError::Read(e) => write!(f, "failed to read file: {e}"),
            SkillParseError::MissingFrontmatter => {
                write!(f, "missing YAML frontmatter delimited by ---")
            }
            SkillParseError::InvalidYaml(e) => write!(f, "invalid YAML: {e}"),
            SkillParseError::MissingField(field) => write!(f, "missing field `{field}`"),
            SkillParseError::InvalidField { field, reason } => {
                write!(f, "invalid {field}: {reason}")
            }
        }
    }
}

impl Error for SkillParseError {}

pub(super) async fn parse_skill_file(
    fs: &dyn ExecutorFileSystem,
    skill: &DiscoveredSkill,
    path: &AbsolutePathBuf,
    path_uri: &PathUri,
    scope: SkillScope,
    (plugin_id, plugin_root): (Option<&str>, Option<&AbsolutePathBuf>),
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<(SkillMetadata, Vec<SkillError>, bool), SkillParseError> {
    let metadata_path = path_uri
        .parent()
        .and_then(|parent| parent.join(SKILLS_METADATA_DIR).ok())
        .and_then(|directory| directory.join(SKILLS_METADATA_FILENAME).ok());
    let metadata = if skill.path.parent() != path_uri.parent() {
        // Alias directory observations do not establish target metadata presence.
        metadata_path.map(SkillMetadataDiscovery::Probe)
    } else {
        match &skill.metadata {
            SkillMetadataDiscovery::Present(_) => metadata_path.map(SkillMetadataDiscovery::Present),
            SkillMetadataDiscovery::Probe(_) => metadata_path.map(SkillMetadataDiscovery::Probe),
            SkillMetadataDiscovery::Absent => None,
        }
    }
    .unwrap_or(SkillMetadataDiscovery::Absent);
    let (contents, loaded_metadata) = tokio::join!(
        read_skill_frontmatter(fs, path_uri, sandbox),
        load_skill_metadata(fs, path, &metadata, plugin_root, sandbox),
    );
    let contents = contents.map_err(SkillParseError::Read)?;
    let ParsedSkillFrontmatter {
        name: base_name,
        description,
        short_description,
    } = parse_skill_frontmatter_metadata_inner(&contents, || default_skill_name(path))?;
    let LoadedSkillMetadata {
        interface,
        dependencies,
        policy,
        diagnostics,
    } = loaded_metadata?;

    let errors = if let Some(skill_dir) = path.parent() {
        diagnostics
            .into_iter()
            .map(|message| SkillError {
                path: skill_dir.join("agents/openai.yaml"),
                message,
                is_warning: true,
            })
            .collect()
    } else {
        // Metadata loading returns no diagnostics when the skill has no parent.
        Vec::new()
    };

    Ok((
        SkillMetadata {
            source: None,
            name: base_name,
            description,
            short_description,
            interface,
            dependencies,
            policy,
            path_to_skills_md: path.clone(),
            discovery_paths: skill
                .path
                .to_abs_path()
                .ok()
                .filter(|discovered| discovered != path)
                .into_iter()
                .collect(),
            scope,
            plugin_id: plugin_id.map(str::to_string),
        },
        errors,
        false,
    ))
}

pub(super) fn parse_skill_frontmatter_metadata_inner(
    contents: &str,
    default_name: impl FnOnce() -> String,
) -> Result<ParsedSkillFrontmatter, SkillParseError> {
    let frontmatter = extract_frontmatter(contents).ok_or(SkillParseError::MissingFrontmatter)?;

    let parsed: SkillFrontmatter = match serde_yaml::from_str(&frontmatter) {
        Ok(parsed) => Ok(parsed),
        Err(original_error) => match repair_frontmatter_scalar_fields(&frontmatter) {
            // Some third-party skills use prose like `description: Build for AWS: ECS`
            // or `argument-hint: <duration: e.g. 7d>`. Keep the repair line-oriented
            // so unrelated invalid YAML still surfaces.
            Some(repaired_frontmatter) => {
                serde_yaml::from_str(&repaired_frontmatter).map_err(|_| original_error)
            }
            None => Err(original_error),
        },
    }
    .map_err(SkillParseError::InvalidYaml)?;

    let name = parsed
        .name
        .as_deref()
        .map(sanitize_single_line)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(default_name);
    let description = parsed
        .description
        .as_deref()
        .map(sanitize_single_line)
        .unwrap_or_default();
    let short_description = parsed
        .metadata
        .short_description
        .as_deref()
        .map(sanitize_single_line)
        .filter(|value| !value.is_empty());

    validate_len(&name, MAX_NAME_LEN, "name")?;
    if description.is_empty() {
        return Err(SkillParseError::MissingField("description"));
    }

    Ok(ParsedSkillFrontmatter {
        name,
        description,
        short_description,
    })
}

fn default_skill_name(path: &AbsolutePathBuf) -> String {
    path.parent()
        .and_then(|parent| {
            parent
                .file_name()
                .and_then(|name| name.to_str())
                .map(sanitize_single_line)
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "skill".to_string())
}

pub(super) fn parse_optional_metadata<T: serde::de::DeserializeOwned + 'static>(
    value: Option<serde_yaml::Value>,
    field: &str,
    diagnostics: &mut Vec<String>,
) -> Option<T> {
    match value.map(serde_yaml::from_value).transpose() {
        Ok(value) => value,
        Err(error) => {
            diagnostics.push(format!("ignoring invalid skill metadata field `{field}`: {error}"));
            None
        }
    }
}

async fn load_skill_metadata(
    fs: &dyn ExecutorFileSystem,
    skill_path: &AbsolutePathBuf,
    metadata: &SkillMetadataDiscovery,
    plugin_root: Option<&AbsolutePathBuf>,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<LoadedSkillMetadata, SkillParseError> {
    let Some(skill_dir) = skill_path.parent() else {
        return Ok(LoadedSkillMetadata::default());
    };
    let metadata_path = match metadata {
        SkillMetadataDiscovery::Absent => return Ok(LoadedSkillMetadata::default()),
        SkillMetadataDiscovery::Present(path) => path,
        SkillMetadataDiscovery::Probe(path) => {
            match fs.get_metadata(path, sandbox).await {
                Ok(metadata) if metadata.is_file => {}
                Ok(_) => return Ok(LoadedSkillMetadata::default()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(LoadedSkillMetadata::default());
                }
                Err(error) => return Err(SkillParseError::Read(io::Error::new(
                    error.kind(), format!("could not inspect skill policy at {path}: {error}"),
                ))),
            }
            path
        }
    };

    let contents = fs.read_file_text(metadata_path, sandbox).await.map_err(|error| {
        SkillParseError::Read(io::Error::new(
            error.kind(), format!("could not read skill policy at {metadata_path}: {error}"),
        ))
    })?;
    let _guard = AbsolutePathBufGuard::new(skill_dir.as_path());
    // Policy is not optional when the document is present but cannot be decoded.
    // A bad presentation field, on the other hand, cannot discard valid policy.
    let parsed: SkillMetadataFile = serde_yaml::from_str(&contents).map_err(|error| {
        SkillParseError::InvalidField {
            field: SKILLS_METADATA_FILENAME,
            reason: error.to_string(),
        }
    })?;
    let mut diagnostics = Vec::new();
    let interface = parse_optional_metadata(parsed.interface, "interface", &mut diagnostics);
    let dependencies = parse_optional_metadata(parsed.dependencies, "dependencies", &mut diagnostics);
    Ok(LoadedSkillMetadata {
        interface: resolve_interface(&mut diagnostics, interface, &skill_dir, plugin_root),
        dependencies: resolve_dependencies(&mut diagnostics, dependencies),
        policy: resolve_policy(parsed.policy),
        diagnostics,
    })
}

fn resolve_interface(
    diagnostics: &mut Vec<String>,
    interface: Option<Interface>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
) -> Option<SkillInterface> {
    let interface = interface?;
    let interface = SkillInterface {
        display_name: resolve_str(
            diagnostics,
            interface.display_name,
            MAX_NAME_LEN,
            "interface.display_name",
        ),
        short_description: resolve_str(
            diagnostics,
            interface.short_description,
            MAX_SHORT_DESCRIPTION_LEN,
            "interface.short_description",
        ),
        icon_small: resolve_asset_path(
            diagnostics,
            skill_dir,
            plugin_root,
            "interface.icon_small",
            interface.icon_small,
        ),
        icon_large: resolve_asset_path(
            diagnostics,
            skill_dir,
            plugin_root,
            "interface.icon_large",
            interface.icon_large,
        ),
        brand_color: resolve_color_str(diagnostics, interface.brand_color, "interface.brand_color"),
        default_prompt: resolve_str(
            diagnostics,
            interface.default_prompt,
            MAX_DEFAULT_PROMPT_LEN,
            "interface.default_prompt",
        ),
    };
    let has_fields = interface.display_name.is_some()
        || interface.short_description.is_some()
        || interface.icon_small.is_some()
        || interface.icon_large.is_some()
        || interface.brand_color.is_some()
        || interface.default_prompt.is_some();
    if has_fields { Some(interface) } else { None }
}

pub(super) fn resolve_dependencies(
    diagnostics: &mut Vec<String>,
    dependencies: Option<Dependencies>,
) -> Option<SkillDependencies> {
    let dependencies = dependencies?;
    let tools: Vec<SkillToolDependency> = dependencies
        .tools
        .into_iter()
        .filter_map(|tool| resolve_dependency_tool(diagnostics, tool))
        .collect();
    if tools.is_empty() {
        None
    } else {
        Some(SkillDependencies { tools })
    }
}

pub(super) fn resolve_policy(policy: Option<Policy>) -> Option<SkillPolicy> {
    policy.map(|policy| SkillPolicy {
        allow_implicit_invocation: policy.allow_implicit_invocation,
        products: policy.products,
    })
}

fn resolve_dependency_tool(
    diagnostics: &mut Vec<String>,
    tool: DependencyTool,
) -> Option<SkillToolDependency> {
    let r#type = resolve_required_str(
        diagnostics,
        tool.kind,
        MAX_DEPENDENCY_TYPE_LEN,
        "dependencies.tools.type",
    )?;
    let value = resolve_required_str(
        diagnostics,
        tool.value,
        MAX_DEPENDENCY_VALUE_LEN,
        "dependencies.tools.value",
    )?;
    let description = resolve_str(
        diagnostics,
        tool.description,
        MAX_DEPENDENCY_DESCRIPTION_LEN,
        "dependencies.tools.description",
    );
    let transport = resolve_str(
        diagnostics,
        tool.transport,
        MAX_DEPENDENCY_TRANSPORT_LEN,
        "dependencies.tools.transport",
    );
    let command = tool.command.and_then(|command| {
        let command = command.trim();
        match validate_len(command, MAX_DEPENDENCY_COMMAND_LEN, "dependencies.tools.command") {
            Ok(()) if !command.contains('\0') => Some(command.to_owned()),
            Ok(()) => {
                diagnostics.push("ignoring dependencies.tools.command: contains NUL".to_owned());
                None
            }
            Err(error) => {
                diagnostics.push(format!("ignoring {error}"));
                None
            }
        }
    });
    let url = resolve_str(
        diagnostics,
        tool.url,
        MAX_DEPENDENCY_URL_LEN,
        "dependencies.tools.url",
    );

    Some(SkillToolDependency {
        r#type,
        value,
        description,
        transport,
        command,
        url,
    })
}

fn resolve_asset_path(
    diagnostics: &mut Vec<String>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
    field: &'static str,
    path: Option<PathBuf>,
) -> Option<AbsolutePathBuf> {
    // Icons must stay under the skill's assets directory. Plugin skills may
    // also share icons from the plugin-level assets directory.
    let path = path?;
    if path.as_os_str().is_empty() {
        return None;
    }

    let assets_dir = skill_dir.join("assets");
    if path.is_absolute() {
        diagnostics.push(format!(
            "ignoring {field}: icon must be a relative assets path (not {})",
            assets_dir.display()
        ));
        return None;
    }

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            Component::ParentDir => {
                return resolve_plugin_shared_asset_path(
                    diagnostics,
                    skill_dir,
                    plugin_root,
                    field,
                    &path,
                );
            }
            _ => {
                diagnostics.push(format!("ignoring {field}: icon path must be under assets/"));
                return None;
            }
        }
    }

    let mut components = normalized.components();
    match components.next() {
        Some(Component::Normal(component)) if component == "assets" => {}
        _ => {
            diagnostics.push(format!("ignoring {field}: icon path must be under assets/"));
            return None;
        }
    }

    Some(skill_dir.join(normalized))
}

fn resolve_plugin_shared_asset_path(
    diagnostics: &mut Vec<String>,
    skill_dir: &AbsolutePathBuf,
    plugin_root: Option<&AbsolutePathBuf>,
    field: &'static str,
    path: &Path,
) -> Option<AbsolutePathBuf> {
    let Some(plugin_root) = plugin_root else {
        diagnostics.push(format!("ignoring {field}: icon path must not contain '..'"));
        return None;
    };

    let plugin_assets_dir = lexically_normalize(plugin_root.join("assets").as_path());
    let resolved = lexically_normalize(skill_dir.join(path).as_path());
    if !resolved.starts_with(&plugin_assets_dir) {
        diagnostics.push(format!(
            "ignoring {field}: icon path with '..' must resolve under plugin assets/"
        ));
        return None;
    }

    AbsolutePathBuf::try_from(resolved)
        .map_err(|err| {
            diagnostics.push(format!(
                "ignoring {field}: icon path must resolve to an absolute path: {err}"
            ));
            err
        })
        .ok()
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

pub(super) fn sanitize_single_line(raw: &str) -> String {
    let mut words = raw.split_whitespace();
    let mut sanitized = words.next().unwrap_or_default().to_owned();
    for word in words {
        sanitized.push(' ');
        sanitized.push_str(word);
    }
    sanitized
}

fn repair_frontmatter_scalar_fields(frontmatter: &str) -> Option<String> {
    let mut changed = false;
    let mut block_scalar_indent: Option<usize> = None;
    let mut repaired_lines: Vec<std::borrow::Cow<'_, str>> = Vec::new();
    for line in frontmatter.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if let Some(block_indent) = block_scalar_indent {
            if line.trim().is_empty() || indent > block_indent {
                repaired_lines.push(std::borrow::Cow::Borrowed(line));
                continue;
            }
            block_scalar_indent = None;
        }

        let Some((key, value)) = line.split_once(':') else {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        };
        if key.trim().is_empty() || !value.chars().next().is_none_or(char::is_whitespace) {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }

        let trimmed_start = value.trim_start();
        if trimmed_start.starts_with(['[', '{'])
            && serde_yaml::from_str::<serde_yaml::Value>(trimmed_start).is_ok()
        {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        let leading_whitespace = &value[..value.len() - trimmed_start.len()];
        let mut scalar = trimmed_start;
        let mut comment = "";
        for (index, character) in trimmed_start.char_indices() {
            if character == '#'
                && (index == 0
                    || trimmed_start[..index]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace))
            {
                let comment_start = trimmed_start[..index].trim_end().len();
                scalar = &trimmed_start[..comment_start];
                comment = &trimmed_start[comment_start..];
                break;
            }
        }

        let scalar = scalar.trim_end();
        let Some(first_char) = scalar.chars().next() else {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        };
        if matches!(first_char, '|' | '>') {
            block_scalar_indent = Some(indent);
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        if matches!(first_char, '\'' | '"') {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }
        let mut has_colon_separator = false;
        let mut chars = scalar.chars().peekable();
        while let Some(character) = chars.next() {
            if character == ':'
                && matches!(chars.peek(), Some(next_character) if next_character.is_whitespace())
            {
                has_colon_separator = true;
                break;
            }
        }
        let invalid_flow_like_scalar = matches!(first_char, '[' | '{' | '@' | '`')
            && serde_yaml::from_str::<serde_yaml::Value>(scalar).is_err();
        if !has_colon_separator && !invalid_flow_like_scalar {
            repaired_lines.push(std::borrow::Cow::Borrowed(line));
            continue;
        }

        let quoted_scalar = format!("'{}'", scalar.replace('\'', "''"));
        repaired_lines.push(std::borrow::Cow::Owned(format!(
            "{key}:{leading_whitespace}{quoted_scalar}{comment}"
        )));
        changed = true;
    }
    changed.then(|| repaired_lines.join("\n"))
}

pub(super) fn validate_len(
    value: &str,
    max_len: usize,
    field_name: &'static str,
) -> Result<(), SkillParseError> {
    if value.is_empty() {
        return Err(SkillParseError::MissingField(field_name));
    }
    if value.len() > max_len && value.chars().nth(max_len).is_some() {
        return Err(SkillParseError::InvalidField {
            field: field_name,
            reason: format!("exceeds maximum length of {max_len} characters"),
        });
    }
    Ok(())
}

fn resolve_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    max_len: usize,
    field: &'static str,
) -> Option<String> {
    let value = value?;
    let value = sanitize_single_line(&value);
    if value.is_empty() {
        diagnostics.push(format!("ignoring {field}: value is empty"));
        return None;
    }
    if value.len() > max_len && value.chars().nth(max_len).is_some() {
        diagnostics.push(format!(
            "ignoring {field}: exceeds maximum length of {max_len} characters"
        ));
        return None;
    }
    Some(value)
}

fn resolve_required_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    max_len: usize,
    field: &'static str,
) -> Option<String> {
    let Some(value) = value else {
        diagnostics.push(format!("ignoring {field}: value is missing"));
        return None;
    };
    resolve_str(diagnostics, Some(value), max_len, field)
}

fn resolve_color_str(
    diagnostics: &mut Vec<String>,
    value: Option<String>,
    field: &'static str,
) -> Option<String> {
    let value = value?;
    let value = value.trim();
    if value.is_empty() {
        diagnostics.push(format!("ignoring {field}: value is empty"));
        return None;
    }
    let mut chars = value.chars();
    if value.len() == 7 && chars.next() == Some('#') && chars.all(|c| c.is_ascii_hexdigit()) {
        Some(value.to_string())
    } else {
        diagnostics.push(format!("ignoring {field}: expected #RRGGBB, got {value}"));
        None
    }
}

/// Retain only metadata, but drain and validate the complete source just as the
/// former collecting UTF-8 read did. Streaming owners preserve their read caps.
pub(super) async fn read_skill_frontmatter(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> io::Result<String> {
    #[derive(Default)]
    struct Prefix {
        retained: String,
        line: String,
        opened: bool,
        finished: bool,
    }
    impl Prefix {
        fn finish_line(&mut self) {
            if self.finished {
                return;
            }
            if !self.opened {
                let line = self.line.strip_prefix('\u{feff}').unwrap_or(&self.line);
                if line.trim() != "---" {
                    self.finished = true;
                    self.line.clear();
                    return;
                }
                self.opened = true;
            } else if self.line.trim_end() == "---" {
                self.finished = true;
            }
            self.retained.push_str(&self.line);
            self.line.clear();
        }

        fn push(&mut self, text: &str) {
            for part in text.split_inclusive('\n') {
                if self.finished {
                    break;
                }
                self.line.push_str(part);
                if part.ends_with('\n') {
                    self.finish_line();
                } else if !self.opened {
                    let line = self.line.strip_prefix('\u{feff}').unwrap_or(&self.line).trim();
                    if !"---".starts_with(line) {
                        self.finished = true;
                        self.line.clear();
                    }
                }
            }
        }
    }
    let mut stream = fs.read_file_metadata_stream(path, sandbox).await?;
    let mut prefix = Prefix::default();
    let mut pending = Vec::new();
    let mut invalid_utf8 = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        // Read/I/O/size errors still precede UTF-8 decoding errors.
        if invalid_utf8.is_some() {
            continue;
        }
        pending.extend_from_slice(&chunk);
        let valid_len = match std::str::from_utf8(&pending) {
            Ok(text) => {
                prefix.push(text);
                pending.clear();
                continue;
            }
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(error) => {
                invalid_utf8 = Some(error);
                pending.clear();
                continue;
            }
        };
        let text = std::str::from_utf8(&pending[..valid_len])
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        prefix.push(text);
        pending.drain(..valid_len);
    }
    if let Some(error) = invalid_utf8 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    if !pending.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete UTF-8 in skill source"));
    }
    prefix.finish_line();
    Ok(prefix.retained)
}

fn extract_frontmatter(contents: &str) -> Option<String> {
    // Windows editors commonly save UTF-8 with a BOM; it must not hide the opening delimiter.
    let contents = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    let mut lines = contents.lines();
    if !matches!(lines.next(), Some(line) if line.trim() == "---") {
        return None;
    }

    let mut frontmatter_lines: Vec<&str> = Vec::new();
    let mut found_closing = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            found_closing = true;
            break;
        }
        frontmatter_lines.push(line);
    }

    if frontmatter_lines.is_empty() || !found_closing {
        return None;
    }

    Some(frontmatter_lines.join("\n"))
}
