use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Serialized identity of the fixed Full .5 validation policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub enum ValidationMode {
    #[default]
    #[serde(rename = "full.5")]
    #[ts(rename = "full.5")]
    FullHalf,
}

// Match Rust's char::is_whitespace without relying on JSON Schema engines'
// differing interpretations of \s (notably U+0085 and U+FEFF).
const SCHEMA_WHITESPACE: &str =
    r"\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000";

/// JSON Schema pattern for values that must not be blank after str::trim.
pub fn nonblank_text_schema_pattern() -> String {
    format!("[^{SCHEMA_WHITESPACE}]")
}

pub fn nonblank_text_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = String::json_schema(generator).into_object();
    schema.string().pattern = Some(nonblank_text_schema_pattern());
    schema.into()
}

fn covered_paths_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut path = String::json_schema(generator).into_object();
    // A lone dot is the repository root. Otherwise allow only normalized
    // slash-delimited components, rejecting a colon in the second UTF-8 byte.
    path.string().pattern = Some(format!(
        r"^(?:\.|(?![~/{SCHEMA_WHITESPACE}]|[\u0000-\u007F]:)(?![\s\S]*[{SCHEMA_WHITESPACE}]$)(?![\s\S]*(?:^|/)\.{{1,2}}(?:/|$))[^\\/\u0000]+(?:/[^\\/\u0000]+)*)$"
    ));

    let mut paths = Vec::<String>::json_schema(generator).into_object();
    let array = paths.array();
    array.items = Some(Schema::from(path).into());
    array.min_items = Some(1);
    array.unique_items = Some(true);
    paths.into()
}

fn validation_argv_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut argv = Vec::<String>::json_schema(generator).into_object();
    let array = argv.array();
    array.min_items = Some(1);
    // Schemars draft-07/2019-09 tuple syntax. Only the executable is required
    // to be nonblank; preserve empty positional arguments.
    array.items = Some(vec![nonblank_text_schema(generator)].into());
    array.additional_items = Some(Box::new(String::json_schema(generator)));
    argv.into()
}

/// Repository-relative paths whose current contents are checked by a direct
/// validation command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ValidationCommandContext {
    /// Nonempty, normalized scope spellings, unique by exact text.
    #[schemars(schema_with = "covered_paths_schema")]
    pub covered_paths: Vec<String>,
}

impl<'de> Deserialize<'de> for ValidationCommandContext {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            covered_paths: Vec<String>,
        }

        let raw = Raw::deserialize(deserializer)?;
        validate_covered_paths(&raw.covered_paths).map_err(serde::de::Error::custom)?;
        Ok(Self {
            covered_paths: raw.covered_paths,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum ValidationTerminalStatus {
    Succeeded,
    Unverified,
    Failed,
}

impl ValidationTerminalStatus {
    /// Whether this result is sufficient validation proof.
    pub fn is_success(self) -> bool {
        self == Self::Succeeded
    }
}

/// The settled result of one validation command execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ValidationResult {
    /// The first entry must be a nonblank executable name.
    #[schemars(schema_with = "validation_argv_schema")]
    pub argv: Vec<String>,
    /// Nonempty, normalized scope spellings, unique by exact text.
    #[schemars(schema_with = "covered_paths_schema")]
    pub covered_paths: Vec<String>,
    #[schemars(schema_with = "nonblank_text_schema")]
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub process_id: Option<String>,
    pub status: ValidationTerminalStatus,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub failure_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub raw_artifact_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub raw_artifact_sha256: Option<String>,
}

impl<'de> Deserialize<'de> for ValidationResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Raw {
            argv: Vec<String>,
            covered_paths: Vec<String>,
            call_id: String,
            #[serde(default)]
            process_id: Option<String>,
            status: ValidationTerminalStatus,
            duration_ms: u64,
            #[serde(default)]
            summary: Option<String>,
            #[serde(default)]
            failure_excerpt: Option<String>,
            #[serde(default)]
            raw_artifact_ref: Option<String>,
            #[serde(default)]
            raw_artifact_sha256: Option<String>,
        }

        let raw = Raw::deserialize(deserializer)?;
        validate_direct_validation_values(&raw.argv, &raw.covered_paths)
            .map_err(serde::de::Error::custom)?;
        if raw.call_id.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "validation result call_id must be non-empty",
            ));
        }
        Ok(Self {
            argv: raw.argv,
            covered_paths: raw.covered_paths,
            call_id: raw.call_id,
            process_id: raw.process_id,
            status: raw.status,
            duration_ms: raw.duration_ms,
            summary: raw.summary,
            failure_excerpt: raw.failure_excerpt,
            raw_artifact_ref: raw.raw_artifact_ref,
            raw_artifact_sha256: raw.raw_artifact_sha256,
        })
    }
}

/// Empty positional arguments are valid; only the executable must be nonblank.
pub fn has_nonblank_executable(argv: &[String]) -> bool {
    argv.first().is_some_and(|program| !program.trim().is_empty())
}

/// Exact named inputs for fresh native execution evidence, never a cache key.
/// This is a receipt grammar, not permission to execute the command.
pub const NATIVE_VALIDATION_HELP: &str = "Use an absolute executable. Supported: node.exe --check|-c FILE.cjs|FILE.mjs; cargo.exe check --manifest-path ABS/Cargo.toml -p PACKAGE [--locked]; tsc.exe (or node.exe ABS/node_modules/typescript/bin/tsc) --noEmit --project ABS/tsconfig.json. Project receipts cover the named project tree minus .git, target (Cargo) or node_modules (TypeScript), plus tool and explicit script, up to 256 files/256 MiB. External dependencies and environment are not certified.";

#[derive(Clone, Copy, Debug)]
pub enum NativeValidation<'a> {
    Syntax(&'a std::path::Path),
    Cargo(&'a std::path::Path),
    TypeScript { config: &'a std::path::Path, script: Option<&'a std::path::Path> },
}

impl<'a> NativeValidation<'a> {
    pub fn parse(argv: &'a [String]) -> Option<Self> {
        use std::path::{Component, Path};
        let (program, args) = argv.split_first()?;
        let literal = |path: &Path| !path.as_os_str().is_empty()
            && !path.components().any(|c| c == Component::ParentDir)
            && path.components().all(|c| !matches!(c, Component::Normal(name)
                if name.to_string_lossy().contains(['*', '?', '\0'])));
        let tool = Path::new(program);
        if !tool.is_absolute() || !literal(tool) { return None; }
        let name = tool.file_name()?.to_str()?;
        let node = name.eq_ignore_ascii_case("node.exe");
        if node && let [flag, source] = args && matches!(flag.as_str(), "--check" | "-c") {
            let path = Path::new(source);
            return (literal(path) && !source.starts_with('-')
                && (path.is_absolute() || (!path.has_root() && !matches!(path.components().next(), Some(Component::Prefix(_)))))
                && matches!(path.extension()?.to_str()?, "cjs" | "mjs")).then_some(Self::Syntax(path));
        }
        if name.eq_ignore_ascii_case("cargo.exe") {
            let [verb, manifest_flag, manifest, flag, package, rest @ ..] = args else { return None; };
            let path = Path::new(manifest);
            return (verb == "check" && manifest_flag == "--manifest-path"
                && path.is_absolute() && literal(path) && path.ends_with("Cargo.toml")
                && matches!(flag.as_str(), "-p" | "--package") && !package.is_empty()
                && !package.starts_with('-') && !package.contains(['*', '?', '[', ']', '$', '`', '\0'])
                && (rest.is_empty() || matches!(rest, [opt] if opt == "--locked")))
                .then_some(Self::Cargo(path));
        }
        let (script, args) = if node {
            let (script, tail) = args.split_first()?;
            let path = Path::new(script);
            if !path.is_absolute() || !literal(path) || !path.ends_with("node_modules/typescript/bin/tsc") {
                return None;
            }
            (Some(path), tail)
        } else if name.eq_ignore_ascii_case("tsc.exe") {
            (None, args)
        } else { return None; };
        let [check, project, config] = args else { return None; };
        let config = Path::new(config);
        (check == "--noEmit" && matches!(project.as_str(), "-p" | "--project")
            && config.is_absolute() && literal(config) && config.ends_with("tsconfig.json"))
            .then_some(Self::TypeScript { config, script })
    }

    pub fn source(self) -> &'a std::path::Path {
        match self {
            Self::Syntax(path) | Self::Cargo(path) | Self::TypeScript { config: path, .. } => path,
        }
    }
}

/// Shared command and coverage rules, independent of call identity and freshness.
pub fn validate_direct_validation_values(
    argv: &[String],
    covered_paths: &[String],
) -> Result<(), String> {
    if !has_nonblank_executable(argv) {
        return Err("validation argv must contain a non-empty executable".to_string());
    }
    validate_covered_paths(covered_paths)
}

fn validate_covered_paths(covered_paths: &[String]) -> Result<(), String> {
    if covered_paths.is_empty() || covered_paths.iter().any(|value| value.trim().is_empty()) {
        return Err("validation covered_paths must contain non-empty paths".to_string());
    }
    let mut seen = std::collections::HashSet::new();
    for path in covered_paths {
        if !is_normalized_repository_relative_scope(path) {
            return Err(format!(
                "validation covered path `{path}` must be a normalized repository-relative scope"
            ));
        }
        // Wire scopes have no backing filesystem identity. Reject repeated
        // spellings without conflating distinct paths in remote repositories.
        if !seen.insert(path.as_str()) {
            return Err(format!(
                "validation covered path `{path}` must not be duplicated"
            ));
        }
    }
    Ok(())
}

/// Check lexical wire spelling only. A lone dot names the repository root.
pub fn is_normalized_repository_relative_scope(path: &str) -> bool {
    if path == "." {
        return true;
    }
    if path.is_empty()
        || path.contains('\0')
        || path.trim() != path
        || path.contains('\\')
        || path.starts_with('/')
        || path.starts_with('~')
        || path.ends_with('/')
        || path.contains("//")
        || path.as_bytes().get(1) == Some(&b':')
    {
        return false;
    }
    path.split('/')
        .all(|component| !component.is_empty() && !matches!(component, "." | ".."))
}

