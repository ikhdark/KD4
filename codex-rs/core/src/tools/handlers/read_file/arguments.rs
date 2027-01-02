use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::command_output_artifact::ToolOutputSelector;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::read_tool_output_spec::file_selector_schema;
use codex_tool_artifacts::source::ranges;
use codex_tool_artifacts::source::structure;
use structure::FileSelector;

pub(super) use codex_protocol::artifact::ReadIntent;

const READ_FILE_TAKES_ONE_PATH: &str =
    "read_file requires one path, not newline-delimited output. Select the exact file from the existing results or pass distinct paths to read_files.";

#[derive(Deserialize)]
#[serde(try_from = "RawReadFileArgs")]
pub(super) struct ReadFileArgs {
    pub(super) path: String,
    pub(super) revision: Option<String>,
    pub(super) if_source_hash: Option<String>,
    pub(super) if_file_revision: Option<String>,
    pub(super) encoding: Option<ranges::ByteEncoding>,
    pub(super) selectors: Option<Vec<FileSelector>>,
    full_snapshot: Option<bool>,
    intent: Option<ReadIntent>,
    pub(super) resume_filter: Option<crate::session::resume_inventory::ResumeInventoryFilter>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawReadFileArgs {
    path: String,
    intent: Option<ReadIntent>,
    revision: Option<String>,
    if_source_hash: Option<String>,
    if_file_revision: Option<String>,
    encoding: Option<ranges::ByteEncoding>,
    selectors: Option<Vec<FileSelector>>,
    full_snapshot: Option<bool>,
    resume_filter: Option<crate::session::resume_inventory::ResumeInventoryFilter>,
}

/// Whether live range reads answer every selector, without a whole-file snapshot.
fn selects_live_ranges(selectors: &[FileSelector], bytes_only: bool) -> bool {
    !selectors.is_empty() && selectors.iter().all(|selector| {
        matches!(selector, FileSelector::Exact(ToolOutputSelector::Bytes { .. }))
            || (!bytes_only && ranges::supports_live_text(selector))
    })
}

impl TryFrom<RawReadFileArgs> for ReadFileArgs {
    type Error = String;

    fn try_from(raw: RawReadFileArgs) -> Result<Self, Self::Error> {
        // A directory search can return several paths (including lock files).
        // Don't pass the entire transcript to Windows or guess the first match.
        if raw.revision.is_none() && raw.path.contains(['\r', '\n']) {
            return Err(READ_FILE_TAKES_ONE_PATH.into());
        }
        if let Some(filter) = &raw.resume_filter {
            if raw.path != crate::session::resume_inventory::LOCATOR {
                return Err("resume_filter is only supported for context:resume-state".into());
            }
            filter.validate()?;
        }
        if let Some(revision) = &raw.revision {
            codex_git_utils::validate_read_revision(revision)?;
            if super::is_host_locator(&raw.path) {
                return Err("revision is only supported for repository files".into());
            }
        }
        // Accept full SHA-256s and the same 12–64 digit hex prefixes as the patch grammar.
        let if_source_hash = raw.if_source_hash.map(|hash| {
            codex_apply_patch::SourceHashRef::parse(&hash)
                .map(|hash| hash.as_str().to_string())
                .map_err(|_| "if_source_hash must be 12 to 64 hexadecimal characters of a SHA-256".to_string())
        }).transpose()?;
        let selectors = raw.selectors;
        let filesystem_selection = |bytes_only: bool| {
            raw.revision.is_none()
                && if_source_hash.is_none()
                && !super::is_host_locator(&raw.path)
                && selectors.as_deref().is_some_and(|selectors| selects_live_ranges(selectors, bytes_only))
        };
        if raw.encoding.is_some() && !filesystem_selection(true) {
            return Err("encoding requires filesystem bytes-only selectors and cannot be combined with revision or if_source_hash".into());
        }
        if let Some(revision) = &raw.if_file_revision {
            if revision.is_empty() || revision.len() > 512 || !revision.is_ascii() {
                return Err("if_file_revision must be an opaque ASCII revision of 1-512 bytes".into());
            }
            if !filesystem_selection(false) {
                return Err("if_file_revision requires filesystem bytes, lines, tail, structured rows or search without enclosing items and cannot be combined with revision or if_source_hash".into());
            }
        }
        Ok(Self {
            path: raw.path,
            revision: raw.revision,
            if_source_hash,
            if_file_revision: raw.if_file_revision,
            encoding: raw.encoding,
            resume_filter: raw.resume_filter,
            selectors,
            full_snapshot: raw.full_snapshot,
            intent: raw.intent,
        })
    }
}

pub(crate) fn validate_read_file_arguments(arguments: &str) -> Result<(), codex_protocol::tool_failure::ToolFailure> {
    parse_read_file_arguments(arguments)
        .map(|_| ())
        .map_err(|error| error.failure())
}

/// The handler's parser, shared with code-mode preflight. A rejected selector
/// also names the accepted forms; a bare serde mismatch was retried blind.
pub(super) fn parse_read_file_arguments(arguments: &str) -> Result<ReadFileArgs, FunctionCallError> {
    parse_arguments(arguments).or_else(|error| {
        // The cached form of this call's arguments answers only for the original text.
        relocated_arguments(arguments).and_then(|moved| serde_json::from_value(moved).ok()).ok_or(error)
    }).map_err(|error| match error {
        FunctionCallError::Structured(mut failure) => {
            if let Some(forms) = accepted_selector_forms(arguments) {
                failure.message = format!("{}. {forms}", failure.message);
            }
            FunctionCallError::Structured(failure)
        }
        error => error,
    })
}

/// A rejected read with each part where the tool takes it from: `format` from the file name,
/// `encoding` and `resume_filter` beside `path`. A caller uses it only if it then decodes.
fn relocated_arguments(arguments: &str) -> Option<serde_json::Value> {
    let mut value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let path = value.get("path")?.as_str()?.to_owned();
    let format = std::path::Path::new(&path).extension().and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|extension| matches!(extension.as_str(), "json" | "jsonl"));
    let arguments = value.as_object_mut()?;
    let selectors = arguments.get_mut("selectors")?.as_array_mut()?;
    if path == crate::session::resume_inventory::LOCATOR
        && let [selector] = selectors.as_slice()
        && selector["kind"] == "structured"
        && selector.as_object()?.len() == 2
        && let Some(filter) = selector.get("resume_filter").cloned()
    {
        arguments.remove("selectors");
        arguments.insert("resume_filter".into(), filter);
        return Some(value);
    }
    let count = selectors.len();
    let mut encodings = Vec::new();
    for selector in selectors {
        let fields = selector.as_object_mut()?;
        match fields.get("kind").and_then(serde_json::Value::as_str)? {
            "structured" if !fields.contains_key("format") => {
                fields.insert("format".into(), format.clone()?.into());
            }
            "bytes" => encodings.extend(fields.remove("encoding")),
            _ => {}
        }
    }
    // One encoding applies to the whole read.
    if let Some(encoding) = encodings.first().cloned() {
        if encodings.len() != count || encodings.iter().any(|other| *other != encoding) || arguments.contains_key("encoding") {
            return None;
        }
        arguments.insert("encoding".into(), encoding);
    }
    Some(value)
}

/// Selector forms derived from the advertised schema when `selectors` holds a
/// value the handler's decoder rejects: that kind's own form, or every form for
/// an unknown kind or shape. `None` leaves other failures their own message.
fn accepted_selector_forms(arguments: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let selectors = value
        .get("selectors")
        .filter(|selectors| !selectors.is_null())?;
    let rejected_kind = match selectors.as_array() {
        Some(selectors) => selectors
            .iter()
            .find(|selector| FileSelector::deserialize(*selector).is_err())?
            .get("kind")
            .and_then(serde_json::Value::as_str),
        None => None,
    };
    let schema = file_selector_schema();
    let mut forms = Vec::new();
    for variant in schema.one_of.iter().flatten() {
        let Some(properties) = &variant.properties else {
            continue;
        };
        let Some(kind) = properties
            .get("kind")
            .and_then(|kind| kind.enum_values.as_ref())
            .and_then(|values| values.first())
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        // Typed `required` keeps declaration order; encoding sorts it.
        let encoded = serde_json::to_value(variant).unwrap_or_default();
        let required = variant.required.as_deref().unwrap_or_default();
        let mut form = format!("{{\"kind\":\"{kind}\"");
        for field in required.iter().filter(|field| *field != "kind") {
            let field_type = encoded["properties"][field]["type"]
                .as_str()
                .unwrap_or("value");
            form.push_str(&format!(",\"{field}\":<{field_type}>"));
        }
        form.push('}');
        let optional = properties
            .keys()
            .filter(|field| *field != "kind" && !required.contains(*field))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !optional.is_empty() {
            form.push_str(&format!(" (optional {})", optional.join(", ")));
        }
        if rejected_kind == Some(kind) {
            return Some(format!("Accepted form: {form}"));
        }
        forms.push(form);
    }
    Some(format!("selectors is an array of {}", forms.join(" | ")))
}

/// Use the handler's parser for replay identity, not a second interpretation of
/// its defaults. Path spelling and selector order remain exact;
/// filesystem identity and authorization still belong to the replay guard.
pub(crate) fn canonical_read_file_arguments(arguments: &str) -> Option<serde_json::Value> {
    let args = parse_read_file_arguments(arguments).ok()?;
    // Mutable revisions must resolve again; workspace replay guards cannot
    // establish Git ref/object identity (nor may they credit current source).
    if args.path == crate::session::resume_inventory::LOCATOR
        || args.path == crate::turn_diff_tracker::TURN_DIFF_LOCATOR || args.revision.is_some() || args.if_file_revision.is_some() || args.encoding.is_some() {
        return None;
    }
    let preview = args.asks_for_preview();
    let mut identity = json!({
        "path": args.path,
        "selectors": args.selectors,
    });
    if let Some(hash) = args.if_source_hash {
        identity["if_source_hash"] = json!(hash);
    }
    // These options change the delivered response, even for the same path and
    // selectors. Keep the existing identity for default, unfiltered reads.
    if preview {
        identity["full_snapshot"] = json!(false);
    }
    if let Some(filter) = args.resume_filter {
        identity["resume_filter"] = json!(filter);
    }
    Some(identity)
}

impl ReadFileArgs {
    /// Whether a changing file can answer this read: its selectors need no snapshot and no hash is compared.
    pub(super) fn reads_live_ranges(&self) -> bool {
        self.if_source_hash.is_none()
            && self.selectors.as_deref().is_some_and(|selectors| selects_live_ranges(selectors, false))
    }

    /// Whether the only file with the name of a missing one can answer: the read looks for something,
    /// and nothing in it counts positions in the missing file or proves an edit of it. A read of the
    /// whole file says that it is missing.
    pub(super) fn follows_moved_file(&self) -> bool {
        self.intent.is_none()
            && self.revision.is_none() && self.if_source_hash.is_none()
            && self.encoding.is_none() && self.if_file_revision.is_none()
            && self.selectors.as_ref().is_some_and(|selectors| {
                !selectors.is_empty() && selectors.iter().all(|selector| match selector {
                    FileSelector::Structure(structure::StructureSelector::Symbol { .. })
                    | FileSelector::Exact(ToolOutputSelector::Search { start_byte: 0, .. }) => true,
                    FileSelector::Exact(ToolOutputSelector::Section { id }) => id == "outline",
                    _ => false,
                })
            })
    }

    /// Whether a read without selectors wants a page of display size. Helpers ask for it when the
    /// whole files of a batch would take too much memory.
    pub(super) fn asks_for_preview(&self) -> bool {
        self.full_snapshot == Some(false) && self.selectors.is_none()
    }

    pub(super) fn reads_only_bytes(&self) -> bool {
        self.if_source_hash.is_none()
            && self.selectors.as_deref().is_some_and(|selectors| selects_live_ranges(selectors, true))
    }
}