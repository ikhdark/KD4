use codex_app_server_protocol::PLUGIN_STARTER_PROMPT_MAX_COUNT;
use codex_app_server_protocol::PLUGIN_STARTER_PROMPT_MAX_LENGTH;
use codex_config::HooksFile;
use codex_plugin::find_plugin_manifest_path;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Deserializer;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
const MAX_DEFAULT_PROMPT_COUNT: usize = PLUGIN_STARTER_PROMPT_MAX_COUNT as usize;
const MAX_DEFAULT_PROMPT_LEN: usize = PLUGIN_STARTER_PROMPT_MAX_LENGTH as usize;

pub type PluginManifest = codex_plugin::manifest::PluginManifest<AbsolutePathBuf>;
pub type PluginManifestHooks = codex_plugin::manifest::PluginManifestHooks<AbsolutePathBuf>;
pub type PluginManifestInterface = codex_plugin::manifest::PluginManifestInterface<AbsolutePathBuf>;
pub type PluginManifestMcpServers =
    codex_plugin::manifest::PluginManifestMcpServers<AbsolutePathBuf>;
pub type PluginManifestPaths = codex_plugin::manifest::PluginManifestPaths<AbsolutePathBuf>;
pub type PluginSkillToolExposure = codex_plugin::manifest::PluginSkillToolExposure;
pub type PluginToolExposure = codex_plugin::manifest::PluginToolExposure;
pub type PluginToolExposureConfig = codex_plugin::manifest::PluginToolExposureConfig;

pub(crate) type UriPluginManifest = codex_plugin::manifest::PluginManifest<PathUri>;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    // Keep manifest paths as raw strings so we can validate the required `./...` syntax before
    // resolving them under the plugin root.
    #[serde(default)]
    skills: Option<RawPluginManifestPaths>,
    #[serde(default)]
    mcp_servers: Option<RawPluginManifestMcpServers>,
    #[serde(default)]
    apps: Option<String>,
    #[serde(default)]
    hooks: Option<RawPluginManifestHooks>,
    #[serde(default)]
    interface: Option<RawPluginManifestInterface>,
    #[serde(default, deserialize_with = "deserialize_raw_tool_exposure")]
    tool_exposure: RawToolExposure,
}

#[derive(Debug, Default)]
enum RawToolExposure {
    #[default]
    Missing,
    Present(JsonValue),
}

fn deserialize_raw_tool_exposure<'de, D>(deserializer: D) -> Result<RawToolExposure, D::Error>
where
    D: Deserializer<'de>,
{
    JsonValue::deserialize(deserializer).map(RawToolExposure::Present)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPluginToolExposure {
    skills: BTreeMap<String, RawPluginSkillToolExposure>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPluginSkillToolExposure {
    mcp_tools: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifestInterface {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    short_description: Option<String>,
    #[serde(default)]
    long_description: Option<String>,
    #[serde(default)]
    developer_name: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    #[serde(rename = "websiteURL")]
    website_url: Option<String>,
    #[serde(default)]
    #[serde(rename = "privacyPolicyURL")]
    privacy_policy_url: Option<String>,
    #[serde(default)]
    #[serde(rename = "termsOfServiceURL")]
    terms_of_service_url: Option<String>,
    #[serde(default)]
    default_prompt: Option<RawPluginManifestDefaultPrompt>,
    #[serde(default)]
    brand_color: Option<String>,
    #[serde(default)]
    composer_icon: Option<String>,
    #[serde(default)]
    logo: Option<String>,
    #[serde(default)]
    logo_dark: Option<String>,
    #[serde(default)]
    screenshots: Vec<String>,
}

#[derive(Debug)]
enum RawPluginManifestDefaultPrompt {
    String(Result<String, InvalidDefaultPrompt>),
    List { prompts: Vec<String>, invalid: usize, overflow: bool },
    Invalid(&'static str),
}

impl<'de> Deserialize<'de> for RawPluginManifestDefaultPrompt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PromptVisitor { list_allowed: true })
    }
}

struct PromptVisitor {
    list_allowed: bool,
}

struct StarterPromptItem(RawPluginManifestDefaultPrompt);

impl<'de> Deserialize<'de> for StarterPromptItem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PromptVisitor { list_allowed: false }).map(Self)
    }
}

impl<'de> serde::de::Visitor<'de> for PromptVisitor {
    type Value = RawPluginManifestDefaultPrompt;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a starter prompt or an array of starter prompts")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::String(normalize_default_prompt(value)))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if !self.list_allowed {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            return Ok(RawPluginManifestDefaultPrompt::Invalid("array"));
        }
        let mut prompts = Vec::with_capacity(MAX_DEFAULT_PROMPT_COUNT);
        let mut invalid = 0;
        while prompts.len() < MAX_DEFAULT_PROMPT_COUNT {
            let Some(StarterPromptItem(item)) = seq.next_element::<StarterPromptItem>()? else {
                return Ok(RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow: false });
            };
            if let RawPluginManifestDefaultPrompt::String(Ok(prompt)) = item {
                prompts.push(prompt);
            } else {
                invalid += 1;
            }
        }
        let overflow = seq.next_element::<serde::de::IgnoredAny>()?.is_some();
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow })
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
        Ok(RawPluginManifestDefaultPrompt::Invalid("object"))
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("boolean"))
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("null"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPluginManifestPaths {
    Path(String),
    Paths(Vec<String>),
    Invalid(JsonValue),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPluginManifestMcpServers {
    Path(String),
    Object(std::collections::BTreeMap<String, JsonValue>),
    Invalid(JsonValue),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPluginManifestHooks {
    Path(String),
    Paths(Vec<String>),
    Inline(Box<HooksFile>),
    InlineList(Vec<HooksFile>),
    Invalid(JsonValue),
}

// A generous ceiling shared by plugin manifests, marketplace catalogs, and package metadata.
pub(crate) const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Limit the read itself, including when the file changes while open.
pub(crate) fn read_manifest_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut contents = Vec::new();
    fs::File::open(path)?
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut contents)?;
    if contents.len() > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("metadata exceeds the {MAX_MANIFEST_BYTES}-byte limit"),
        ));
    }
    String::from_utf8(contents).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Loads a plugin manifest from the local host filesystem.
pub fn load_plugin_manifest(plugin_root: &Path) -> Option<PluginManifest> {
    let manifest_path = find_plugin_manifest_path(plugin_root)?;
    load_plugin_manifest_at_path(plugin_root, &manifest_path)
}

/// Loads a manifest at a path already selected by manifest discovery.
pub(crate) fn load_plugin_manifest_at_path(
    plugin_root: &Path,
    manifest_path: &Path,
) -> Option<PluginManifest> {
    let contents = match read_manifest_text(manifest_path) {
        Ok(contents) => contents,
        Err(err) => {
            tracing::warn!(path = %manifest_path.display(), "failed to read plugin manifest: {err}");
            return None;
        }
    };
    match parse_plugin_manifest(plugin_root, manifest_path, &contents) {
        Ok(manifest) => Some(manifest),
        Err(err) => {
            tracing::warn!(
                path = %manifest_path.display(),
                "failed to parse plugin manifest: {err}"
            );
            None
        }
    }
}

pub(crate) fn parse_plugin_manifest(
    plugin_root: &Path,
    manifest_path: &Path,
    contents: &str,
) -> Result<PluginManifest, serde_json::Error> {
    parse_host_plugin_manifest(plugin_root, manifest_path, |root, path| {
        parse_plugin_manifest_uri(root, path, contents)
    })
}

pub(crate) fn parse_plugin_manifest_value(
    plugin_root: &Path,
    manifest_path: &Path,
    contents: &JsonValue,
) -> Result<PluginManifest, serde_json::Error> {
    parse_host_plugin_manifest(plugin_root, manifest_path, |root, path| {
        Ok(resolve_plugin_manifest_uri(
            root,
            path,
            RawPluginManifest::deserialize(contents)?,
        ))
    })
}

fn parse_host_plugin_manifest(
    plugin_root: &Path,
    manifest_path: &Path,
    parse: impl FnOnce(&PathUri, &PathUri) -> Result<UriPluginManifest, serde_json::Error>,
) -> Result<PluginManifest, serde_json::Error> {
    let plugin_root_uri =
        PathUri::from_host_native_path(plugin_root).map_err(serde_json::Error::io)?;
    let manifest_path_uri =
        PathUri::from_host_native_path(manifest_path).map_err(serde_json::Error::io)?;
    parse(&plugin_root_uri, &manifest_path_uri)?
        .try_map_resources(|path| path.to_abs_path().map_err(serde_json::Error::io))
}

pub(crate) fn parse_plugin_manifest_uri(
    plugin_root: &PathUri,
    manifest_path: &PathUri,
    contents: &str,
) -> Result<UriPluginManifest, serde_json::Error> {
    Ok(resolve_plugin_manifest_uri(
        plugin_root,
        manifest_path,
        serde_json::from_str(contents)?,
    ))
}

fn resolve_plugin_manifest_uri(
    plugin_root: &PathUri,
    manifest_path: &PathUri,
    manifest: RawPluginManifest,
) -> UriPluginManifest {
    let RawPluginManifest {
        name: raw_name,
        version,
        description,
        keywords,
        skills,
        mcp_servers,
        apps,
        hooks,
        interface,
        tool_exposure,
    } = manifest;
    let name = plugin_root
        .basename()
        .filter(|_| raw_name.trim().is_empty())
        .unwrap_or(raw_name);
    let manifest_path_for_warning = manifest_path.to_string();
    let version = version.and_then(|version| {
        let version = version.trim();
        (!version.is_empty()).then(|| version.to_string())
    });
    let interface = interface.and_then(|interface| {
        let RawPluginManifestInterface {
            display_name,
            short_description,
            long_description,
            developer_name,
            category,
            capabilities,
            website_url,
            privacy_policy_url,
            terms_of_service_url,
            default_prompt,
            brand_color,
            composer_icon,
            logo,
            logo_dark,
            screenshots,
        } = interface;

        let interface = codex_plugin::manifest::PluginManifestInterface {
            display_name,
            short_description,
            long_description,
            developer_name,
            category,
            capabilities,
            website_url,
            privacy_policy_url,
            terms_of_service_url,
            default_prompt: resolve_default_prompts(
                &manifest_path_for_warning,
                default_prompt.as_ref(),
            ),
            brand_color,
            composer_icon: resolve_interface_asset_path(
                plugin_root,
                "interface.composerIcon",
                composer_icon.as_deref(),
            ),
            logo: resolve_interface_asset_path(plugin_root, "interface.logo", logo.as_deref()),
            logo_dark: resolve_interface_asset_path(
                plugin_root,
                "interface.logoDark",
                logo_dark.as_deref(),
            ),
            screenshots: screenshots
                .iter()
                .filter_map(|screenshot| {
                    resolve_interface_asset_path(
                        plugin_root,
                        "interface.screenshots",
                        Some(screenshot),
                    )
                })
                .collect(),
        };

        let has_fields = interface.display_name.is_some()
            || interface.short_description.is_some()
            || interface.long_description.is_some()
            || interface.developer_name.is_some()
            || interface.category.is_some()
            || !interface.capabilities.is_empty()
            || interface.website_url.is_some()
            || interface.privacy_policy_url.is_some()
            || interface.terms_of_service_url.is_some()
            || interface.default_prompt.is_some()
            || interface.brand_color.is_some()
            || interface.composer_icon.is_some()
            || interface.logo.is_some()
            || interface.logo_dark.is_some()
            || !interface.screenshots.is_empty();

        has_fields.then_some(interface)
    });
    codex_plugin::manifest::PluginManifest {
        name,
        version,
        description,
        keywords,
        paths: codex_plugin::manifest::PluginManifestPaths {
            skills: resolve_manifest_paths(plugin_root, "skills", skills.as_ref()),
            mcp_servers: resolve_manifest_mcp_servers(plugin_root, mcp_servers),
            apps: resolve_manifest_path(plugin_root, "apps", apps.as_deref()),
            hooks: resolve_manifest_hooks(plugin_root, hooks),
        },
        interface,
        tool_exposure: parse_tool_exposure(tool_exposure),
    }
}

fn parse_tool_exposure(raw: RawToolExposure) -> Option<PluginToolExposure> {
    let RawToolExposure::Present(raw) = raw else {
        return None;
    };
    Some(match serde_json::from_value::<RawPluginToolExposure>(raw) {
        Ok(raw) => match normalize_tool_exposure(raw) {
            Ok(config) => PluginToolExposure::Valid(config),
            Err(message) => PluginToolExposure::Invalid(message),
        },
        Err(error) => PluginToolExposure::Invalid(error.to_string()),
    })
}

fn normalize_tool_exposure(raw: RawPluginToolExposure) -> Result<PluginToolExposureConfig, String> {
    if raw.skills.is_empty() {
        return Err("toolExposure.skills must declare at least one skill".to_string());
    }
    let mut skills = BTreeMap::new();
    for (skill_name, skill) in raw.skills {
        let skill_name = skill_name.trim();
        if skill_name.is_empty() {
            return Err("toolExposure.skills contains an empty skill name".to_string());
        }
        if skill.mcp_tools.is_empty() {
            return Err(format!(
                "toolExposure.skills.{skill_name}.mcpTools must declare at least one server"
            ));
        }
        let mut mcp_tools = BTreeMap::new();
        for (server_name, tool_names) in skill.mcp_tools {
            let server_name = server_name.trim();
            if server_name.is_empty() {
                return Err(format!(
                    "toolExposure.skills.{skill_name}.mcpTools contains an empty server name"
                ));
            }
            let mut tool_names = tool_names
                .into_iter()
                .map(|tool_name| tool_name.trim().to_string())
                .collect::<Vec<_>>();
            if tool_names.iter().any(String::is_empty) {
                return Err(format!(
                    "toolExposure.skills.{skill_name}.mcpTools.{server_name} contains an empty tool name"
                ));
            }
            tool_names.sort_unstable();
            tool_names.dedup();
            if tool_names.is_empty() {
                return Err(format!(
                    "toolExposure.skills.{skill_name}.mcpTools.{server_name} must declare at least one tool"
                ));
            }
            if mcp_tools
                .insert(server_name.to_string(), tool_names)
                .is_some()
            {
                return Err(format!(
                    "toolExposure.skills.{skill_name}.mcpTools contains duplicate server `{server_name}`"
                ));
            }
        }
        if skills
            .insert(
                skill_name.to_string(),
                PluginSkillToolExposure { mcp_tools },
            )
            .is_some()
        {
            return Err(format!(
                "toolExposure.skills contains duplicate skill `{skill_name}`"
            ));
        }
    }
    Ok(PluginToolExposureConfig { skills })
}

fn resolve_manifest_hooks(
    plugin_root: &PathUri,
    hooks: Option<RawPluginManifestHooks>,
) -> Option<codex_plugin::manifest::PluginManifestHooks<PathUri>> {
    match hooks? {
        RawPluginManifestHooks::Path(path) => {
            resolve_manifest_path(plugin_root, "hooks", Some(&path))
                .map(|path| codex_plugin::manifest::PluginManifestHooks::Paths(vec![path]))
        }
        RawPluginManifestHooks::Paths(paths) => {
            if paths.is_empty() {
                return Some(codex_plugin::manifest::PluginManifestHooks::Paths(
                    Vec::new(),
                ));
            }
            let hooks = paths
                .iter()
                .filter_map(|path| resolve_manifest_path(plugin_root, "hooks", Some(path)))
                .collect::<Vec<_>>();
            (!hooks.is_empty()).then_some(codex_plugin::manifest::PluginManifestHooks::Paths(hooks))
        }
        RawPluginManifestHooks::Inline(hooks) => {
            Some(codex_plugin::manifest::PluginManifestHooks::Inline(vec![
                *hooks,
            ]))
        }
        RawPluginManifestHooks::InlineList(hooks) => (!hooks.is_empty())
            .then_some(codex_plugin::manifest::PluginManifestHooks::Inline(hooks)),
        RawPluginManifestHooks::Invalid(value) => {
            tracing::warn!(
                "ignoring hooks: expected a string, string array, object, or object array; found {}",
                json_value_type(&value)
            );
            None
        }
    }
}

fn resolve_manifest_mcp_servers(
    plugin_root: &PathUri,
    mcp_servers: Option<RawPluginManifestMcpServers>,
) -> Option<codex_plugin::manifest::PluginManifestMcpServers<PathUri>> {
    match mcp_servers? {
        RawPluginManifestMcpServers::Path(path) => {
            resolve_manifest_path(plugin_root, "mcpServers", Some(&path))
                .map(codex_plugin::manifest::PluginManifestMcpServers::Path)
        }
        RawPluginManifestMcpServers::Object(servers) => match serde_json::to_string(&servers) {
            Ok(servers) => Some(codex_plugin::manifest::PluginManifestMcpServers::Object(
                servers,
            )),
            Err(err) => {
                tracing::warn!("ignoring mcpServers: failed to serialize object: {err}");
                None
            }
        },
        RawPluginManifestMcpServers::Invalid(value) => {
            tracing::warn!(
                "ignoring mcpServers: expected a string or object; found {}",
                json_value_type(&value)
            );
            None
        }
    }
}

fn resolve_interface_asset_path(
    plugin_root: &PathUri,
    field: &'static str,
    path: Option<&str>,
) -> Option<PathUri> {
    resolve_manifest_path(plugin_root, field, path)
}

fn resolve_default_prompts(
    manifest_path: &str,
    value: Option<&RawPluginManifestDefaultPrompt>,
) -> Option<Vec<String>> {
    match value? {
        RawPluginManifestDefaultPrompt::String(Ok(prompt)) => Some(vec![prompt.clone()]),
        RawPluginManifestDefaultPrompt::String(Err(reason)) => {
            let message = match reason {
                InvalidDefaultPrompt::Empty => "prompt must not be empty".to_string(),
                InvalidDefaultPrompt::TooLong => format!("prompt must be at most {MAX_DEFAULT_PROMPT_LEN} characters"),
            };
            warn_invalid_default_prompt(manifest_path, "interface.defaultPrompt", &message);
            None
        }
        RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow } => {
            if *invalid != 0 {
                tracing::warn!(path = %manifest_path, invalid, "ignoring invalid interface.defaultPrompt entries");
            }
            if *overflow {
                warn_invalid_default_prompt(
                    manifest_path,
                    "interface.defaultPrompt",
                    &format!("maximum of {MAX_DEFAULT_PROMPT_COUNT} prompts is supported"),
                );
            }
            (!prompts.is_empty()).then(|| prompts.clone())
        }
        RawPluginManifestDefaultPrompt::Invalid(kind) => {
            warn_invalid_default_prompt(
                manifest_path,
                "interface.defaultPrompt",
                &format!("expected a string or array of strings, found {kind}"),
            );
            None
        }
    }
}

#[derive(Debug)]
enum InvalidDefaultPrompt {
    Empty,
    TooLong,
}

fn normalize_default_prompt(raw: &str) -> Result<String, InvalidDefaultPrompt> {
    let mut prompt = String::new();
    let mut remaining = MAX_DEFAULT_PROMPT_LEN;
    for word in raw.split_whitespace() {
        if !prompt.is_empty() {
            if remaining == 0 {
                return Err(InvalidDefaultPrompt::TooLong);
            }
            remaining -= 1;
            prompt.push(' ');
        }
        for ch in word.chars() {
            if remaining == 0 {
                return Err(InvalidDefaultPrompt::TooLong);
            }
            remaining -= 1;
            prompt.push(ch);
        }
    }
    if prompt.is_empty() {
        return Err(InvalidDefaultPrompt::Empty);
    }
    Ok(prompt)
}

fn warn_invalid_default_prompt(manifest_path: &str, field: &str, message: &str) {
    tracing::warn!(path = %manifest_path, "ignoring {field}: {message}");
}

fn json_value_type(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

fn resolve_manifest_paths(
    plugin_root: &PathUri,
    field: &'static str,
    paths: Option<&RawPluginManifestPaths>,
) -> Vec<PathUri> {
    match paths {
        Some(RawPluginManifestPaths::Path(path)) => {
            resolve_manifest_path(plugin_root, field, Some(path))
                .map(|path| vec![path])
                .unwrap_or_default()
        }
        Some(RawPluginManifestPaths::Paths(paths)) => paths
            .iter()
            .filter_map(|path| resolve_manifest_path(plugin_root, field, Some(path)))
            .collect(),
        Some(RawPluginManifestPaths::Invalid(value)) => {
            tracing::warn!(
                "ignoring {field}: expected a string or string array; found {}",
                json_value_type(value)
            );
            Vec::new()
        }
        None => Vec::new(),
    }
}

fn resolve_manifest_path(
    plugin_root: &PathUri,
    field: &'static str,
    path: Option<&str>,
) -> Option<PathUri> {
    let path = path?;
    if path.is_empty() {
        return None;
    }
    let Some(relative_path) = path.strip_prefix("./") else {
        tracing::warn!("ignoring {field}: path must start with `./` relative to plugin root");
        return None;
    };
    if relative_path.is_empty() {
        tracing::warn!("ignoring {field}: path must not be `./`");
        return None;
    }

    let convention = plugin_root.infer_path_convention();
    let has_parent_component = match convention {
        Some(PathConvention::Windows) => relative_path
            .split(['/', '\\'])
            .any(|component| component == ".."),
        Some(PathConvention::Posix) | None => {
            relative_path.split('/').any(|component| component == "..")
        }
    };
    if has_parent_component {
        tracing::warn!("ignoring {field}: path must not contain '..'");
        return None;
    }

    let has_windows_root = convention == Some(PathConvention::Windows)
        && (relative_path.starts_with('\\')
            || matches!(relative_path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()));
    if relative_path.starts_with('/') || has_windows_root {
        tracing::warn!("ignoring {field}: path must stay within the plugin root");
        return None;
    }

    let resolved = match plugin_root.join(relative_path) {
        Ok(resolved) => resolved,
        Err(err) => {
            tracing::warn!("ignoring {field}: path must resolve under plugin root: {err}");
            return None;
        }
    };
    if !resolved.starts_with(plugin_root) {
        tracing::warn!("ignoring {field}: path must stay within the plugin root");
        return None;
    }
    Some(resolved)
}
