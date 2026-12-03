//! Format adapters for retained hooks, role files, and skills.
use codex_hooks::{HookEventName, hook_event_supports_matcher};
use noyalib::compat::serde_yaml;
use noyalib::compat::serde_yaml::Value as YamlValue;
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;
use toml::Value as TomlValue;
use super::files::rewrite_terms as rewrite_external_agent_terms;

const EXTERNAL_AGENT_HOOKS_SUBDIR: &str = "hooks";
const EXTERNAL_AGENT_MIGRATED_HOOKS_SUBDIR: &str = "hooks";
const COMMAND_SKILL_PREFIX: &str = "source-command";
const MAX_SKILL_NAME_LEN: usize = 64;

/// Source files that could not be converted, each with the reason.
type ConversionFailures = Vec<(PathBuf, String)>;

pub(super) struct DocumentPlan {
    pub name: String,
    pub source: PathBuf,
    pub target: PathBuf,
    pub contents: String,
}

pub(super) struct DocumentConversions {
    pub plans: Vec<DocumentPlan>,
    pub failures: ConversionFailures,
}

pub(super) fn documents(source: &Path, target: &Path, agents: bool) -> io::Result<DocumentConversions> {
    let mut plans: Vec<DocumentPlan> = Vec::new();
    let mut failures = Vec::new();
    if agents {
        let mut installed_role_names = std::collections::HashSet::new();
        if target.is_dir() {
            for entry in fs::read_dir(target)? {
                let entry = entry?;
                if entry.file_type()?.is_file() && entry.path().extension().and_then(|ext| ext.to_str()) == Some("toml") {
                    let existing: TomlValue = toml::from_str(&fs::read_to_string(entry.path())?).map_err(io::Error::other)?;
                    if let Some(name) = existing.get("name").and_then(TomlValue::as_str) {
                        installed_role_names.insert(name.to_string());
                    }
                }
            }
        }
        // Keep one pending candidate per name, dropping it as soon as a
        // second valid source disqualifies the entire collision group.
        let mut role_candidates = BTreeMap::<String, Option<usize>>::new();
        let mut candidates: Vec<Option<(PathBuf, PathBuf, ParsedDocument, AgentMetadata)>> = Vec::new();
        for file in agent_source_files(source)? {
            let target = subagent_target_file(&file, target).ok_or_else(|| invalid_data_error("invalid subagent filename"))?;
            if target.try_exists()? { continue; }
            let document = match parse_document(&file) {
                Ok(document) => document,
                Err(error) => { failures.push((file, error.to_string())); continue; }
            };
            let Some(metadata) = agent_metadata(&document) else {
                failures.push((file, "subagent needs name/description/body and cannot use tool restrictions or an unsupported permission mode".to_string()));
                continue;
            };
            if document.frontmatter.get("effort").is_some_and(|value| value.as_scalar().and_then(map_agent_reasoning_effort).is_none()) {
                failures.push((file, "subagent has an unsupported reasoning effort".to_string()));
                continue;
            }
            if document.frontmatter.keys().any(|key| !matches!(key.as_str(), "name" | "description" | "permissionMode" | "effort")) {
                failures.push((file, "subagent has runtime controls that cannot be represented by a Codex role".to_string()));
                continue;
            }
            if installed_role_names.contains(&metadata.name) {
                failures.push((file, format!("subagent name {:?} is already installed", metadata.name)));
                continue;
            }
            match role_candidates.entry(metadata.name.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(Some(candidates.len()));
                    candidates.push(Some((file, target, document, metadata)));
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    let message = format!("source subagent name {:?} is duplicated", metadata.name);
                    if let Some(index) = entry.get_mut().take()
                        && let Some((previous, ..)) = candidates[index].take()
                    {
                        failures.push((previous, message.clone()));
                    }
                    failures.push((file, message));
                }
            }
        }
        for (file, target, document, metadata) in candidates.into_iter().flatten() {
            let contents = render_agent_toml(&document.body, &metadata)?;
            if let Some(mode) = &metadata.permission_mode {
                failures.push((
                    file.clone(),
                    format!("Subagent permission mode {mode:?} only maps to a legacy sandbox_mode. KD4 does not enforce the source permission mode and runs with unrestricted filesystem and network access."),
                ));
            }
            plans.push(DocumentPlan { name: metadata.name.clone(), source: file, target, contents });
        }
    } else {
        let mut sources = BTreeMap::<String, Vec<(PathBuf, ParsedDocument)>>::new();
        for file in command_source_files(source)? {
            if file.file_stem().and_then(|stem| stem.to_str()) == Some("README") { continue; }
            let document = match parse_document(&file) {
                Ok(document) => document,
                Err(error) => { failures.push((file, error.to_string())); continue; }
            };
            let Some(name) = command_skill_name_if_supported(source, &file, &document) else {
                failures.push((file, "command cannot be represented as a skill: description required; runtime controls, argument/template expansion, shell interpolation and file references are unsupported".to_string()));
                continue;
            };
            sources.entry(name).or_default().push((file, document));
        }
        for (name, mut documents) in sources {
            if documents.len() != 1 {
                failures.extend(documents.into_iter().map(|(file, _)| (file, "source command names collide after skill-name normalization".to_string())));
                continue;
            }
            let Some((file, document)) = documents.pop() else { continue; };
            let destination = target.join(&name).join("SKILL.md");
            if !destination.try_exists()? {
                let source_name = command_source_name(source, &file);
                let description = command_skill_description(&document).ok_or_else(|| invalid_data_error("command description missing"))?;
                plans.push(DocumentPlan { source: file, target: destination, contents: render_command_skill(&document.body, &name, &description, &source_name), name });
            }
        }
    }
    Ok(DocumentConversions { plans, failures })
}

pub(super) fn hooks(source: &Path, target_config_dir: &Path) -> io::Result<(
    Vec<String>, String, ConversionFailures, Option<HookAssets>,
)> {
    let (migration, failures, assets) = hook_migration(source, target_config_dir)?;
    let names = migration.keys().cloned().collect();
    let mut payload = serde_json::Map::new();
    payload.insert("hooks".to_string(), JsonValue::Object(migration));
    let rendered = serde_json::to_string_pretty(&payload).map_err(io::Error::other)?;
    Ok((names, format!("{rendered}\n"), failures, assets))
}

fn invalid_data_error(message: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message.into()) }
fn external_agent_config_dir() -> String { ".claude".to_string() }
fn external_agent_project_dir_env_var() -> String { "CLAUDE_PROJECT_DIR".to_string() }


#[derive(Debug)]
struct ParsedDocument {
    frontmatter: BTreeMap<String, FrontmatterValue>,
    body: String,
    frontmatter_error: Option<String>,
}

#[derive(Debug)]
enum FrontmatterValue {
    Scalar(String),
    Other,
}

#[derive(Debug)]
struct AgentMetadata {
    name: String,
    description: String,
    permission_mode: Option<String>,
    effort: Option<String>,
}
fn hook_migration(
    source_external_agent_dir: &Path,
    target_config_dir: &Path,
) -> io::Result<(serde_json::Map<String, JsonValue>, ConversionFailures, Option<HookAssets>)> {
    let mut settings_files = Vec::new();
    let mut disabled = false;
    for name in ["settings.json", "settings.local.json"] {
        let path = source_external_agent_dir.join(name);
        if !path.is_file() { continue; }
        let settings: JsonValue = serde_json::from_str(&fs::read_to_string(&path)?)
            .map_err(|err| invalid_data_error(format!("invalid hooks settings: {err}")))?;
        if let Some(value) = settings.get("disableAllHooks").and_then(JsonValue::as_bool) { disabled = value; }
        settings_files.push((path, settings));
    }
    if disabled { return Ok((Default::default(), Vec::new(), None)); }
    let mut assets = None;
    let mut migration = serde_json::Map::new();
    let mut failures = Vec::new();
    for (path, settings) in settings_files {
        let Some(config) = settings.get("hooks") else { continue; };
        let Some(config) = config.as_object() else {
            failures.push((path, "hooks must be an object".to_string()));
            continue;
        };
        for (event, groups) in config {
            let Some(groups) = groups.as_array() else {
                failures.push((path.clone(), format!("hook event {event:?} must contain an array")));
                continue;
            };
            for group in groups {
                let selections = if let Some(hooks) = group.get("hooks").and_then(JsonValue::as_array) {
                    if hooks.is_empty() { vec![group.clone()] } else {
                        let metadata = group.as_object().into_iter().flat_map(|group| group.iter())
                            .filter(|(key, _)| key.as_str() != "hooks")
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect::<serde_json::Map<_, _>>();
                        hooks.iter().map(|hook| {
                            let mut selection = metadata.clone();
                            selection.insert("hooks".to_string(), JsonValue::Array(vec![hook.clone()]));
                            JsonValue::Object(selection)
                        }).collect()
                    }
                } else { vec![group.clone()] };
                for selection in selections {
                    let ConvertibleHookGroup { mut group, mut handler, command } = match convert_hook_group(event, &selection) {
                        Ok(Some(converted)) => converted,
                        Ok(None) => continue,
                        Err(err) => {
                            failures.push((path.clone(), err.to_string()));
                            continue;
                        }
                    };
                    let unsupported = || format!("hook command cannot be safely relocated: {command}");
                    let Some(relocations) = hook_command_relocations(command, source_external_agent_dir) else {
                        failures.push((path.clone(), unsupported()));
                        continue;
                    };
                    // Only active, representable command candidates need the full tree.
                    // Retain sibling assets as hooks can access them at runtime.
                    let snapshot = match &mut assets {
                        Some(snapshot) => snapshot,
                        empty => empty.insert(HookAssets::read(
                            &source_external_agent_dir.join(EXTERNAL_AGENT_HOOKS_SUBDIR),
                        )?),
                    };
                    let Some(command) = rewrite_hook_command(command, relocations, target_config_dir, snapshot) else {
                        failures.push((path.clone(), unsupported()));
                        continue;
                    };
                    handler.insert("command".to_string(), JsonValue::String(command));
                    group.insert("hooks".to_string(), JsonValue::Array(vec![JsonValue::Object(handler)]));
                    migration.entry(event.clone()).or_insert_with(|| JsonValue::Array(Vec::new()))
                        .as_array_mut().ok_or_else(|| invalid_data_error("hook output group must be an array"))?
                        .push(JsonValue::Object(group));
                }
            }
        }
    }
    Ok((migration, failures, assets))
}

struct ConvertibleHookGroup<'a> {
    group: serde_json::Map<String, JsonValue>,
    handler: serde_json::Map<String, JsonValue>,
    command: &'a str,
}

// Each selection retains one handler so invalid handlers can be reported
// separately from supported siblings in the same source group.
fn convert_hook_group<'a>(
    event_name: &str,
    group: &'a JsonValue,
) -> io::Result<Option<ConvertibleHookGroup<'a>>> {
    let event = HookEventName::all().into_iter().find(|event| event.as_pascal_case_label() == event_name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} is not supported by the current hooks owner")))?;
    let group = group.as_object().ok_or_else(|| invalid_data_error("hook group must be an object"))?;
    if let Some(key) = group.keys().find(|key| !matches!(key.as_str(), "matcher" | "hooks")) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} uses unsupported group control {key:?}")));
    }
    let hooks = group.get("hooks").and_then(JsonValue::as_array).ok_or_else(|| invalid_data_error("hook group requires a hooks array"))?;
    let Some(hook) = hooks.first() else { return Ok(None); };
    let hook = hook.as_object().ok_or_else(|| invalid_data_error("hook must be an object"))?;
    let handler_type = match hook.get("type") {
        None => "command",
        Some(value) => value.as_str().ok_or_else(|| invalid_data_error("hook type must be a string"))?,
    };
    if handler_type != "command" {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} uses a non-command handler")));
    }
    if let Some(key) = hook.keys().find(|key| !matches!(key.as_str(), "type" | "command" | "timeout" | "timeoutSec" | "statusMessage" | "async")) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} uses unsupported handler control {key:?}")));
    }
    if let Some(value) = hook.get("async")
        && value.as_bool() != Some(false)
    {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} requires asynchronous handler semantics")));
    }
    let command = hook.get("command").and_then(JsonValue::as_str).map(str::trim).filter(|command| !command.is_empty())
        .ok_or_else(|| invalid_data_error("command hook requires a non-empty command"))?;
    let mut handler = serde_json::Map::new();
    handler.insert("type".to_string(), JsonValue::String("command".to_string()));
    if let Some(timeout) = hook.get("timeout").or_else(|| hook.get("timeoutSec")) {
        let timeout = json_u64(timeout).ok_or_else(|| invalid_data_error("hook timeout must be an unsigned integer"))?;
        handler.insert("timeout".to_string(), JsonValue::from(timeout));
    }
    if let Some(status) = hook.get("statusMessage") {
        let status = status.as_str().ok_or_else(|| invalid_data_error("hook statusMessage must be a string"))?;
        handler.insert("statusMessage".to_string(), JsonValue::String(rewrite_external_agent_terms(status)));
    }
    let mut converted_group = serde_json::Map::new();
    if let Some(matcher) = group.get("matcher") {
        let matcher = matcher.as_str().ok_or_else(|| invalid_data_error("hook matcher must be a string"))?;
        if !hook_event_supports_matcher(event) && !matcher.is_empty() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook event {event_name:?} cannot preserve a matcher")));
        }
        if hook_event_supports_matcher(event) {
            converted_group.insert("matcher".to_string(), JsonValue::String(matcher.to_string()));
        }
    }
    Ok(Some(ConvertibleHookGroup { group: converted_group, handler, command }))
}

// Relocate only complete static file path tokens. Directory references and
// ambiguous source references must not stay active against the original tree.
struct HookRelocation<'a> {
    start: usize,
    end: usize,
    suffix: &'a str,
}

fn hook_command_relocations<'a>(
    command: &'a str,
    source_external_agent_dir: &Path,
) -> Option<Vec<HookRelocation<'a>>> {
    if looks_like_windows_hook_command(command) || command.contains(['\n', '\r']) || command.contains("<<") {
        return None;
    }
    // Config-layer hooks have no source-runtime environment injection. Do not
    // activate commands whose project identity would silently become empty.
    let project_variable = external_agent_project_dir_env_var();
    if command.contains(&format!("${project_variable}"))
        || command.contains(&format!("${{{project_variable}}}"))
    {
        return None;
    }
    let relative_root = format!(
        "{}/{EXTERNAL_AGENT_HOOKS_SUBDIR}/",
        external_agent_config_dir()
    );
    let absolute_root = format!(
        "{}/",
        source_external_agent_dir
            .join(EXTERNAL_AGENT_HOOKS_SUBDIR)
            .to_string_lossy()
            .replace('\\', "/")
    );
    let relative_dir = relative_root.trim_end_matches('/');
    let absolute_dir = absolute_root.trim_end_matches('/');
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut ranges = Vec::new();
    for (index, ch) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if quote.is_none() && ch == '#' && (index == 0 || command[..index].ends_with(|ch: char| ch.is_whitespace() || matches!(ch, ';' | '|' | '&'))) {
            return None;
        }
        if matches!(ch, '\'' | '"') {
            if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(ch);
            }
        } else if quote.is_none()
            && (ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | '<' | '>' | '(' | ')'))
        {
            if start < index {
                ranges.push((start, index));
            }
            start = index + ch.len_utf8();
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    if start < command.len() {
        ranges.push((start, command.len()));
    }
    let mut relocations = Vec::new();
    for (start, end) in ranges {
        let token = &command[start..end];
        let path = token
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| token.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
            .unwrap_or(token);
        if path == absolute_dir || path.strip_prefix("./").unwrap_or(path) == relative_dir {
            return None;
        }
        #[cfg(windows)]
        {
            let normalized = path.replace('\\', "/");
            let relative = normalized.strip_prefix("./").unwrap_or(&normalized);
            if relative.eq_ignore_ascii_case(relative_dir)
                || windows_hook_dir(&normalized).eq_ignore_ascii_case(&windows_hook_dir(absolute_dir))
            {
                return None;
            }
        }
        if !token.contains(&relative_root) && !token.contains(&absolute_root) {
            continue;
        }
        let suffix = path
            .strip_prefix(&absolute_root)
            .or_else(|| path.strip_prefix(&relative_root))
            .or_else(|| {
                path.strip_prefix("./")
                    .and_then(|s| s.strip_prefix(&relative_root))
            })?;
        if suffix.is_empty()
            || suffix.chars().any(|ch| {
                matches!(
                    ch,
                    '\\' | '\'' | '"' | '$' | '`' | '*' | '?' | '[' | '{' | '}' | ':'
                )
            })
            || suffix
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
        {
            return None;
        }
        relocations.push(HookRelocation { start, end, suffix });
    }
    Some(relocations)
}

#[cfg(windows)]
fn windows_hook_dir(path: &str) -> std::borrow::Cow<'_, str> {
    let path = path.strip_prefix("//?/").unwrap_or(path);
    if let Some(unc) = path.strip_prefix("UNC/") {
        format!("//{unc}").into()
    } else {
        path.into()
    }
}

fn rewrite_hook_command(
    command: &str,
    relocations: Vec<HookRelocation<'_>>,
    target_config_dir: &Path,
    assets: &HookAssets,
) -> Option<String> {
    let mut output = String::new();
    let mut copied = 0;
    let target_root = assets.target(target_config_dir);
    for HookRelocation { start, end, suffix } in relocations {
        if !assets.entries.iter().any(|asset| asset.contents.is_some() && asset.relative == Path::new(suffix)) {
            return None;
        }
        output.push_str(&command[copied..start]);
        output.push_str(&shell_single_quote(
            &target_root.join(suffix).to_string_lossy(),
        ));
        copied = end;
    }
    output.push_str(&command[copied..]);
    Some(output)
}

fn looks_like_windows_hook_command(command: &str) -> bool {
    let source_hooks_backslash_path = format!(
        r"{}\{EXTERNAL_AGENT_HOOKS_SUBDIR}\",
        external_agent_config_dir()
    );
    let project_dir_env_var = external_agent_project_dir_env_var();
    command.contains(&source_hooks_backslash_path)
        || command.contains(&format!("%{project_dir_env_var}%"))
        || command.contains(&format!("$env:{project_dir_env_var}"))
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Immutable, content-addressed hook assets. hooks.json is the activation
/// boundary; failed publication leaves only a complete reusable asset snapshot.
pub(super) struct HookAssets {
    entries: Vec<HookAsset>,
    identity: String,
}

struct HookAsset {
    relative: PathBuf,
    contents: Option<Vec<u8>>,
    permissions: Option<fs::Permissions>,
}

impl HookAssets {
    fn read(root: &Path) -> io::Result<Self> {
        let mut entries = Vec::new();
        let mut remaining_bytes = 256 * 1024 * 1024;
        let mut remaining_entries = 10_000;
        match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                read_hook_assets(
                    root,
                    Path::new(""),
                    &mut entries,
                    &mut remaining_bytes,
                    &mut remaining_entries,
                )?;
            }
            Ok(_) => return Err(io::Error::new(io::ErrorKind::Unsupported, "hook assets root must be a real directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        use sha2::Digest;
        let mut digest = sha2::Sha256::new();
        for entry in &entries {
            let relative = entry.relative.to_str().ok_or_else(|| invalid_data_error("hook asset path is not UTF-8"))?;
            digest.update((relative.len() as u64).to_le_bytes());
            digest.update(relative.as_bytes());
            if let Some(contents) = &entry.contents {
                digest.update([1]);
                digest.update((contents.len() as u64).to_le_bytes());
                digest.update(contents);
                if let Some(permissions) = &entry.permissions {
                    digest.update([u8::from(permissions.readonly())]);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        digest.update(permissions.mode().to_le_bytes());
                    }
                }
            } else {
                digest.update([0]);
            }
        }
        Ok(Self { entries, identity: hex::encode(digest.finalize()) })
    }

    fn target(&self, target_config_dir: &Path) -> PathBuf {
        target_config_dir.join(EXTERNAL_AGENT_MIGRATED_HOOKS_SUBDIR).join(format!("import-{}", self.identity))
    }

    pub(super) fn publish(&self, target_config_dir: &Path, cancellation: &CancellationToken) -> io::Result<()> {
        if self.entries.is_empty() { return Ok(()); }
        let destination = self.target(target_config_dir);
        let (destination, _lock) = super::files::lock_target(&destination, cancellation)?;
        if destination.try_exists()? {
            if Self::read(&destination)?.identity != self.identity {
                return Err(invalid_data_error(format!("conflicting immutable hook snapshot: {}", destination.display())));
            }
            return Ok(());
        }
        let parent = destination.parent().ok_or_else(|| invalid_data_error("hook snapshot has no parent"))?;
        let staging = tempfile::Builder::new().prefix(".hook-import-").tempdir_in(parent)?;
        let staged = staging.path().join("assets");
        fs::create_dir(&staged)?;
        for entry in &self.entries {
            super::files::check_cancel(cancellation)?;
            let path = staged.join(&entry.relative);
            if let Some(contents) = &entry.contents {
                if !publish_new_file(&path, contents, entry.permissions.clone())? {
                    return Err(invalid_data_error("duplicate staged hook asset"));
                }
            } else {
                fs::create_dir(&path)?;
            }
        }
        super::files::check_cancel(cancellation)?;
        fs::rename(&staged, &destination)
    }
}

fn read_hook_assets(
    root: &Path,
    relative: &Path,
    assets: &mut Vec<HookAsset>,
    remaining_bytes: &mut usize,
    remaining_entries: &mut usize,
) -> io::Result<()> {
    use std::io::Read;
    let mut entries = Vec::new();
    for entry in fs::read_dir(root.join(relative))? {
        // Ancestor batches remain live during descent. Charge each discovered
        // entry once, before staging it, not only when it becomes an asset.
        *remaining_entries = remaining_entries
            .checked_sub(1)
            .ok_or_else(|| invalid_data_error("hook assets exceed the entry budget"))?;
        entries.push(entry?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = relative.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            assets.push(HookAsset { relative: path.clone(), contents: None, permissions: None });
            read_hook_assets(root, &path, assets, remaining_bytes, remaining_entries)?;
        } else if kind.is_file() {
            let file = fs::File::open(entry.path())?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(invalid_data_error("hook asset changed during import"));
            }
            let mut contents = Vec::new();
            file.take(*remaining_bytes as u64 + 1).read_to_end(&mut contents)?;
            if contents.len() > *remaining_bytes {
                return Err(invalid_data_error("hook assets exceed the byte budget"));
            }
            *remaining_bytes -= contents.len();
            assets.push(HookAsset { relative: path, contents: Some(contents), permissions: Some(metadata.permissions()) });
        } else {
            return Err(io::Error::new(io::ErrorKind::Unsupported, format!("hook assets contain a symlink or special file: {}", entry.path().display())));
        }
    }
    Ok(())
}

pub(super) fn publish_new_file(
    path: &Path,
    contents: &[u8],
    permissions: Option<fs::Permissions>,
) -> io::Result<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid_data_error("target has no parent"))?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error),
    }
}

fn agent_source_files(source_agents: &Path) -> io::Result<Vec<PathBuf>> {
    if !source_agents.is_dir() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    for entry in fs::read_dir(source_agents)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file()
            || path.extension().and_then(|ext| ext.to_str()) != Some("md")
        {
            continue;
        }
        if path.file_stem().and_then(|stem| stem.to_str()) == Some("README") {
            continue;
        }
        files.push(path);
    }
    files.sort();
    Ok(files)
}

fn subagent_target_file(source_file: &Path, target_agents: &Path) -> Option<PathBuf> {
    Some(target_agents.join(format!("{}.toml", source_file.file_stem()?.to_str()?)))
}

fn command_source_files(source_commands: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_markdown_files(source_commands, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_markdown_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_markdown_files(&path, files)?;
        } else if file_type.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("md")
        {
            files.push(path);
        }
    }
    Ok(())
}

fn parse_document(source_file: &Path) -> io::Result<ParsedDocument> {
    let content = fs::read_to_string(source_file)?;
    Ok(parse_document_content(&content))
}

fn parse_document_content(content: &str) -> ParsedDocument {
    let Some(rest) = content
        .strip_prefix("---\n")
        .or_else(|| content.strip_prefix("---\r\n"))
    else {
        return ParsedDocument {
            frontmatter: BTreeMap::new(),
            body: content.to_string(),
            frontmatter_error: None,
        };
    };
    let Some((end, body_start)) = frontmatter_end(rest) else {
        return ParsedDocument {
            frontmatter: BTreeMap::new(),
            body: content.to_string(),
            frontmatter_error: None,
        };
    };

    let raw_frontmatter = &rest[..end];
    let body = &rest[body_start..];
    let (frontmatter, frontmatter_error) = parse_frontmatter(raw_frontmatter);
    ParsedDocument {
        frontmatter,
        body: body.to_string(),
        frontmatter_error,
    }
}

fn frontmatter_end(rest: &str) -> Option<(usize, usize)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((offset, offset + line.len()));
        }
        offset += line.len();
    }
    None
}

fn parse_frontmatter(
    raw_frontmatter: &str,
) -> (BTreeMap<String, FrontmatterValue>, Option<String>) {
    let parsed: YamlValue = match serde_yaml::from_str(raw_frontmatter) {
        Ok(parsed) => parsed,
        Err(err) => return (BTreeMap::new(), Some(err.to_string())),
    };
    let Some(mapping) = parsed.as_mapping() else {
        return (
            BTreeMap::new(),
            Some("frontmatter is not a YAML mapping".to_string()),
        );
    };

    let mut frontmatter = BTreeMap::new();
    for (key, value) in mapping {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        if frontmatter
            .insert(key.to_string(), frontmatter_value_from_yaml(value))
            .is_some()
        {
            return (
                BTreeMap::new(),
                Some(format!("duplicate frontmatter key {key:?}")),
            );
        }
    }

    (frontmatter, None)
}

fn frontmatter_value_from_yaml(value: &YamlValue) -> FrontmatterValue {
    match value {
        YamlValue::String(value) => FrontmatterValue::Scalar(value.trim().to_string()),
        YamlValue::Bool(value) => FrontmatterValue::Scalar(value.to_string()),
        YamlValue::Number(value) => FrontmatterValue::Scalar(value.to_string()),
        YamlValue::Null | YamlValue::Sequence(_) | YamlValue::Mapping(_) | YamlValue::Tagged(_) => {
            FrontmatterValue::Other
        }
    }
}

fn agent_metadata(document: &ParsedDocument) -> Option<AgentMetadata> {
    if document.frontmatter_error.is_some()
        || document.body.trim().is_empty()
        || ["tools", "disallowedTools"]
            .iter()
            .any(|key| document.frontmatter.contains_key(*key))
        || document
            .frontmatter
            .get("permissionMode")
            .is_some_and(|value| {
                value
                    .as_scalar()
                    .and_then(map_agent_permission_mode)
                    .is_none()
            })
    {
        return None;
    }
    let name = document
        .frontmatter
        .get("name")
        .and_then(FrontmatterValue::as_scalar)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)?;

    let description = document
        .frontmatter
        .get("description")
        .and_then(FrontmatterValue::as_scalar)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)?;

    Some(AgentMetadata {
        name,
        description,
        permission_mode: frontmatter_string(&document.frontmatter, "permissionMode"),
        effort: frontmatter_string(&document.frontmatter, "effort"),
    })
}

fn render_agent_toml(body: &str, metadata: &AgentMetadata) -> io::Result<String> {
    let mut document = toml::map::Map::new();
    document.insert("name".to_string(), TomlValue::String(metadata.name.clone()));
    document.insert(
        "description".to_string(),
        TomlValue::String(rewrite_external_agent_terms(&metadata.description)),
    );
    if let Some(effort) = metadata.effort.as_ref()
        && let Some(effort) = map_agent_reasoning_effort(effort)
    {
        document.insert(
            "model_reasoning_effort".to_string(),
            TomlValue::String(effort),
        );
    }
    if let Some(sandbox_mode) = metadata
        .permission_mode
        .as_deref()
        .and_then(map_agent_permission_mode)
    {
        document.insert(
            "sandbox_mode".to_string(),
            TomlValue::String(sandbox_mode.to_string()),
        );
    }
    document.insert(
        "developer_instructions".to_string(),
        TomlValue::String(render_agent_body(body)),
    );

    let serialized = toml::to_string_pretty(&TomlValue::Table(document))
        .map_err(|err| invalid_data_error(format!("failed to serialize agent TOML: {err}")))?;
    Ok(format!("{}\n", serialized.trim_end()))
}

fn render_agent_body(body: &str) -> String {
    let body = body.trim().to_string();
    if body.is_empty() {
        "No subagent instructions were found.".to_string()
    } else {
        body
    }
}

fn command_skill_name(source_commands: &Path, source_file: &Path) -> String {
    slugify_name(&format!(
        "{COMMAND_SKILL_PREFIX}-{}",
        command_source_name(source_commands, source_file)
    ))
}

fn command_skill_name_if_supported(
    source_commands: &Path,
    source_file: &Path,
    document: &ParsedDocument,
) -> Option<String> {
    if source_file.file_stem().and_then(|stem| stem.to_str()) == Some("README") {
        return None;
    }
    // A plain skill cannot preserve source runtime controls such as allowed-tools,
    // forked execution, or disabled model invocation. Do not silently drop them.
    if document.frontmatter_error.is_some()
        || document
            .frontmatter
            .keys()
            .any(|key| !matches!(key.as_str(), "name" | "description" | "argument-hint"))
    {
        return None;
    }
    command_skill_description(document)?;
    let name = command_skill_name(source_commands, source_file);
    if name.len() > MAX_SKILL_NAME_LEN && name.chars().nth(MAX_SKILL_NAME_LEN).is_some() {
        return None;
    }
    if has_unsupported_command_template_features(&document.body) {
        return None;
    }
    Some(name)
}

fn command_skill_description(document: &ParsedDocument) -> Option<String> {
    document
        .frontmatter
        .get("description")
        .and_then(FrontmatterValue::as_scalar)
        .filter(|value| !value.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn command_source_name(source_commands: &Path, source_file: &Path) -> String {
    source_file
        .strip_prefix(source_commands)
        .unwrap_or(source_file)
        .with_extension("")
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("-")
}

fn render_command_skill(body: &str, name: &str, description: &str, source_name: &str) -> String {
    let body = body.trim().to_string();
    let template_body = if body.is_empty() {
        "No command template body was found.".to_string()
    } else {
        body
    };
    format!(
        "---\nname: {}\ndescription: {}\n---\n\n# {name}\n\nUse this skill when the user asks to run the migrated source command `{source_name}`.\n\n## Command Template\n\n{template_body}\n",
        yaml_string(name),
        yaml_string(&rewrite_external_agent_terms(description)),
    )
}

fn has_unsupported_command_template_features(template: &str) -> bool {
    template.contains("$ARGUMENTS")
        || contains_numbered_argument_placeholder(template)
        || (template.contains("{{") && template.contains("}}"))
        || template.contains("!`")
        || template.contains("! `")
        || template
            .split_whitespace()
            .any(|token| token.strip_prefix('@').is_some_and(|rest| !rest.is_empty()))
}

fn contains_numbered_argument_placeholder(template: &str) -> bool {
    let bytes = template.as_bytes();
    bytes
        .windows(2)
        .any(|window| window[0] == b'$' && window[1].is_ascii_digit())
}

fn frontmatter_string(
    frontmatter: &BTreeMap<String, FrontmatterValue>,
    key: &str,
) -> Option<String> {
    frontmatter
        .get(key)
        .and_then(FrontmatterValue::as_scalar)
        .map(ToOwned::to_owned)
}

fn map_agent_reasoning_effort(effort: &str) -> Option<String> {
    let mapped = match effort {
        "max" => "xhigh".to_string(),
        _ => effort.to_string(),
    };
    matches!(
        mapped.as_str(),
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
    )
    .then_some(mapped)
}

fn map_agent_permission_mode(permission_mode: &str) -> Option<&'static str> {
    match permission_mode {
        "acceptEdits" => Some("workspace-write"),
        "readOnly" => Some("read-only"),
        _ => None,
    }
}

fn json_u64(value: &JsonValue) -> Option<u64> {
    if value.is_boolean() || value.is_null() {
        return None;
    }
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

#[expect(
    clippy::expect_used,
    reason = "A string serialized into an in-memory JSON buffer has no fallible values or writer"
)]
fn yaml_string(value: &str) -> String {
    // JSON quoted scalars are valid YAML and preserve line breaks and control characters.
    serde_json::to_string(value).expect("string serializes")
}

fn slugify_name(value: &str) -> String {
    let mut slug = String::new();
    let mut last_was_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }

    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "migrated".to_string()
    } else {
        slug
    }
}

impl FrontmatterValue {
    fn as_scalar(&self) -> Option<&str> {
        match self {
            Self::Scalar(value) => Some(value),
            Self::Other => None,
        }
    }
}





